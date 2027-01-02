//! Block until a queue item needs a person, a step takes longer than usual, an item costs more
//! than a cap, the runner holds starts for the usage limit or for disk space, nothing is left
//! to run (#3794), or a release is ready to ship (#4748).
//!
//! One loop ([`wait_for_queue`]) backs both `conductor queue wait` and the
//! `conductor_queue_wait` MCP tool. Each poll classifies one snapshot with [`evaluate`], in
//! this order: a gate waits for a person, an item failed or needs a sign-off (outcome and cause
//! `parked`), a script step waits for a person (`script_waiting`, cause `script_wait`, #4616),
//! nothing is left to run, an item is over the cost cap (`over_cost`, #3998), a step is
//! stalled or slow, an agent step shows a sign of being stuck (`stuck`, #4090), the runner holds
//! new starts for the usage limit (`usage_hold`, #3998), the
//! runner holds new work for disk space (`disk_hold`, #4449), the runner is gone, a release is
//! ready to ship (`release_ready`, #4748; see the `release` submodule). A gate goes before a park
//! because a live run, and the gate's own timeout, wait on it. A delayed step goes before a gone
//! runner, which every call returns and which would hide it. A ready release goes last, after
//! `nothing_to_run` too: a wait for an empty queue still returns 0, with the ready releases in
//! `releases`, which every result lists.
//!
//! `over_cost` is asked for with a cap ([`QueueWaitOptions::cost_cap`]): a `running`, `gated`,
//! `preparing` or `merging` item whose runs, with their child runs, have recorded more than the
//! cap ([`super::cost::item_cost`]). The wait only reports it: it stops and parks nothing. Nothing
//! is recorded of it either, so the next wait returns it again at once, as it does a failed item,
//! until the item is retried, removed or the cap is raised.
//!
//! The loop writes these: which slow and stalled steps it has reported (#4003), so that the
//! next wait, and any other watcher, doesn't return for them again
//! ([`crate::workflow::step_delay`]), which stuck signs it has returned (#4090,
//! [`crate::workflow::stuck_signs::claim`]), likewise, and the reset time of the last usage hold it reported
//! ([`claim_usage_hold`]), so that a hold is reported once per reset time, whoever waits, and the
//! start of the last disk space hold it reported ([`claim_disk_hold`]), likewise, and the set of
//! issues of each ready release it reported ([`release::claim_release`]), likewise. It
//! records a report only when it returns it, so a wait that returns a gate uses up no report. It
//! never calls [`refresh`](super::refresh), which asks `gh` and writes item states.
//!
//! Which items need a person is [`super::needs_person`], the rule `queue status` uses too. (The
//! runner's park and `queue.empty` notifications don't call it: they cover only failed and
//! sign-off items, which always need a person.) A gate counts while it is open, whatever the item's state says: a
//! `merging` item can wait at one, and a `gated` item whose gate was just answered doesn't need
//! a person any more.
//!
//! A script that waits for a person (#4616) asks for something nothing in conductor answers, such
//! as a system dialog on the machine. Nothing is recorded of it, so, like an unanswered gate, it
//! ends each wait until the script clears it or its step ends. Its item stays `running` and left
//! to run. `--ignore` and `--since` tell one wait from the next by its step and when it started,
//! so a new message ends the wait again.
//!
//! An item marked as being fixed (#3877) needs no person and counts as left to run, so the
//! wait doesn't end while the fix is under way; once the mark runs out it is failed and the wait
//! returns `parked`. It doesn't keep a wait from returning `runner_gone`: the runner has nothing
//! to do for it.
//!
//! An item settling after an edit during its check (#4220, [`ParkKind::Settling`]) needs no
//! person and counts as left to run for the runner, which checks it again once its edits settle:
//! the wait doesn't end for it, but returns `runner_gone` when no runner is left to do that. It
//! returns `parked` only if that re-check holds the ticket as not ready. `--exit-on` has no value
//! for it: settling is never a reason to end a wait.
//!
//! So does an item whose merge failed on a transient GitHub error and that the runner retries
//! itself (#4265, [`ParkKind::TransientRetry`], shown as `retrying`): it needs no person and is
//! left to run for the runner, so the wait returns `runner_gone` when no runner is left to retry
//! it, and `parked` only once a failure after the last retry parks it for a person.
//!
//! While the queue is paused (#4040), the items the pause holds (`pending`, `ready`, and
//! `approved` when merges wait too, and settling items, whose re-check doesn't start) aren't left
//! to run: a paused queue with nothing in flight returns `nothing_to_run`, listing them with the
//! cause `paused`.
//!
//! A wait can ignore what an item needs a person for when the wait starts (`--ignore`, #4302; see
//! the `ignore` submodule). Such an item doesn't end the wait and isn't left to run, but every
//! outcome lists it after its own items, with its usual cause. It ends the wait again once it
//! needs a person for something else. Its slow and stalled steps still end the wait.
//!
//! Every result carries a `cursor` of what it reported, and a wait given one (`--since`, #4517;
//! see the `since` submodule) doesn't end again for what that cursor reported while it stays the
//! same: a gate by its step, a park by its attempt, a ready-check hold by its check, an item over
//! the cost cap by its runs and the cap, a held base branch by its hold. What the cursor reported
//! is compared with what is there now, so anything that changed since, even before the wait
//! started, ends it at once. Such an item is set aside as an ignored one is, and listed after the
//! new ones with `seen`, but it isn't left to a person: only `--ignore` does that (#4473).
//! Nothing is written for a cursor.
//!
//! Each item carries `run_status`, the status of its own run (#3951), read the same way as for
//! `queue status`. The outcomes don't use it: only the runner writes item states, so with the
//! runner stopped an item whose run ended still counts as left to run and the wait returns
//! `runner_gone`, whose text then lists the items whose runs ended.

mod ignore;
mod need;
mod release;
mod since;

use std::collections::HashSet;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use rusqlite::{named_params, Connection, OptionalExtension};
use serde::Serialize;
use serde_json::{json, Value};

use self::ignore::Ignores;
use self::need::Noted;
pub use self::release::ReadyRelease;
use self::since::{CostNote, CursorBuilder, Seen};
use super::after::waiting_after;
use super::cost::{item_cost, over_cost_state};
use super::item_wait::idle_while_paused;
use super::parking::{park_kind, park_kind_at, ParkKind};
use super::person::NeedsPerson;
use super::readiness::{delayed_steps, item_run_lag, items_facts, GateLookup, ItemFacts};
use super::retry::RetryPlan;
use super::runner::{runner_status_with, DiskHold, SILENT_RUNNER_GRACE};
use super::{
    find_repo, item_left_to_run, list_live_items, ParkedFrom, QueueItem, QueueState,
    QueueStatusAfter, QueueStatusDelay, QueueStatusGate, RunnerStatus, WaitingForSlot,
};
use crate::config::{Config, QueueConfig};
use crate::error::{ConductorError, Result};
use crate::waits::{admission_hold, PersonRequest, ResourceWait};
use crate::workflow::step_delay::{self, DelayLevel, StepDelay, StepDelays, StepLimits};
use crate::workflow::stuck_signs::{self, StuckSignSeen};
use crate::workflow::{WaitGateSummary, WorkflowRunStatus};

/// How a wait ended. Maps to the `conductor queue wait` exit code.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum QueueWaitOutcome {
    NothingToRun,
    Timeout,
    /// The run or merge of an item waits at a gate for a person.
    GateWaiting,
    /// An item failed or needs a sign-off. One that only waits behind another doesn't count.
    Parked,
    /// Items are left to run, but no runner is running.
    RunnerGone,
    /// An item in flight has cost more than [`QueueWaitOptions::cost_cap`] (#3998).
    OverCost,
    /// The runner holds new starts until the usage window resets (#3998). Nothing needs doing.
    UsageHold,
    /// The runner starts nothing new until a nearly full disk has room again (#4449). Nothing
    /// needs doing if space frees itself.
    DiskHold,
    /// The device suites failed twice on a base branch, so the queue merges nothing more into it
    /// until a person runs them again or accepts the failure (#4491).
    BranchSuitesFailed,
    /// An agent step shows a sign of being stuck (#4090), such as no change to its worktree in
    /// many turns. It only warns: the agent goes on. Each sign is returned once, whoever waits.
    Stuck,
    /// Every issue of a release the queue watches is closed and the release hasn't shipped
    /// (#4748), by the runner's record of it. Returned once per release and set of issues,
    /// whoever waits. A person starts the release.
    ReleaseReady,
    /// A running script step waits for a person (#4616), such as for a system dialog. The step
    /// keeps running; nothing in conductor answers it. Returned by each wait until it is over.
    ScriptWaiting,
    /// A running step is past its usual time (#4003): `stalled` or `slow`.
    #[serde(untagged)]
    Delayed(DelayLevel),
}

impl QueueWaitOutcome {
    /// Process exit code. 0, 2, 3 and 4 mean what they do for `conductor workflow wait`, except
    /// that "stalled" there is a run whose engine died, and here a step with no progress.
    pub fn exit_code(self) -> i32 {
        match self {
            Self::NothingToRun => 0,
            Self::Timeout => 2,
            Self::Delayed(DelayLevel::Stalled) => 3,
            Self::GateWaiting => 4,
            Self::Parked => 5,
            Self::RunnerGone => 6,
            Self::Delayed(DelayLevel::Slow) => 7,
            Self::OverCost => 8,
            Self::UsageHold => 9,
            Self::DiskHold => 10,
            Self::BranchSuitesFailed => 11,
            Self::Stuck => 12,
            Self::ReleaseReady => 13,
            Self::ScriptWaiting => 14,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::NothingToRun => "nothing_to_run",
            Self::Timeout => "timeout",
            Self::GateWaiting => "gate_waiting",
            Self::Parked => "parked",
            Self::RunnerGone => "runner_gone",
            Self::Delayed(level) => level.as_str(),
            Self::OverCost => "over_cost",
            Self::UsageHold => "usage_hold",
            Self::DiskHold => "disk_hold",
            Self::BranchSuitesFailed => "branch_suites_failed",
            Self::Stuck => "stuck",
            Self::ReleaseReady => "release_ready",
            Self::ScriptWaiting => "script_waiting",
        }
    }
}

/// An event that can end a wait (#4174): `conductor queue wait --exit-on`, and `exit_on` of
/// `conductor_queue_wait`. A timeout always ends it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum QueueWaitEvent {
    /// [`QueueWaitOutcome::GateWaiting`].
    Gate,
    /// [`QueueWaitOutcome::Parked`]: a failure, a sign-off, an already-fixed item, or a ticket
    /// held by its check.
    Parked,
    /// [`QueueWaitOutcome::Delayed`] with [`DelayLevel::Stalled`].
    Stalled,
    /// [`QueueWaitOutcome::Delayed`] with [`DelayLevel::Slow`].
    Slow,
    /// [`QueueWaitOutcome::NothingToRun`].
    Done,
    /// [`QueueWaitOutcome::RunnerGone`].
    RunnerGone,
    /// [`QueueWaitOutcome::OverCost`]; only with a cost cap.
    OverCost,
    /// [`QueueWaitOutcome::UsageHold`].
    UsageHold,
    /// [`QueueWaitOutcome::DiskHold`].
    DiskHold,
    /// [`QueueWaitOutcome::BranchSuitesFailed`].
    BranchSuitesFailed,
    /// [`QueueWaitOutcome::Stuck`].
    Stuck,
    /// [`QueueWaitOutcome::ReleaseReady`].
    ReleaseReady,
    /// [`QueueWaitOutcome::ScriptWaiting`].
    ScriptWait,
}

impl QueueWaitEvent {
    pub const ALL: [Self; 13] = [
        Self::Gate,
        Self::Parked,
        Self::Stalled,
        Self::Slow,
        Self::Done,
        Self::RunnerGone,
        Self::OverCost,
        Self::UsageHold,
        Self::DiskHold,
        Self::BranchSuitesFailed,
        Self::Stuck,
        Self::ReleaseReady,
        Self::ScriptWait,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Gate => "gate",
            Self::Parked => "parked",
            Self::Stalled => "stalled",
            Self::Slow => "slow",
            Self::Done => "done",
            Self::RunnerGone => "runner-gone",
            Self::OverCost => "over-cost",
            Self::UsageHold => "usage-hold",
            Self::DiskHold => "disk-hold",
            Self::BranchSuitesFailed => "branch-suites-failed",
            Self::Stuck => "stuck",
            Self::ReleaseReady => "release-ready",
            Self::ScriptWait => "script-wait",
        }
    }

    /// The event of a delayed step of `level`.
    fn of_delay(level: DelayLevel) -> Self {
        match level {
            DelayLevel::Stalled => Self::Stalled,
            DelayLevel::Slow => Self::Slow,
        }
    }

    /// Parse a list of event names, each entry maybe comma-separated, as the CLI and the MCP
    /// tool both accept them. Repeats count once. An unknown name or an empty list is an error.
    pub fn parse_list(entries: &[String]) -> Result<Vec<Self>> {
        let mut events = Vec::new();
        for name in entries.iter().flat_map(|e| e.split(',')) {
            let name = name.trim();
            if name.is_empty() {
                continue;
            }
            let event: Self = name.parse().map_err(ConductorError::InvalidInput)?;
            if !events.contains(&event) {
                events.push(event);
            }
        }
        if events.is_empty() {
            return Err(ConductorError::InvalidInput(format!(
                "exit_on needs at least one event: {}",
                Self::names()
            )));
        }
        Ok(events)
    }

    /// Every name, comma-separated.
    fn names() -> String {
        Self::ALL.map(Self::as_str).join(", ")
    }
}

impl std::fmt::Display for QueueWaitEvent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for QueueWaitEvent {
    type Err = String;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|e| e.as_str() == s.trim())
            .ok_or_else(|| {
                format!(
                    "unknown event `{}`; expected one of: {}",
                    s.trim(),
                    Self::names()
                )
            })
    }
}

#[derive(Debug, Clone)]
pub struct QueueWaitOptions {
    /// Slugs of the repos whose items count. Empty means every repo.
    pub repos: Vec<String>,
    /// Give up after this long. `None` waits until something happens.
    pub timeout: Option<Duration>,
    pub poll_interval: Duration,
    /// How often the progress callback fires.
    pub progress_interval: Duration,
    /// How long, in time the machine is awake, a live runner's heartbeat must stay old before
    /// the runner counts as gone.
    pub silent_grace: Duration,
    /// The events that end the wait (#4174). Every one by default; a timeout always ends it.
    pub exit_on: Vec<QueueWaitEvent>,
    /// Tickets, in the forms [`resolve_item`](super::resolve_item) takes, whose present need of a
    /// person doesn't end the wait (#4302).
    pub ignore: Vec<String>,
    /// The `cursor` of an earlier wait's result (#4517): what it reported doesn't end this wait
    /// while it stays the same. `None` has seen nothing.
    pub since: Option<String>,
    /// The most, in US dollars, that a `running`, `gated`, `preparing` or `merging` item may have
    /// cost before the wait returns `over_cost` (#3998). `None` checks no cost.
    pub cost_cap: Option<f64>,
    /// Who started the wait (#4473): it is recorded, and only an agent's counts as an agent
    /// watching the queue. A person's by default.
    pub started_by: super::Actor,
}

/// Read a cost cap (#3998): a finite number of US dollars, not below zero. The one check behind
/// `--cost-cap` and the MCP `cost_cap`; the error is the text to show.
pub fn parse_cost_cap(value: &str) -> std::result::Result<f64, String> {
    let cap: f64 = value
        .trim()
        .parse()
        .map_err(|_| format!("`{value}` isn't a number of US dollars"))?;
    if !cap.is_finite() || cap < 0.0 {
        return Err(format!("`{value}` isn't a cost: give 0 or more US dollars"));
    }
    Ok(cap)
}

impl Default for QueueWaitOptions {
    fn default() -> Self {
        Self {
            repos: Vec::new(),
            timeout: None,
            poll_interval: crate::workflow::DEFAULT_POLL_INTERVAL,
            progress_interval: crate::workflow::DEFAULT_PROGRESS_INTERVAL,
            silent_grace: SILENT_RUNNER_GRACE,
            exit_on: QueueWaitEvent::ALL.to_vec(),
            ignore: Vec::new(),
            since: None,
            cost_cap: None,
            started_by: super::Actor::Person,
        }
    }
}

/// Why an item is in a [`QueueWaitSummary`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum QueueWaitCause {
    Gate,
    Parked,
    /// Its check found the ticket not ready (#3872): a person answers on the ticket, or starts it
    /// anyway with `queue approve`.
    NotReady,
    /// Parked behind an item it depends on.
    Dependency,
    /// Left to run, with no runner to run it.
    LeftToRun,
    /// Held by the queue pause (#4040): it goes on once the queue is resumed.
    Paused,
    /// Its run is paused (#3911): it goes on once the run is resumed. Neither a failure nor a
    /// wait for a person, and it isn't left to run meanwhile.
    RunPaused,
    /// Its runs have cost more than the wait's cap (#3998).
    OverCost,
    /// An agent step of its run shows a sign of being stuck (#4090).
    Stuck,
    /// A script step of its run waits for a person (#4616). The item stays `running`.
    ScriptWait,
    /// A step of its run is past its usual time (#4003): `stalled` or `slow`.
    #[serde(untagged)]
    Delayed(DelayLevel),
}

impl QueueWaitCause {
    /// Whether this cause needs a person: an open gate, a parked or not-ready item, or a script
    /// that waits for one.
    pub fn needs_person(self) -> bool {
        matches!(
            self,
            Self::Gate | Self::Parked | Self::NotReady | Self::ScriptWait
        )
    }

    /// Why `item` belongs in a summary at `now`, from its person `request` (#3924), or `None`
    /// when it doesn't. A request that needs a person gives [`Self::Gate`] (from an open gate,
    /// `from_gate`), [`Self::NotReady`] or [`Self::Parked`]. Otherwise an item left to run, or
    /// settling before the runner checks it again (#4220) or retries its merge (#4265), is
    /// [`Self::LeftToRun`], and any other parked item (behind another, or a failure being fixed)
    /// is [`Self::Dependency`].
    pub fn of(
        request: Option<&PersonRequest>,
        from_gate: bool,
        item: &QueueItem,
        now: DateTime<Utc>,
    ) -> Option<Self> {
        if let Some(req) = request.filter(|r| r.needs_person_at(now)) {
            return Some(match NeedsPerson::from_request(req, from_gate) {
                NeedsPerson::Gate => Self::Gate,
                NeedsPerson::Failure | NeedsPerson::SignOff | NeedsPerson::AlreadyFixed => {
                    Self::Parked
                }
                NeedsPerson::NotReady => Self::NotReady,
                NeedsPerson::ScriptWait => Self::ScriptWait,
            });
        }
        if owed_by_runner(item, now) {
            Some(Self::LeftToRun)
        } else if item.state == QueueState::Parked {
            Some(Self::Dependency)
        } else if item.state.is_left_to_run() {
            Some(Self::LeftToRun)
        } else {
            None
        }
    }
}

/// Whether the run `item` is on is paused (#3911): `waiting` on a pause of its tree. Kept so
/// that tests can show [`super::readiness::ItemRuns::is_paused`] gives the same answers.
#[cfg(any(test, feature = "test-helpers"))]
pub(crate) fn item_run_is_paused(conn: &Connection, item: &QueueItem) -> Result<bool> {
    let Some(run_id) = item.own_run_id() else {
        return Ok(false);
    };
    Ok(crate::workflow::get_workflow_run(conn, run_id)?
        .is_some_and(|run| crate::queue::paused_wait(&run).is_some()))
}

/// Whether `item` is settling at `now`: held only until the runner checks it again after an edit
/// during its check (#4220).
fn is_settling(item: &QueueItem, now: DateTime<Utc>) -> bool {
    park_kind_at(item, now) == Some(ParkKind::Settling)
}

/// Whether `item` is parked at `now` only until the runner acts on it by itself: it is settling
/// (#4220), or the runner retries its merge after a transient GitHub error (#4265).
fn owed_by_runner(item: &QueueItem, now: DateTime<Utc>) -> bool {
    matches!(
        park_kind_at(item, now),
        Some(ParkKind::Settling | ParkKind::TransientRetry)
    )
}

#[derive(Debug, Clone)]
pub struct QueueWaitItem {
    pub item: QueueItem,
    pub cause: QueueWaitCause,
    /// The open gate, for [`QueueWaitCause::Gate`].
    pub waiting_gate: Option<WaitGateSummary>,
    /// What a retry can do, for an item that failed.
    pub retry: Option<RetryPlan>,
    /// The item a `pending` item waits for after `queue retry --after` (#3877).
    pub waiting_after: Option<QueueStatusAfter>,
    /// The status of the item's own run, as `queue status` reports it (#3951).
    pub run_status: Option<WorkflowRunStatus>,
    /// The place that the item's run waits for, as `queue status` reports it (#3801).
    pub waiting_for_slot: Option<WaitingForSlot>,
    /// The reported step, for [`QueueWaitCause::Delayed`].
    pub delayed_step: Option<StepDelay>,
    /// The returned stuck sign, for [`QueueWaitCause::Stuck`] (#4090).
    pub stuck_sign: Option<StuckSignSeen>,
    /// The script step that waits for a person, for [`QueueWaitCause::ScriptWait`] (#4616): the
    /// oldest, when several do.
    pub script_wait: Option<crate::workflow::PersonScriptWait>,
    /// It still needs a person only for what the wait was told to ignore (#4302), so it isn't
    /// behind the outcome.
    pub ignored: bool,
    /// It still needs a person only for what the cursor of [`QueueWaitOptions::since`] reported
    /// (#4517), so it isn't behind the outcome. It stays in the caller's hands, unlike an ignored
    /// one.
    pub seen: bool,
    /// What the item has cost ([`super::cost::item_cost`]), for [`QueueWaitCause::OverCost`].
    pub cost_usd: Option<f64>,
    /// Whether an agent may answer the item's gate, sign-off, held check or failure now (#4514),
    /// under the watch mode in force when the wait returned. Set when it returns.
    pub agent_may: Option<super::watch::AgentMay>,
}

impl QueueWaitItem {
    /// What the item's run did that its stored state doesn't show yet
    /// ([`super::run_lag`], #3951).
    pub fn run_lag(&self) -> Option<String> {
        item_run_lag(
            self.item.state,
            self.run_status.as_ref(),
            self.waiting_gate.as_ref(),
            self.waiting_for_slot.as_ref(),
        )
    }

    /// The run to look at or act on: the one with the delayed step or the gate (a child's,
    /// maybe), the merge run of an item that is merging or was parked by its merge, the
    /// `prepare-merge` run of one that is preparing, gated during prepare or parked by its
    /// preparation (#4217), else the ticket run.
    pub fn run_id(&self) -> Option<&str> {
        // An ignored item (#4302) can have both, and is then listed for its step.
        if let Some(delay) = &self.delayed_step {
            return Some(&delay.run_id);
        }
        if let Some(sign) = &self.stuck_sign {
            return Some(&sign.run_id);
        }
        if let Some(wait) = &self.script_wait {
            return Some(&wait.run_id);
        }
        if let Some(gate) = &self.waiting_gate {
            return Some(&gate.run_id);
        }
        let item = &self.item;
        item.own_run_id().or_else(|| parked_run_id(item))
    }
}

/// The run behind a parked item: the one of the lane that parked it.
fn parked_run_id(item: &QueueItem) -> Option<&str> {
    if item.parked_from == Some(ParkedFrom::Merge) {
        item.merge_run_id
            .as_deref()
            .or(item.prepare_run_id.as_deref())
    } else {
        item.workflow_run_id.as_deref()
    }
}

#[derive(Debug, Clone)]
pub struct QueueWaitSummary {
    pub outcome: QueueWaitOutcome,
    pub waited_secs: u64,
    /// The repos the wait was limited to. Empty means every repo.
    pub repos: Vec<String>,
    /// How many items are left to run in those repos. The items the queue pause holds don't
    /// count (#4040), nor do the ignored ones (#4302).
    pub remaining: usize,
    pub runner: RunnerStatus,
    /// The items behind the outcome, in queue order: every gated, failed and sign-off one, the ones
    /// with a delayed step (the stalled before the slow), or the stranded ones when the runner is
    /// gone. With nothing left to run, the items parked
    /// behind another repo's item and the ones the queue pause holds. None after a timeout.
    /// Then, for every outcome, the items the cursor of [`QueueWaitOptions::since`] reported that
    /// still wait for a person (#4517), and last the ignored ones that do (#4302).
    pub items: Vec<QueueWaitItem>,
    /// The labels of the items named in [`QueueWaitOptions::ignore`] that needed nobody when the
    /// wait started, so nothing was ignored for them.
    pub nothing_to_ignore: Vec<String>,
    /// [`QueueWaitOptions::cost_cap`], as the wait was given it.
    pub cost_cap: Option<f64>,
    /// The usage hold behind [`QueueWaitOutcome::UsageHold`]; `None` for every other outcome.
    pub usage_hold: Option<UsageHoldReport>,
    /// The disk space hold behind [`QueueWaitOutcome::DiskHold`] (#4449): the path that is short
    /// and its free space. `None` for every other outcome.
    pub disk_hold: Option<DiskHold>,
    /// The held base branches behind [`QueueWaitOutcome::BranchSuitesFailed`] (#4491): the
    /// commit, the failing tests and the PRs merged since the last good commit. Empty for every
    /// other outcome.
    pub branch_suites: Vec<super::branch_suites::BranchSuitesStatus>,
    /// The releases of the wait's repos that the runner last found ready to ship and not shipped
    /// (#4748), for every outcome: those behind [`QueueWaitOutcome::ReleaseReady`], and any others
    /// beside another outcome, already reported or not. Empty when there is none.
    pub releases: Vec<ReadyRelease>,
    /// What this result reports, for [`QueueWaitOptions::since`] of the next wait (#4517). The
    /// caller passes it back unread.
    pub cursor: String,
}

/// The runner's usage hold, as a wait reports it (#3998).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UsageHoldReport {
    /// When the usage window resets and the runner starts new runs again (RFC 3339).
    pub resets_at: String,
    /// What the runner said when it held them.
    pub message: Option<String>,
}

/// Snapshot passed to the progress callback while a wait is in flight.
#[derive(Debug, Clone, Copy)]
pub struct QueueWaitProgress {
    pub remaining: usize,
    pub waited_secs: u64,
}

/// One classified snapshot. `outcome` is `None` while there is nothing to report.
struct Evaluation {
    outcome: Option<QueueWaitOutcome>,
    items: Vec<QueueWaitItem>,
    /// The items that need a person only for what the wait ignores (#4302), whatever `outcome`.
    ignored: Vec<QueueWaitItem>,
    /// The items that need a person only for what the cursor reported (#4517), whatever
    /// `outcome`, and those over the cost cap it reported.
    seen: Vec<QueueWaitItem>,
    /// The items over the cost cap that the cursor reported and still are, or, when no cost was
    /// read, that have the runs they had then.
    cost_notes: Vec<CostNote>,
    remaining: usize,
    /// The items with steps past their limit, each with those steps, the worst first. They go
    /// before `outcome` when one of them can still be reported ([`claim_delays`]). Empty when a
    /// person is needed, nothing is left to run or an item is over the cost cap, which go first.
    delayed: Vec<(QueueWaitItem, Vec<StepDelay>)>,
    /// The items with stuck signs no wait has returned yet (#4090), each with those signs. They
    /// go after the delayed steps, under the same conditions.
    stuck: Vec<(QueueWaitItem, Vec<StuckSignSeen>)>,
}

/// How long the machine has been awake ([`crate::process_utils::awake_for`]).
type AwakeFor<'a> = &'a dyn Fn() -> Option<Duration>;

/// Classify the queue's `items`, leaving out what `ignores` covers (#4302) and what the cursor
/// `seen` reported (#4517).
/// Only the events of `exit_on` give an outcome or a delayed step (#4174). An item that needs a
/// person for an event left out is dropped, and a delayed step of a level left out isn't kept,
/// so it isn't claimed and its report stays for a watcher that asks for it.
///
/// With a `cost_cap`, the items at work whose cost is over it give `over_cost` (#3998), after a
/// person and an empty queue and before a delayed step, whose report it then doesn't use up. An
/// item whose run is paused isn't checked: nothing of it goes on. A cost that can't be read is an
/// error, as a gate is: the wait must not pass over it.
#[allow(clippy::too_many_arguments)]
fn evaluate(
    conn: &Connection,
    items: Vec<QueueItem>,
    ignores: &mut Ignores,
    seen: &mut Seen,
    runner: &RunnerStatus,
    delays: &mut StepDelays<'_>,
    awake: AwakeFor<'_>,
    exit_on: &[QueueWaitEvent],
    cost_cap: Option<f64>,
    now: DateTime<Utc>,
) -> Result<Evaluation> {
    let on = |event: QueueWaitEvent| exit_on.contains(&event);
    // An item the queue pause holds (#4040) isn't left to run while the pause lasts: a paused
    // queue with nothing in flight has nothing to run. That includes an `approved` item whose
    // merge is held after one the pause keeps from starting, and a settling item (#4220), whose
    // re-check doesn't start.
    let held = |i: &QueueItem| {
        runner
            .pause
            .as_ref()
            .is_some_and(|p| idle_while_paused(i, p) || is_settling(i, now))
    };
    let mut remaining = 0;
    let mut for_runner = 0;
    let mut need_person = Vec::new();
    let mut ignored_items = Vec::new();
    let mut seen_items = Vec::new();
    let mut others = Vec::new();
    // Kept while no cost is read.
    let mut cost_notes = cost_cap
        .map(|cap| seen.cost_notes_of(&items, cap))
        .unwrap_or_default();
    // The facts of every item, and which runs are paused, in a fixed number of queries however
    // many items there are (#4562).
    let (mut facts, paused) = {
        let all: Vec<&QueueItem> = items.iter().collect();
        let (facts, runs) = items_facts(conn, &all, GateLookup::Strict, GateLookup::Strict, now)?;
        let paused: HashSet<String> = all
            .iter()
            .filter(|item| runs.is_paused(item))
            .map(|item| item.id.clone())
            .collect();
        (facts, paused)
    };
    for item in items {
        let ItemFacts {
            mut waiting_gate,
            waiting_for_slot,
            retry,
            person_request: request,
            gate_reasons: _,
            run_status,
            script_wait,
        } = facts.remove(&item.id).unwrap_or_default();
        // A paused run (#3911) waits for its resume: its item is idle, and a gate it waits at
        // asks nobody until then.
        if paused.contains(&item.id) {
            others.push(QueueWaitItem {
                waiting_after: waiting_after(conn, &item),
                item,
                cause: QueueWaitCause::RunPaused,
                waiting_gate: None,
                retry,
                run_status,
                waiting_for_slot,
                delayed_step: None,
                stuck_sign: None,
                script_wait: None,
                ignored: false,
                seen: false,
                cost_usd: None,
                agent_may: None,
            });
            continue;
        }
        let cause = QueueWaitCause::of(request.as_ref(), waiting_gate.is_some(), &item, now);
        let needs_person = cause.is_some_and(QueueWaitCause::needs_person);
        let ignored = set_aside(
            ignores.check(conn, &item, waiting_gate.as_ref(), now)?,
            needs_person,
            false,
            on(QueueWaitEvent::Gate),
            &mut waiting_gate,
        );
        // What the cursor reported is set aside the same way (#4517). An ignored item is handled
        // as ignored, and shown as seen too when the cursor reported it.
        let seen_item = set_aside(
            seen.check(conn, &item, waiting_gate.as_ref(), now)?,
            needs_person,
            ignored,
            on(QueueWaitEvent::Gate),
            &mut waiting_gate,
        );
        if !ignored && !seen_item && !held(&item) {
            remaining += usize::from(item_left_to_run(&item, now));
            // An item being fixed is left to run, but not for the runner (#3877). A settling one
            // is left to run for the runner, which checks it again (#4220), and so is one whose
            // merge the runner retries (#4265).
            for_runner += usize::from(item.state.is_left_to_run() || owed_by_runner(&item, now));
        }
        let Some(cause) = cause else {
            continue;
        };
        let cause = match cause {
            QueueWaitCause::LeftToRun if held(&item) => QueueWaitCause::Paused,
            // A script wait that `exit_on` leaves out is at work as any running item: its steps
            // and its cost count (#4616).
            QueueWaitCause::ScriptWait
                if !on(QueueWaitEvent::ScriptWait) && !ignored && !seen_item =>
            {
                QueueWaitCause::LeftToRun
            }
            cause => cause,
        };
        let list = match cause {
            _ if ignored => &mut ignored_items,
            _ if seen_item => &mut seen_items,
            QueueWaitCause::Gate if !on(QueueWaitEvent::Gate) => continue,
            QueueWaitCause::Parked | QueueWaitCause::NotReady if !on(QueueWaitEvent::Parked) => {
                continue
            }
            c if c.needs_person() => &mut need_person,
            // The rest: `QueueWaitCause::of` gives none of `Paused`, `RunPaused` and `Delayed`;
            // see `claim_delays`.
            _ => &mut others,
        };
        let waiting_after = waiting_after(conn, &item);
        // Its script wait, for an item listed for it.
        let script_wait = script_wait.filter(|_| cause == QueueWaitCause::ScriptWait);
        list.push(QueueWaitItem {
            item,
            cause,
            waiting_gate,
            retry,
            waiting_after,
            run_status,
            waiting_for_slot,
            delayed_step: None,
            stuck_sign: None,
            script_wait,
            ignored,
            seen: seen_item,
            cost_usd: None,
            agent_may: None,
        });
    }

    let mut delayed = Vec::new();
    // The steps of an ignored or seen item count too: one can run beside its gate. So does its
    // cost.
    let at_work: Vec<&QueueWaitItem> = others
        .iter()
        .filter(|w| w.cause == QueueWaitCause::LeftToRun)
        .chain(&ignored_items)
        .chain(&seen_items)
        .collect();
    let mut over_cost = Vec::new();
    let mut seen_over_cost = Vec::new();
    let cap = cost_cap
        .filter(|_| need_person.is_empty() && remaining > 0 && on(QueueWaitEvent::OverCost));
    if let Some(cap) = cap {
        cost_notes.clear();
        for w in at_work.iter().filter(|w| over_cost_state(w.item.state)) {
            let Some(cost) = item_cost(conn, &w.item)? else {
                continue;
            };
            if cost > cap {
                // Reported by the cursor with these runs and this cap: listed, but it ends
                // nothing (#4517).
                let seen_now = seen.over_cost_seen(&w.item, cap);
                let list = if seen_now {
                    cost_notes.push(CostNote::of(&w.item, cap));
                    &mut seen_over_cost
                } else {
                    &mut over_cost
                };
                list.push(QueueWaitItem {
                    cause: QueueWaitCause::OverCost,
                    cost_usd: Some(cost),
                    ignored: false,
                    seen: seen_now,
                    ..(*w).clone()
                });
            }
        }
    }
    let mut stuck = Vec::new();
    if need_person.is_empty() && over_cost.is_empty() && !at_work.is_empty() {
        let awake = awake();
        for w in at_work {
            let mut steps = delayed_steps(conn, &w.item, delays, now, awake);
            steps.retain(|step| on(QueueWaitEvent::of_delay(step.level)));
            if !steps.is_empty() {
                delayed.push((w.clone(), steps));
            }
            if on(QueueWaitEvent::Stuck) {
                let signs = unreported_stuck_signs(conn, &w.item);
                if !signs.is_empty() {
                    stuck.push((w.clone(), signs));
                }
            }
        }
    }

    let (outcome, items) = if !need_person.is_empty() {
        let has = |cause: QueueWaitCause| need_person.iter().any(|i| i.cause == cause);
        let outcome = if has(QueueWaitCause::Gate) {
            QueueWaitOutcome::GateWaiting
        } else if has(QueueWaitCause::Parked) || has(QueueWaitCause::NotReady) {
            QueueWaitOutcome::Parked
        } else {
            QueueWaitOutcome::ScriptWaiting
        };
        (Some(outcome), need_person)
    } else if remaining == 0 {
        if on(QueueWaitEvent::Done) {
            // Only dependency parks and items held by the queue pause can be in `others` here.
            (Some(QueueWaitOutcome::NothingToRun), others)
        } else {
            (None, Vec::new())
        }
    } else if !over_cost.is_empty() {
        (Some(QueueWaitOutcome::OverCost), over_cost)
    } else if !runner.running && for_runner > 0 && on(QueueWaitEvent::RunnerGone) {
        others.retain(|i| i.cause == QueueWaitCause::LeftToRun);
        (Some(QueueWaitOutcome::RunnerGone), others)
    } else {
        (None, Vec::new())
    };
    seen_items.extend(seen_over_cost);
    Ok(Evaluation {
        outcome,
        items,
        ignored: ignored_items,
        seen: seen_items,
        cost_notes,
        remaining,
        delayed,
        stuck,
    })
}

/// The stuck signs of `item`'s own run and the runs below it that no wait has returned yet
/// (#4090). A failed lookup is logged and gives none.
fn unreported_stuck_signs(conn: &Connection, item: &QueueItem) -> Vec<StuckSignSeen> {
    let Some(run_id) = item.own_run_id() else {
        return Vec::new();
    };
    stuck_signs::unreported_of_run_tree(conn, run_id).unwrap_or_else(|e| {
        tracing::warn!(run_id, "lookup of the stuck signs failed: {e}");
        Vec::new()
    })
}

/// Claim one stuck sign for each item of `stuck` ([`stuck_signs::claim`]): the first seen that no
/// other wait claimed first. Returns the items with a claimed sign. A failed claim is logged and
/// returns nothing.
fn claim_stuck(
    conn: &Connection,
    stuck: Vec<(QueueWaitItem, Vec<StuckSignSeen>)>,
    now: DateTime<Utc>,
) -> Vec<QueueWaitItem> {
    let mut reported = Vec::new();
    for (mut item, signs) in stuck {
        let sign = signs.into_iter().find(|sign| {
            stuck_signs::claim(conn, sign, now).unwrap_or_else(|e| {
                tracing::warn!(
                    step_id = sign.step_id.as_str(),
                    "could not record that a stuck sign was returned: {e}"
                );
                false
            })
        });
        let Some(sign) = sign else { continue };
        item.cause = QueueWaitCause::Stuck;
        item.stuck_sign = Some(sign);
        item.ignored = false;
        item.seen = false;
        reported.push(item);
    }
    reported
}

/// Claim one report for each item of `delayed`: its worst step that has something new to report
/// ([`step_delay::claim`]). Returns the items with a claimed step, the stalled before the slow. A
/// failed claim is logged and reports nothing.
fn claim_delays(
    conn: &Connection,
    config: &QueueConfig,
    delayed: Vec<(QueueWaitItem, Vec<StepDelay>)>,
    now: DateTime<Utc>,
) -> Vec<QueueWaitItem> {
    let mut reported = Vec::new();
    for (mut item, steps) in delayed {
        let step = steps.into_iter().find(|step| {
            step_delay::claim(conn, step, config, now).unwrap_or_else(|e| {
                tracing::warn!(
                    step_id = step.step_id.as_str(),
                    "could not record that a {} step was reported: {e}",
                    step.level.as_str()
                );
                false
            })
        });
        let Some(step) = step else { continue };
        item.cause = QueueWaitCause::Delayed(step.level);
        item.delayed_step = Some(step);
        item.ignored = false;
        item.seen = false;
        reported.push(item);
    }
    reported.sort_by_key(|item| item.cause != QueueWaitCause::Delayed(DelayLevel::Stalled));
    reported
}

/// The `_conductor_meta` key of the reset time of the last usage hold a wait reported (#3998).
const USAGE_HOLD_REPORTED_KEY: &str = "queue_wait_usage_hold_reported";

/// Record that the report `value` is made under the `_conductor_meta` `key`, unless it already
/// was, by this wait or another. Returns whether this call recorded it: of two waits at once only
/// one does. A report already made is only read, so a wait that polls through it takes no write
/// lock.
fn claim_meta_report(conn: &Connection, key: &str, value: &str) -> Result<bool> {
    let reported: Option<String> = conn
        .query_row(
            "SELECT value FROM _conductor_meta WHERE key = :key",
            named_params! { ":key": key },
            |r| r.get(0),
        )
        .optional()?;
    if reported.as_deref() == Some(value) {
        return Ok(false);
    }
    let changed = conn.execute(
        "INSERT INTO _conductor_meta (key, value) VALUES (:key, :value) \
         ON CONFLICT (key) DO UPDATE SET value = excluded.value WHERE value <> excluded.value",
        named_params! { ":key": key, ":value": value },
    )?;
    Ok(changed > 0)
}

/// Record that the usage hold until `resets_at` is reported ([`claim_meta_report`]).
fn claim_usage_hold(conn: &Connection, resets_at: &str) -> Result<bool> {
    claim_meta_report(conn, USAGE_HOLD_REPORTED_KEY, resets_at)
}

/// The usage hold of `runner` at `now` that no wait has reported yet, recorded as reported now
/// ([`claim_usage_hold`]). Only a running runner holds. A failed claim is logged and reports
/// nothing.
fn report_usage_hold(
    conn: &Connection,
    runner: &RunnerStatus,
    now: DateTime<Utc>,
) -> Option<UsageHoldReport> {
    if !runner.running {
        return None;
    }
    let Some(ResourceWait::Usage { resets_at }) =
        admission_hold(runner.admission_hold_until.as_deref(), now)
    else {
        return None;
    };
    let claimed = claim_usage_hold(conn, &resets_at).unwrap_or_else(|e| {
        tracing::warn!("could not record that the usage hold until {resets_at} was reported: {e}");
        false
    });
    claimed.then(|| UsageHoldReport {
        resets_at,
        message: runner.admission_message.clone(),
    })
}

/// The `_conductor_meta` key of the start of the last disk space hold a wait reported (#4449).
const DISK_HOLD_REPORTED_KEY: &str = "queue_wait_disk_hold_reported";

/// Record that the disk space hold that began at `since` is reported ([`claim_meta_report`]).
fn claim_disk_hold(conn: &Connection, since: &str) -> Result<bool> {
    claim_meta_report(conn, DISK_HOLD_REPORTED_KEY, since)
}

/// The disk space hold of `runner` that no wait has reported yet, recorded as reported now
/// ([`claim_disk_hold`]). Only a running runner holds. A failed claim is logged and reports
/// nothing.
fn report_disk_hold(conn: &Connection, runner: &RunnerStatus) -> Option<DiskHold> {
    if !runner.running {
        return None;
    }
    let hold = runner.disk_hold.as_ref()?;
    let claimed = claim_disk_hold(conn, &hold.since).unwrap_or_else(|e| {
        tracing::warn!(
            "could not record that the disk space hold since {} was reported: {e}",
            hold.since
        );
        false
    });
    claimed.then(|| hold.clone())
}

/// Block until an item of `opts.repos` needs a person, none of them is left to run, one in flight
/// costs more than `opts.cost_cap`, a step of one is slow or stalled and wasn't reported yet, the
/// runner holds new starts for a usage limit or for disk space that wasn't reported yet, the
/// runner is gone while some are left, a release of them is ready to ship and wasn't reported
/// yet, or `opts.timeout` passes. Calls `on_progress` every `opts.progress_interval`.
///
/// An item over the cost cap is only reported, and is reported by every wait until it is retried,
/// removed or the cap is raised. A usage hold is reported once per reset time, a disk space
/// hold once per hold, and a ready release once per set of issues, whoever waits. Every result
/// lists the ready releases in `releases`.
///
/// Only the events of `opts.exit_on` end the wait (#4174); the timeout always does. A wait that
/// leaves out `slow` or `stalled` doesn't use up the report of such a step, and one that leaves
/// out `done` with no timeout goes on after the queue empties. One that leaves out
/// `release-ready` doesn't use up the report of a ready release.
///
/// What the items of `opts.ignore` need a person for when the wait starts doesn't end it (#4302);
/// anything else they need later does. The summary lists the ones that still wait, and names the
/// ones that needed nobody, a known ticket with no queue item among them (#4510).
///
/// What the cursor `opts.since` reported doesn't end it either while it stays the same (#4517);
/// the summary lists those items after the new ones, and its `cursor` notes what it reported. A
/// cursor that can't be read is an error that says to start without one.
///
/// Returns `RepoNotFound` for an unknown slug, an error for a ticket to ignore that conductor
/// doesn't know, a bare number that matches no queue item or a ticket outside `opts.repos`, and
/// an error when an item's gate can't be read:
/// the wait must not pass over a gate that may need a person.
pub fn wait_for_queue(
    conn: &Connection,
    config: &Config,
    opts: &QueueWaitOptions,
    on_progress: &mut dyn FnMut(&QueueWaitProgress),
) -> Result<QueueWaitSummary> {
    wait_with(
        conn,
        config,
        opts,
        &crate::process_utils::pid_is_alive,
        &crate::process_utils::awake_for,
        &Utc::now,
        on_progress,
    )
}

/// [`wait_for_queue`], with `alive` deciding whether the runner's PID is a live process, `awake`
/// saying how long the machine has been awake, and `clock` giving the time of each poll.
fn wait_with(
    conn: &Connection,
    config: &Config,
    opts: &QueueWaitOptions,
    alive: &dyn Fn(u32) -> bool,
    awake: AwakeFor<'_>,
    clock: &dyn Fn() -> DateTime<Utc>,
    on_progress: &mut dyn FnMut(&QueueWaitProgress),
) -> Result<QueueWaitSummary> {
    let mut scope = HashSet::new();
    let mut repos = Vec::new();
    for slug in &opts.repos {
        let repo = find_repo(conn, config, slug)?;
        if scope.insert(repo.id) {
            repos.push(repo.slug);
        }
    }
    let scope = (!scope.is_empty()).then_some(scope);
    let mut ignores = Ignores::resolve(conn, scope.as_ref(), &opts.ignore, clock())?;
    // Read before the wait is recorded, so a cursor that can't be read records none (#4517).
    let mut seen = Seen::decode(opts.since.as_deref())?;
    // Recorded, with when it returns, so a request can be told to be in an agent's hands (#4473).
    // Only the ignored items are left to a person: one the cursor reported stays in the caller's.
    let mut repo_ids: Vec<String> = scope.iter().flatten().cloned().collect();
    repo_ids.sort();
    let mut watch = super::watch::watchers::WatchGuard::start(
        conn,
        opts.started_by,
        &repo_ids,
        &ignores.item_ids(),
        clock,
    );

    let started = Instant::now();
    let mut last_progress = started;
    // `Instant` doesn't advance while the host sleeps, so the grace only counts time the
    // runner could have written a heartbeat.
    let mut silent_since: Option<Instant> = None;
    let mut limits = StepLimits::default();
    let mut delays = StepDelays::new(&config.queue, &mut limits);
    loop {
        // The items are read before the runner. A runner that ends between the two reads leaves
        // them as they are here, or the next poll sees them.
        let mut items = list_live_items(conn)?;
        if let Some(ids) = &scope {
            items.retain(|i| ids.contains(&i.repo_id));
        }
        let now = clock();
        let runner = runner_status_with(conn, now, alive)?;
        let evaluation = evaluate(
            conn,
            items,
            &mut ignores,
            &mut seen,
            &runner,
            &mut delays,
            awake,
            &opts.exit_on,
            opts.cost_cap,
            now,
        )?;
        let mut reported = claim_delays(conn, &config.queue, evaluation.delayed, now);
        // A stuck sign goes after a delayed step, whose wait doesn't use up its report (#4090).
        if reported.is_empty() {
            reported = claim_stuck(conn, evaluation.stuck, now);
        }
        let silent = !runner.running && runner.pid.is_some_and(alive);
        let held = if silent {
            silent_since.get_or_insert_with(Instant::now).elapsed() < opts.silent_grace
        } else {
            silent_since = None;
            false
        };
        let timed_out = opts.timeout.is_some_and(|t| started.elapsed() >= t);
        let (mut outcome, mut items) = match evaluation.outcome {
            _ if !reported.is_empty() => {
                let outcome = match reported[0].delayed_step.as_ref() {
                    Some(d) => QueueWaitOutcome::Delayed(d.level),
                    None => QueueWaitOutcome::Stuck,
                };
                (Some(outcome), reported)
            }
            Some(outcome) if !held || outcome != QueueWaitOutcome::RunnerGone => {
                (Some(outcome), evaluation.items)
            }
            _ => (None, Vec::new()),
        };
        // A gone runner holds nothing, so a hold never meets `runner_gone`.
        let mut usage_hold = None;
        if outcome.is_none() && opts.exit_on.contains(&QueueWaitEvent::UsageHold) {
            usage_hold = report_usage_hold(conn, &runner, now);
            if usage_hold.is_some() {
                outcome = Some(QueueWaitOutcome::UsageHold);
            }
        }
        // Like a parked item, a held base needs a person, and ends every wait while it holds,
        // but one whose hold the cursor reported (#4517).
        let mut branch_suites = Vec::new();
        let mut seen_suites = None;
        if outcome.is_none() && opts.exit_on.contains(&QueueWaitEvent::BranchSuitesFailed) {
            let (old, new): (Vec<_>, Vec<_>) = held_suites(conn, &repos)?
                .into_iter()
                .partition(|row| seen.suite_seen(row));
            branch_suites = new;
            seen_suites = Some(old);
            if !branch_suites.is_empty() {
                outcome = Some(QueueWaitOutcome::BranchSuitesFailed);
            }
        }
        let mut disk_hold = None;
        if outcome.is_none() && opts.exit_on.contains(&QueueWaitEvent::DiskHold) {
            disk_hold = report_disk_hold(conn, &runner);
            if disk_hold.is_some() {
                outcome = Some(QueueWaitOutcome::DiskHold);
            }
        }
        // After everything else, `nothing_to_run` too (#4748). Only a returned report is recorded.
        let mut readies = None;
        if outcome.is_none() && opts.exit_on.contains(&QueueWaitEvent::ReleaseReady) {
            let found = release::ready_releases(conn, &repos)?;
            // Each is claimed, so that one result reports them all.
            let claimed = found
                .iter()
                .filter(|ready| release::claim_release(conn, ready))
                .count();
            if claimed > 0 {
                outcome = Some(QueueWaitOutcome::ReleaseReady);
            }
            readies = Some(found);
        }
        if outcome.is_none() && timed_out {
            outcome = Some(QueueWaitOutcome::Timeout);
        }
        if let Some(outcome) = outcome {
            let readies = match readies {
                Some(found) => found,
                None => release::ready_releases(conn, &repos)?,
            };
            let releases = release::with_start(conn, config, readies);
            let mut cursor = CursorBuilder::default();
            for w in items
                .iter()
                .chain(&evaluation.seen)
                .chain(&evaluation.ignored)
            {
                match w.cause {
                    c if c.needs_person() => cursor.note_item(conn, &seen, w, now)?,
                    QueueWaitCause::OverCost => {
                        if let Some(cap) = opts.cost_cap {
                            cursor.note_cost(&w.item, cap);
                        }
                    }
                    _ => {}
                }
            }
            for note in evaluation.cost_notes {
                cursor.add_cost(note);
            }
            for row in &branch_suites {
                cursor.note_suite(row);
            }
            // The held bases the cursor reported stay reported while their hold lasts.
            let seen_suites = match seen_suites {
                Some(rows) => rows,
                None if seen.has_suites() => held_suites(conn, &repos)?
                    .into_iter()
                    .filter(|row| seen.suite_seen(row))
                    .collect(),
                None => Vec::new(),
            };
            for row in &seen_suites {
                cursor.note_suite(row);
            }
            // One listed for its delayed step isn't listed again, nor one listed twice: the new
            // items, then the seen ones, then the ignored ones.
            for w in evaluation.seen.into_iter().chain(evaluation.ignored) {
                if items.iter().all(|i| i.item.id != w.item.id) {
                    items.push(w);
                }
            }
            set_agent_may(conn, config, &mut items, clock());
            watch.outcome = outcome.as_str().to_string();
            return Ok(QueueWaitSummary {
                outcome,
                waited_secs: started.elapsed().as_secs(),
                repos,
                remaining: evaluation.remaining,
                runner,
                items,
                nothing_to_ignore: ignores.nothing_to_ignore,
                cost_cap: opts.cost_cap,
                usage_hold,
                disk_hold,
                branch_suites,
                releases,
                cursor: cursor.encode(),
            });
        }
        if last_progress.elapsed() >= opts.progress_interval {
            last_progress = Instant::now();
            on_progress(&QueueWaitProgress {
                remaining: evaluation.remaining,
                waited_secs: started.elapsed().as_secs(),
            });
        }
        let nap = match opts.timeout {
            Some(t) => opts.poll_interval.min(t.saturating_sub(started.elapsed())),
            None => opts.poll_interval,
        };
        std::thread::sleep(nap);
    }
}

/// Whether a list of notes sets an item aside, given how its present need compares with the one
/// noted (`noted`). A second open gate beside the noted one, `on_gate` when a wait ends for
/// gates, becomes the item's `waiting_gate`; `other_list` is whether another list already set the
/// item aside, which makes it count only when it needs a person.
fn set_aside(
    noted: Noted,
    needs_person: bool,
    other_list: bool,
    on_gate: bool,
    waiting_gate: &mut Option<WaitGateSummary>,
) -> bool {
    match noted {
        Noted::No => false,
        // A noted failure that is being fixed needs nobody: it is as any other.
        Noted::Yes => needs_person,
        Noted::ButGate(_) if other_list => needs_person,
        Noted::ButGate(gate) if on_gate => {
            *waiting_gate = Some(*gate);
            false
        }
        Noted::ButGate(_) => true,
    }
}

/// The held base branches of `repos` (every repo when empty).
fn held_suites(
    conn: &Connection,
    repos: &[String],
) -> Result<Vec<super::branch_suites::BranchSuitesStatus>> {
    let mut rows = super::branch_suites::held_rows(conn)?;
    if !repos.is_empty() {
        rows.retain(|row| repos.contains(&row.repo));
    }
    Ok(rows)
}

/// Set on each of `items` whether an agent may answer its request at `now` (#4514). When that
/// can't be read it is logged and left unset, and the wait returns all the same.
fn set_agent_may(
    conn: &Connection,
    config: &Config,
    items: &mut [QueueWaitItem],
    now: DateTime<Utc>,
) {
    let mut may = {
        let pairs: Vec<(&QueueItem, Option<&WaitGateSummary>)> = items
            .iter()
            .map(|w| (&w.item, w.waiting_gate.as_ref()))
            .collect();
        super::watch::agent_may_by_item_or_empty(conn, config, now, &pairs)
    };
    for w in items {
        w.agent_may = may.remove(&w.item.id);
    }
}

/// ` (a person's)` when no agent may answer `w`'s request now (#4514), else nothing.
fn persons_mark(w: &QueueWaitItem) -> &'static str {
    match &w.agent_may {
        Some(may) if !may.allowed => " (a person's)",
        _ => "",
    }
}

/// One-line progress message, e.g. `3 queue items left to run (waited 12m)`.
pub fn format_queue_wait_progress(p: &QueueWaitProgress) -> String {
    format!(
        "{} left to run (waited {}m)",
        count_items(p.remaining),
        p.waited_secs / 60
    )
}

fn count_items(n: usize) -> String {
    format!("{n} queue item{}", if n == 1 { "" } else { "s" })
}

/// The JSON shared by `conductor queue wait --json` and `conductor_queue_wait`.
pub fn wait_json(s: &QueueWaitSummary) -> Value {
    let items: Vec<Value> = s
        .items
        .iter()
        .map(|w| {
            let i = &w.item;
            let mut item = json!({
                "id": i.id,
                "repo": i.repo_slug,
                "ticket": i.ticket_source_id,
                "title": i.ticket_title,
                "url": i.ticket_url,
                "state": i.state,
                "cause": w.cause,
                "ignored": w.ignored,
                "seen": w.seen,
                "pr_number": i.pr_number,
                "parked_reason": i.parked_reason,
                "parked_from": i.parked_from,
                "sign_off": i.sign_off,
                "run_id": w.run_id(),
                "workflow_run_id": i.workflow_run_id,
                "prepare_run_id": i.prepare_run_id,
                "merge_run_id": i.merge_run_id,
                "run_status": w.run_status,
                "delayed_step": w.delayed_step.as_ref().map(QueueStatusDelay::from),
                "waiting_gate": w.waiting_gate.as_ref().map(|g| QueueStatusGate {
                    agent_may: w.agent_may.clone(),
                    ..QueueStatusGate::from(g)
                }),
                "retry": w.retry,
                "waiting_after": w.waiting_after,
                "being_fixed": i.being_fixed_now(),
                "check": i.check,
                "cost_usd": w.cost_usd,
                "agent_may": w.agent_may,
            });
            // The returned stuck sign (#4090), only on an item returned for one.
            if let (Some(sign), Some(fields)) = (&w.stuck_sign, item.as_object_mut()) {
                fields.insert("stuck_sign".to_string(), json!(sign));
            }
            // The script wait (#4616), only on an item listed for one.
            if let (Some(wait), Some(fields)) = (&w.script_wait, item.as_object_mut()) {
                fields.insert("script_wait".to_string(), json!(wait));
            }
            item
        })
        .collect();
    json!({
        "outcome": s.outcome,
        "waited_secs": s.waited_secs,
        "repos": s.repos,
        "remaining": s.remaining,
        "runner": s.runner,
        "items": items,
        "nothing_to_ignore": s.nothing_to_ignore,
        "cost_cap": s.cost_cap,
        "usage_hold": s.usage_hold,
        "disk_hold": s.disk_hold,
        "branch_suites": s.branch_suites,
        "releases": s.releases.iter().map(|r| &r.release).collect::<Vec<_>>(),
        "cursor": s.cursor,
    })
}

/// Human-readable summary. Starts with `outcome: <x>`, and names the next command for each
/// item that needs a person.
pub fn format_queue_wait(s: &QueueWaitSummary) -> String {
    let mut out = format!("outcome: {}\n", s.outcome.as_str());
    if !s.repos.is_empty() {
        out.push_str(&format!("repos: {}\n", s.repos.join(", ")));
    }
    out.push_str(&format!(
        "waited: {}s\nleft to run: {}\n",
        s.waited_secs, s.remaining
    ));
    let mut in_seen = false;
    let mut in_ignored = false;
    for w in &s.items {
        // They come last, the ignored after the seen.
        if w.ignored && !in_ignored {
            in_ignored = true;
            out.push_str("ignored, still waiting for a person:\n");
        } else if w.seen && !w.ignored && !in_seen {
            in_seen = true;
            out.push_str("seen, still waiting for a person:\n");
        }
        let label = w.item.label();
        let reason = w.item.parked_reason.as_deref().unwrap_or("no reason given");
        let persons = persons_mark(w);
        let run = w
            .run_id()
            .map(|id| format!("  run: {id}\n"))
            .unwrap_or_default();
        match (w.cause, &w.waiting_gate) {
            (QueueWaitCause::Gate, Some(g)) => {
                out.push_str(&format!(
                    "gate: {label} ({}) waits at {} [{}]{persons}\n",
                    w.item.state, g.step_name, g.gate_type
                ));
                if let Some(prompt) = &g.prompt {
                    let mut lines = prompt.lines();
                    out.push_str(&format!("  prompt: {}\n", lines.next().unwrap_or("")));
                    for line in lines {
                        out.push_str(format!("    {line}").trim_end());
                        out.push('\n');
                    }
                }
                out.push_str(&format!(
                    "  step ID: {}\n  next: {}\n",
                    g.step_id,
                    g.approve_command()
                ));
            }
            (QueueWaitCause::Dependency, _) => {
                out.push_str(&format!("waiting: {label}: {reason}\n"));
            }
            (QueueWaitCause::ScriptWait, _) => {
                // It always has its wait.
                if let Some(wait) = &w.script_wait {
                    out.push_str(&format!(
                        "script waits for you: {label} ({}): {}\n{run}  step: {} (step ID: \
                         {})\n  next: tell the owner; nothing to run, the script goes on once it \
                         is done\n",
                        w.item.state,
                        crate::workflow::script_wait_message(&wait.message),
                        wait.step_name,
                        wait.step_id,
                    ));
                }
            }
            (QueueWaitCause::Paused, _) => {
                out.push_str(&format!(
                    "held by the queue pause: {label} ({})\n",
                    w.item.state
                ));
            }
            (QueueWaitCause::RunPaused, _) => {
                let run = w.item.own_run_id().unwrap_or_default();
                out.push_str(&format!(
                    "paused: {label} ({}): its run {run} is paused, which isn't a failure; it \
                     goes on after `conductor workflow resume {run}`\n",
                    w.item.state
                ));
            }
            (QueueWaitCause::LeftToRun, _) => {
                let lag = w.run_lag().map(|l| format!("; {l}")).unwrap_or_default();
                out.push_str(&format!("left to run: {label} ({}{lag})\n", w.item.state));
            }
            (QueueWaitCause::Delayed(_), _) => {
                // Both always have their step.
                if let Some(d) = &w.delayed_step {
                    out.push_str(&format!(
                        "{}: {label} ({}): {}\n{run}  step ID: {}\n  next: conductor workflow \
                         step-log {} {}\n",
                        d.level.as_str(),
                        w.item.state,
                        d.describe(),
                        d.step_id,
                        d.run_id,
                        d.step_name
                    ));
                }
            }
            (QueueWaitCause::Stuck, _) => {
                // It always has its sign.
                if let Some(sign) = &w.stuck_sign {
                    out.push_str(&format!(
                        "stuck: {label} ({}): {}\n{run}  step ID: {}\n  next: conductor workflow \
                         step-log {} {}; it goes on, nothing was stopped\n",
                        w.item.state,
                        sign.describe(),
                        sign.step_id,
                        sign.run_id,
                        sign.step_name
                    ));
                }
            }
            (QueueWaitCause::OverCost, _) => {
                let cost = w.cost_usd.unwrap_or_default();
                let cap = s.cost_cap.unwrap_or_default();
                out.push_str(&format!(
                    "over cost: {label} ({}): ${cost:.2} is over the cap of ${cap:.2}\n{run}",
                    w.item.state
                ));
                if let Some(id) = w.run_id() {
                    out.push_str(&format!(
                        "  next: conductor workflow run-stats {id}; stop it, or raise --cost-cap\n"
                    ));
                }
            }
            (QueueWaitCause::NotReady, _) => {
                out.push_str(&format!("not ready: {label}: {reason}{persons}\n"));
                if let Some(questions) = w.item.check.as_ref().and_then(|c| c.questions.as_deref())
                {
                    for line in crate::queue::check::question_lines(questions).take(5) {
                        out.push_str(&format!("  {line}\n"));
                    }
                }
                out.push_str(&format!(
                    "  next: answer on the ticket ({}), or conductor queue approve {label} to \
                     start it anyway\n",
                    w.item.ticket_url
                ));
            }
            (QueueWaitCause::Parked | QueueWaitCause::Gate, _) => {
                if park_kind(&w.item) == Some(ParkKind::SignOff) {
                    out.push_str(&format!(
                        "sign-off: {label}: {reason}{persons}\n{run}  next: conductor queue \
                         approve {label}\n"
                    ));
                    continue;
                }
                let shown = match park_kind(&w.item) {
                    Some(ParkKind::AlreadyFixed) => "already fixed",
                    _ => "failed",
                };
                out.push_str(&format!("{shown}: {label}: {reason}{persons}\n{run}"));
                if let Some(option) = w.retry.as_ref().and_then(RetryPlan::recommended) {
                    out.push_str(&format!("  retry: {}\n", option.description));
                }
                let command = match &w.retry {
                    Some(plan) => plan.command(&label),
                    None => format!("conductor queue retry {label}"),
                };
                out.push_str(&format!("  next: {command}\n"));
            }
        }
    }
    for label in &s.nothing_to_ignore {
        out.push_str(&format!(
            "nothing to ignore: {label} needed nobody when the wait started\n"
        ));
    }
    if s.outcome == QueueWaitOutcome::NothingToRun {
        if let Some(pause) = &s.runner.pause {
            let reason = pause
                .reason
                .as_deref()
                .map(|r| format!(": {r}"))
                .unwrap_or_default();
            out.push_str(&format!(
                "the queue is paused since {}{reason}\nnext: conductor queue resume\n",
                pause.since
            ));
        }
    }
    if let Some(hold) = &s.usage_hold {
        let said = hold
            .message
            .as_deref()
            .map(|m| format!(": {m}"))
            .unwrap_or_default();
        out.push_str(&format!(
            "the runner holds new starts for the usage limit until {}{said}\nnothing to do: it \
             starts them again then\n",
            hold.resets_at
        ));
    }
    if let Some(hold) = &s.disk_hold {
        out.push_str(&format!(
            "the runner starts nothing new until there is disk space, since {}: {}\nnothing to \
             do if space frees itself: it starts them again then; runs in flight go on\n",
            hold.since,
            hold.describe()
        ));
    }
    for row in &s.branch_suites {
        out.push_str(&super::branch_suites::format_hold(row));
    }
    for ready in &s.releases {
        out.push_str(&release_line(ready));
    }
    if s.outcome == QueueWaitOutcome::RunnerGone {
        let ended: Vec<String> = s
            .items
            .iter()
            .filter_map(|w| {
                w.run_lag()
                    .map(|lag| format!("  {} ({}): {lag}\n", w.item.label(), w.item.state))
            })
            .collect();
        if !ended.is_empty() {
            out.push_str("runs ended, waiting for the runner to record them:\n");
            out.extend(ended);
        }
        out.push_str("next: conductor queue run\n");
    }
    out
}

/// `<repo> <version> is ready to release: all its issues are closed. N tickets wait for it. Start
/// the release: <commands>`, the last two parts only when they apply (#4748).
fn release_line(ready: &ReadyRelease) -> String {
    let r = &ready.release;
    let mut line = format!(
        "{} {} is ready to release: all its issues are closed.",
        r.repo, r.version
    );
    match r.waiting.len() {
        0 => {}
        1 => line.push_str(" 1 ticket waits for it."),
        n => line.push_str(&format!(" {n} tickets wait for it.")),
    }
    if let Some(start) = &ready.start {
        line.push_str(&format!(" Start the release: {start}"));
    }
    line.push('\n');
    line
}

#[cfg(test)]
mod tests {
    #[test]
    fn needs_person_is_the_gate_parked_not_ready_and_script_wait_causes() {
        use super::QueueWaitCause as C;
        for c in [C::Gate, C::Parked, C::NotReady, C::ScriptWait] {
            assert!(c.needs_person(), "{c:?}");
        }
        for c in [
            C::Dependency,
            C::LeftToRun,
            C::Paused,
            C::Stuck,
            C::OverCost,
        ] {
            assert!(!c.needs_person(), "{c:?}");
        }
    }

    use crate::queue::list_items;
    use crate::test_helpers::queue_fixture::check;
    use runkon_pool::PoolKey;

    use super::*;
    use crate::queue::check::{upsert_verdict, StoredVerdict};
    use crate::queue::cost::tests::{link_child, spend};
    use crate::queue::runkon::item::AGENT_POOL;
    use crate::queue::{
        add_items, edit_item, inherit_wait, park_item, resolve_item, seed_runner_at, set_merge_run,
        set_run, set_state, stop_seeded_runner, suspend_for_place, CheckState, ItemCheck, ItemHold,
        SignOff, Verdict, DEFAULT_WORKFLOW,
    };
    use crate::test_helpers::{
        create_test_conn, insert_test_repo, insert_test_wf_run, insert_test_wf_step, make_ticket,
        t0,
    };
    use crate::tickets::TicketSyncer;

    const RUNNER_PID: u32 = 4242;

    struct Fixture {
        conn: Connection,
        config: Config,
    }

    impl Fixture {
        /// `alpha` with tickets 1 to 3 and `beta` with ticket 9, all queued as `pending`, and a
        /// live runner.
        fn new() -> Self {
            let f = Fixture {
                conn: create_test_conn(),
                config: Config::default(),
            };
            let repos: [(&str, &str, &[&str]); 2] =
                [("r1", "alpha", &["1", "2", "3"]), ("r2", "beta", &["9"])];
            for (id, slug, numbers) in repos {
                insert_test_repo(&f.conn, id, slug, &format!("/tmp/queue-wait-{slug}"));
                let syncer = TicketSyncer::new(&f.conn);
                let tickets: Vec<_> = numbers
                    .iter()
                    .map(|n| {
                        syncer.upsert_tickets(id, &[make_ticket(n, "t")]).unwrap();
                        syncer.get_by_source_id(id, n).unwrap()
                    })
                    .collect();
                let repo = find_repo(&f.conn, &f.config, slug).unwrap();
                add_items(&f.conn, &repo, &tickets, "main", DEFAULT_WORKFLOW).unwrap();
            }
            f.runner(0);
            f
        }

        /// The runner took its lease, of a minute, `age_secs` ago, and hasn't renewed it since.
        fn runner(&self, age_secs: i64) {
            self.runner_of(RUNNER_PID, age_secs);
        }

        fn runner_of(&self, pid: u32, age_secs: i64) {
            let at = t0() - chrono::Duration::seconds(age_secs);
            seed_runner_at(&self.conn, pid, "test", chrono::Duration::minutes(1), at);
        }

        fn no_runner(&self) {
            stop_seeded_runner(&self.conn);
        }

        fn id(&self, spec: &str) -> String {
            resolve_item(&self.conn, spec).unwrap().id
        }

        fn set(&self, state: QueueState, specs: &[&str]) {
            for spec in specs {
                set_state(&self.conn, &self.id(spec), state, None).unwrap();
            }
        }

        fn park(&self, spec: &str, from: ParkedFrom, sign_off: Option<SignOff>) {
            let id = self.id(spec);
            park_item(&self.conn, &id, "the reason", from, None, sign_off, None).unwrap();
        }

        /// Give the item a run with a waiting gate of `gate_type`, as its merge when `merging`.
        fn gate(&self, spec: &str, run: &str, gate_type: &str, merging: bool) {
            insert_test_wf_run(&self.conn, run, "wf", "waiting", None);
            insert_test_wf_step(
                &self.conn,
                &format!("{run}-gate"),
                run,
                "the-gate",
                "gate",
                "waiting",
                0,
                "2026-01-01T00:00:00Z",
                None,
                None,
            );
            self.conn
                .execute(
                    "UPDATE workflow_run_steps SET gate_type = ?1 WHERE workflow_run_id = ?2",
                    [gate_type, run],
                )
                .unwrap();
            let id = self.id(spec);
            if merging {
                set_merge_run(&self.conn, &id, Some(run)).unwrap();
                self.set(QueueState::Merging, &[spec]);
            } else {
                set_run(&self.conn, &id, run).unwrap();
                self.set(QueueState::Gated, &[spec]);
            }
        }

        /// Wait with a 30 ms timeout, over `repos`.
        fn wait(&self, repos: &[&str]) -> QueueWaitSummary {
            self.try_wait(&options(repos), &mut |_| {}).unwrap()
        }

        fn try_wait(
            &self,
            opts: &QueueWaitOptions,
            on_progress: &mut dyn FnMut(&QueueWaitProgress),
        ) -> Result<QueueWaitSummary> {
            let alive = |pid| pid == RUNNER_PID;
            // Not asleep lately, whatever this machine did.
            let awake = || -> Option<Duration> { None };
            // Every poll is at `t0()`, the time the fixture seeds at.
            let clock = t0;
            wait_with(
                &self.conn,
                &self.config,
                opts,
                &alive,
                &awake,
                &clock,
                on_progress,
            )
        }
    }

    fn options(repos: &[&str]) -> QueueWaitOptions {
        QueueWaitOptions {
            repos: repos.iter().map(|s| s.to_string()).collect(),
            timeout: Some(Duration::from_millis(30)),
            poll_interval: Duration::from_millis(5),
            ..Default::default()
        }
    }

    /// `(label, cause)` of every item in the summary.
    fn causes(s: &QueueWaitSummary) -> Vec<(String, QueueWaitCause)> {
        s.items.iter().map(|i| (i.item.label(), i.cause)).collect()
    }

    #[test]
    fn exit_codes_match_the_documented_ones() {
        let codes = [
            (QueueWaitOutcome::NothingToRun, 0),
            (QueueWaitOutcome::Timeout, 2),
            (QueueWaitOutcome::Delayed(DelayLevel::Stalled), 3),
            (QueueWaitOutcome::GateWaiting, 4),
            (QueueWaitOutcome::Parked, 5),
            (QueueWaitOutcome::RunnerGone, 6),
            (QueueWaitOutcome::Delayed(DelayLevel::Slow), 7),
            (QueueWaitOutcome::OverCost, 8),
            (QueueWaitOutcome::UsageHold, 9),
            (QueueWaitOutcome::DiskHold, 10),
            (QueueWaitOutcome::BranchSuitesFailed, 11),
            (QueueWaitOutcome::Stuck, 12),
            (QueueWaitOutcome::ReleaseReady, 13),
            (QueueWaitOutcome::ScriptWaiting, 14),
        ];
        for (outcome, code) in codes {
            assert_eq!(outcome.exit_code(), code);
            assert_eq!(json!(outcome), outcome.as_str());
        }
    }

    #[test]
    fn times_out_while_the_runner_works_and_leaves_the_items_alone() {
        let f = Fixture::new();
        f.set(QueueState::Ready, &["alpha#2"]);
        f.set(QueueState::Running, &["alpha#3"]);
        let before: Vec<_> = list_items(&f.conn).unwrap();
        let s = f.wait(&[]);
        assert_eq!(s.outcome, QueueWaitOutcome::Timeout);
        assert_eq!((s.remaining, s.items.len()), (4, 0));
        // `refresh` would have made the pending items ready.
        for (b, a) in before.iter().zip(list_items(&f.conn).unwrap()) {
            assert_eq!((b.state, &b.updated_at), (a.state, &a.updated_at));
        }
    }

    #[test]
    fn nothing_to_run_when_every_item_ended_or_the_queue_is_empty() {
        let f = Fixture::new();
        f.no_runner();
        f.set(QueueState::Merged, &["alpha#1", "alpha#2", "beta#9"]);
        f.set(QueueState::Closed, &["alpha#3"]);
        let s = f.wait(&[]);
        assert_eq!(s.outcome, QueueWaitOutcome::NothingToRun);
        assert!(s.items.is_empty());

        for item in list_items(&f.conn).unwrap() {
            crate::queue::change::remove_item_at(&f.conn, &item.id, t0()).unwrap();
        }
        assert_eq!(f.wait(&[]).outcome, QueueWaitOutcome::NothingToRun);
    }

    #[test]
    fn a_gate_goes_before_a_park_and_both_are_listed() {
        let f = Fixture::new();
        f.park("alpha#1", ParkedFrom::Run, None);
        assert_eq!(f.wait(&[]).outcome, QueueWaitOutcome::Parked);

        f.gate("alpha#2", "run2", "human_approval", false);
        let s = f.wait(&[]);
        assert_eq!(s.outcome, QueueWaitOutcome::GateWaiting);
        assert_eq!(
            causes(&s),
            [
                ("alpha#1".to_string(), QueueWaitCause::Parked),
                ("alpha#2".to_string(), QueueWaitCause::Gate),
            ]
        );
        assert_eq!(s.items[1].run_id(), Some("run2"));
    }

    #[test]
    fn a_merge_at_a_gate_counts_only_when_a_person_must_answer() {
        let f = Fixture::new();
        f.gate("alpha#1", "merge1", "pr_checks", true);
        assert_eq!(f.wait(&[]).outcome, QueueWaitOutcome::Timeout);

        f.gate("alpha#2", "merge2", "human_review", true);
        let s = f.wait(&[]);
        assert_eq!(s.outcome, QueueWaitOutcome::GateWaiting);
        assert_eq!(causes(&s), [("alpha#2".to_string(), QueueWaitCause::Gate)]);
        let json = wait_json(&s);
        assert_eq!(json["items"][0]["state"], "merging");
        assert_eq!(json["items"][0]["run_id"], "merge2");
        assert_eq!(json["items"][0]["waiting_gate"]["step_name"], "the-gate");
        assert_eq!(json["items"][0]["waiting_gate"]["step_id"], "merge2-gate");
        let text = format_queue_wait(&s);
        assert!(
            text.contains("conductor workflow gate-approve merge2 --step-id merge2-gate"),
            "{text}"
        );
    }

    /// The run goes on to a child run that stops at a gate of its own (#4085). `queue status`,
    /// the needs-you list and `queue wait` all show that gate, for a ticket run and a merge.
    #[test]
    fn a_gate_in_a_child_run_after_an_answered_gate_needs_a_person() {
        for (merging, state) in [(false, "gated"), (true, "merging")] {
            let f = Fixture::new();
            f.gate("alpha#1", "run1", "human_approval", merging);
            answer(&f, "run1");
            assert_eq!(f.wait(&[]).outcome, QueueWaitOutcome::Timeout, "{state}");

            insert_test_wf_run(&f.conn, "child1", "iterate-pr", "waiting", None);
            f.conn
                .execute(
                    "UPDATE workflow_runs SET parent_workflow_run_id = 'run1' WHERE id = 'child1'",
                    [],
                )
                .unwrap();
            insert_test_wf_step(
                &f.conn,
                "child1-gate",
                "child1",
                "nested-gate",
                "gate",
                "waiting",
                0,
                "2026-01-01T00:02:00Z",
                None,
                None,
            );
            f.conn
                .execute(
                    "UPDATE workflow_run_steps SET gate_type = 'human_approval' \
                     WHERE id = 'child1-gate'",
                    [],
                )
                .unwrap();

            let entries = crate::queue::snapshot_at(&f.conn, &f.config, t0()).unwrap();
            let json = crate::queue::status_json(&entries, &RunnerStatus::default());
            let item = json["items"]
                .as_array()
                .unwrap()
                .iter()
                .find(|i| i["repo"] == "alpha" && i["ticket"] == "1")
                .unwrap();
            assert_eq!(item["state"], state);
            assert_eq!(item["needs_person"], true, "{state}");
            assert_eq!(item["waiting_gate"]["run_id"], "child1", "{state}");
            assert_eq!(item["waiting_gate"]["step_id"], "child1-gate", "{state}");
            assert_eq!(item["waiting_gate"]["step_name"], "nested-gate", "{state}");

            let needs = crate::needs_you::needs_you(&f.conn, &f.config).unwrap();
            assert_eq!(needs.requests.len(), 1, "{state}: {needs:?}");
            let request = &needs.requests[0].request;
            assert_eq!(
                request.subject,
                crate::waits::Subject::QueueItem {
                    id: f.id("alpha#1")
                }
            );
            assert_eq!(
                request.asker,
                Some(crate::waits::Subject::Run {
                    id: "child1".into()
                })
            );

            let s = f.wait(&[]);
            assert_eq!(s.outcome, QueueWaitOutcome::GateWaiting, "{state}");
            assert_eq!(causes(&s), [("alpha#1".to_string(), QueueWaitCause::Gate)]);
            assert_eq!(s.items[0].run_id(), Some("child1"), "{state}");
        }
    }

    #[test]
    fn an_answered_gate_needs_the_runner_not_a_person() {
        let f = Fixture::new();
        f.gate("alpha#1", "run1", "human_approval", false);
        f.conn
            .execute(
                "UPDATE workflow_run_steps SET gate_approved_at = '2026-01-01T00:01:00Z', \
                 status = 'completed'",
                [],
            )
            .unwrap();
        assert_eq!(f.wait(&[]).outcome, QueueWaitOutcome::Timeout);

        // A merge whose gate was answered waits for the lane, not a person (#3867).
        f.gate("alpha#2", "merge2", "human_review", true);
        answer(&f, "merge2");
        assert_eq!(f.wait(&[]).outcome, QueueWaitOutcome::Timeout);

        f.no_runner();
        f.set(QueueState::Merged, &["alpha#2", "alpha#3", "beta#9"]);
        let s = f.wait(&[]);
        assert_eq!(s.outcome, QueueWaitOutcome::RunnerGone);
        assert_eq!(
            causes(&s),
            [("alpha#1".to_string(), QueueWaitCause::LeftToRun)]
        );
    }

    /// Answer the gate of `run` as a person would.
    fn answer(f: &Fixture, run: &str) {
        f.conn
            .execute(
                "UPDATE workflow_run_steps SET gate_approved_at = '2026-01-01T00:01:00Z', \
                 gate_approved_by = 'someone', ended_at = '2026-01-01T00:01:00Z', \
                 status = 'completed' WHERE workflow_run_id = ?1",
                [run],
            )
            .unwrap();
    }

    /// `needs_person` for the item, with its gate read from the database. Checks that it agrees
    /// with the item's person request in a snapshot (#3924), which is set exactly when a person
    /// is needed unless a claim holds it.
    fn needs(f: &Fixture, spec: &str) -> bool {
        let item = resolve_item(&f.conn, spec).unwrap();
        let gate = crate::queue::readiness::try_waiting_gate(&f.conn, &item).unwrap();
        let needs = crate::queue::person::needs_person_at(&item, gate.as_ref(), t0());
        let request = person_request_of(f, spec);
        if request.as_ref().is_none_or(|r| r.claim.is_none()) {
            assert_eq!(request.is_some(), needs, "{spec}: {request:?}");
        }
        assert_eq!(
            request.as_ref().is_some_and(|r| r.needs_person_at(t0())),
            needs,
            "{spec}: {request:?}"
        );
        needs
    }

    /// The person request of the item in a snapshot; `None` when it isn't listed (finished).
    fn person_request_of(f: &Fixture, spec: &str) -> Option<PersonRequest> {
        crate::queue::snapshot_at(&f.conn, &f.config, t0())
            .unwrap()
            .into_iter()
            .find(|e| e.item.label() == spec)
            .and_then(|e| e.person_request)
    }

    #[test]
    fn needs_person_for_each_case() {
        let f = Fixture::new();
        // A gate a person has to answer, in a ticket run and in a merge.
        f.gate("alpha#1", "run1", "human_approval", false);
        f.gate("alpha#2", "merge2", "human_review", true);
        assert!(needs(&f, "alpha#1"));
        assert!(needs(&f, "alpha#2"));

        // Gates conductor decides itself.
        f.gate("alpha#3", "run3", "pr_checks", false);
        f.gate("beta#9", "merge9", "quality_gate", true);
        assert!(!needs(&f, "alpha#3"));
        assert!(!needs(&f, "beta#9"));

        // Answered: the run waits for a slot, the merge for the lane.
        answer(&f, "run1");
        answer(&f, "merge2");
        assert!(!needs(&f, "alpha#1"));
        assert!(!needs(&f, "alpha#2"));

        // Failed (from the run, from the merge, a legacy row) and a sign-off.
        f.park("alpha#1", ParkedFrom::Run, None);
        f.park("alpha#2", ParkedFrom::Merge, None);
        f.park("alpha#3", ParkedFrom::Merge, Some(SignOff::Needed));
        assert!(needs(&f, "alpha#1"));
        assert!(needs(&f, "alpha#2"));
        assert!(needs(&f, "alpha#3"));
        f.set(QueueState::Failed, &["alpha#1"]);
        assert!(needs(&f, "alpha#1"));

        // Only waiting behind another item.
        f.park("beta#9", ParkedFrom::Dependency, None);
        assert!(!needs(&f, "beta#9"));

        // A failure marked as being fixed: a failed request with a claim, which needs no person
        // until the mark runs out.
        crate::queue::mark_fixing(
            &f.conn,
            "alpha#1",
            "fixing it",
            None,
            t0(),
            crate::queue::Actor::Person,
        )
        .unwrap();
        assert!(!needs(&f, "alpha#1"));
        let request = person_request_of(&f, "alpha#1").unwrap();
        assert_eq!(request.kind, crate::waits::PersonRequestKind::Failed);
        let claim = request.claim.clone().unwrap();
        assert_eq!(claim.note.as_deref(), Some("fixing it"));
        assert_eq!(claim.by, crate::waits::Claimant::Person { name: None });
        edit_item(&f.conn, &f.id("alpha#1"), |item| {
            let mark = item.being_fixed.as_mut().unwrap();
            mark.until = "2000-01-01T00:00:00Z".into();
        })
        .unwrap();
        assert!(needs(&f, "alpha#1"));
        assert_eq!(person_request_of(&f, "alpha#1").unwrap().claim, None);

        for state in [
            QueueState::Pending,
            QueueState::Ready,
            QueueState::Running,
            QueueState::Approved,
            QueueState::Merged,
            QueueState::Closed,
        ] {
            f.set(state, &["beta#9"]);
            assert!(!needs(&f, "beta#9"), "{state:?}");
        }
    }

    /// A ticket found ready but edited during its check (#4220) waits for the runner's re-check,
    /// not a person, whether or not its time is up.
    #[test]
    fn a_settling_item_needs_no_person_and_is_left_to_run_for_the_runner() {
        use crate::test_helpers::queue_fixture::mark_settling;
        let f = Fixture::new();
        f.set(QueueState::Merged, &["alpha#3"]);
        let until = (t0() + chrono::Duration::seconds(90)).to_rfc3339();
        mark_settling(&f.conn, &f.id("alpha#1"), &until);
        mark_settling(&f.conn, &f.id("alpha#2"), "2000-01-01T00:00:00Z");
        for spec in ["alpha#1", "alpha#2"] {
            assert!(!needs(&f, spec), "{spec}");
            assert!(person_request_of(&f, spec).is_none(), "{spec}");
            let item = resolve_item(&f.conn, spec).unwrap();
            assert_eq!(item.shown_state(), "settling", "{spec}");
            assert_eq!(park_kind(&item), Some(ParkKind::Settling), "{spec}");
            assert_eq!(item.check_state(), Some(CheckState::Held), "{spec}");
        }
        let shown = resolve_item(&f.conn, "alpha#1").unwrap();
        assert_eq!(
            shown.check.unwrap().settling_until.as_deref(),
            Some(until.as_str())
        );

        // Neither parked nor nothing to run: the wait goes on.
        let s = f.wait(&["alpha"]);
        assert_eq!(s.outcome, QueueWaitOutcome::Timeout);
        assert_eq!(s.remaining, 2);

        // Only the runner checks them again.
        f.no_runner();
        let s = f.wait(&["alpha"]);
        assert_eq!(s.outcome, QueueWaitOutcome::RunnerGone);
        assert_eq!(
            causes(&s),
            [
                ("alpha#1".to_string(), QueueWaitCause::LeftToRun),
                ("alpha#2".to_string(), QueueWaitCause::LeftToRun),
            ]
        );
    }

    #[test]
    fn a_paused_queue_does_not_wait_for_a_settling_item() {
        let f = Fixture::new();
        f.set(QueueState::Merged, &["alpha#2", "alpha#3"]);
        let until = (t0() + chrono::Duration::seconds(90)).to_rfc3339();
        crate::test_helpers::queue_fixture::mark_settling(&f.conn, &f.id("alpha#1"), &until);
        pause(&f, false);
        let s = f.wait(&["alpha"]);
        assert_eq!(s.outcome, QueueWaitOutcome::NothingToRun);
        assert_eq!(
            causes(&s),
            [("alpha#1".to_string(), QueueWaitCause::Paused)]
        );
    }

    #[test]
    fn an_answered_gate_waiting_for_a_slot_shows_ready_and_keeps_gated() {
        let f = Fixture::new();
        f.gate("alpha#1", "run1", "human_approval", false);
        let entries = crate::queue::snapshot_at(&f.conn, &f.config, t0()).unwrap();
        let open = entries
            .iter()
            .find(|e| e.item.label() == "alpha#1")
            .unwrap();
        assert!(open.needs_person());
        assert_eq!(open.needs_person_reason(), Some(NeedsPerson::Gate));
        assert_eq!(open.shown_state(), "gated");

        answer(&f, "run1");
        suspend_for_place(&f.conn, "run1", &PoolKey::new(AGENT_POOL), "implement");
        let entries = crate::queue::snapshot_at(&f.conn, &f.config, t0()).unwrap();
        let (pos, held) = entries
            .iter()
            .enumerate()
            .find(|(_, e)| e.item.label() == "alpha#1")
            .unwrap();
        assert!(held.waiting_for_slot.is_some());
        assert!(!held.needs_person());
        assert_eq!(held.needs_person_reason(), None);
        assert_eq!(held.shown_state(), "ready");
        let json = crate::queue::status_json(&entries, &RunnerStatus::default());
        let item = &json["items"][pos];
        assert_eq!(item["state"], "gated");
        assert_eq!(item["needs_person"], false);
        assert_eq!(item["waiting_for_slot"]["step_name"], "the-gate");
    }

    #[test]
    fn a_dependency_park_alone_is_nothing_to_run_but_is_listed() {
        let f = Fixture::new();
        f.set(QueueState::Merged, &["alpha#1", "alpha#2"]);
        f.park("alpha#3", ParkedFrom::Dependency, None);
        f.park("beta#9", ParkedFrom::Run, None);

        let s = f.wait(&["alpha"]);
        assert_eq!(s.outcome, QueueWaitOutcome::NothingToRun);
        assert_eq!(
            causes(&s),
            [("alpha#3".to_string(), QueueWaitCause::Dependency)]
        );
        assert!(format_queue_wait(&s).contains("waiting: alpha#3: the reason"));

        // Over the whole queue the root is the one that needs a person.
        let s = f.wait(&[]);
        assert_eq!(causes(&s), [("beta#9".to_string(), QueueWaitCause::Parked)]);
    }

    fn pause(f: &Fixture, let_merges_finish: bool) {
        crate::queue::pause_queue(
            &f.conn,
            &crate::queue::PauseRequest {
                reason: Some("cutting a release".into()),
                for_: None,
                let_merges_finish,
                in_flight: false,
                except: Vec::new(),
            },
            t0(),
        )
        .unwrap();
    }

    #[test]
    fn a_paused_queue_with_nothing_in_flight_has_nothing_to_run() {
        let f = Fixture::new();
        f.set(QueueState::Ready, &["alpha#2"]);
        pause(&f, false);

        let s = f.wait(&["alpha"]);
        assert_eq!(s.outcome, QueueWaitOutcome::NothingToRun);
        assert_eq!(s.remaining, 0);
        assert_eq!(
            causes(&s),
            [
                ("alpha#1".to_string(), QueueWaitCause::Paused),
                ("alpha#2".to_string(), QueueWaitCause::Paused),
                ("alpha#3".to_string(), QueueWaitCause::Paused),
            ]
        );
        assert!(s.runner.pause.is_some());
        let text = format_queue_wait(&s);
        assert!(
            text.contains("held by the queue pause: alpha#2 (ready)"),
            "{text}"
        );
        assert!(text.contains("next: conductor queue resume"), "{text}");
        let v = wait_json(&s);
        assert_eq!(v["items"][0]["cause"], "paused");
        assert_eq!(v["runner"]["pause"]["reason"], "cutting a release");

        // With no runner either, the pause is the answer, not a gone runner.
        f.no_runner();
        assert_eq!(f.wait(&["alpha"]).outcome, QueueWaitOutcome::NothingToRun);
    }

    #[test]
    fn a_paused_queue_waits_for_what_is_in_flight() {
        let f = Fixture::new();
        f.set(QueueState::Running, &["alpha#1"]);
        pause(&f, false);
        let s = f.wait(&["alpha"]);
        assert_eq!(s.outcome, QueueWaitOutcome::Timeout);
        assert_eq!(s.remaining, 1);

        // An approved item waits for its merge only when the pause lets merges finish.
        f.set(QueueState::Merged, &["alpha#1"]);
        f.set(QueueState::Approved, &["alpha#2"]);
        assert_eq!(f.wait(&["alpha"]).outcome, QueueWaitOutcome::NothingToRun);
        pause(&f, true);
        assert_eq!(f.wait(&["alpha"]).outcome, QueueWaitOutcome::Timeout);

        // Resumed: the pending items are left to run again.
        crate::queue::resume_queue(&f.conn, t0()).unwrap();
        f.set(QueueState::Merged, &["alpha#2"]);
        let s = f.wait(&["alpha"]);
        assert_eq!(s.outcome, QueueWaitOutcome::Timeout);
        assert_eq!(s.remaining, 1);
    }

    #[test]
    fn a_paused_queue_waits_for_a_ticket_check_in_flight() {
        let f = Fixture::new();
        edit_item(&f.conn, &f.id("alpha#1"), |item| {
            item.check = Some(ItemCheck {
                run_id: Some("check1".into()),
                ..check(CheckState::Checking)
            });
        })
        .unwrap();
        pause(&f, false);
        let s = f.wait(&["alpha"]);
        assert_eq!(s.outcome, QueueWaitOutcome::Timeout);
        assert_eq!(s.remaining, 1);
    }

    #[test]
    fn a_paused_queue_does_not_wait_for_a_held_merge() {
        let f = Fixture::new();
        f.set(QueueState::Prepared, &["alpha#1"]);
        edit_item(&f.conn, &f.id("alpha#1"), |item| {
            item.hold = Some(ItemHold {
                item_id: "other".into(),
                ticket_id: item.ticket_id.clone(),
            });
        })
        .unwrap();
        pause(&f, true);
        let s = f.wait(&["alpha"]);
        assert_eq!(s.outcome, QueueWaitOutcome::NothingToRun);
        assert_eq!(s.remaining, 0);
    }

    #[test]
    fn a_failed_gate_lookup_fails_the_wait() {
        let f = Fixture::new();
        f.gate("alpha#1", "run1", "human_approval", false);
        f.conn
            .execute_batch("ALTER TABLE workflow_run_steps RENAME TO steps_gone")
            .unwrap();

        let err = f.try_wait(&options(&[]), &mut |_| {}).unwrap_err();
        let message = err.to_string();
        assert!(message.contains("alpha#1"), "{message}");
        assert!(message.contains("run1"), "{message}");

        // A repo without the item doesn't look its gate up.
        assert_eq!(f.wait(&["beta"]).outcome, QueueWaitOutcome::Timeout);
    }

    #[test]
    fn a_gone_runner_lists_only_the_stranded_items() {
        let f = Fixture::new();
        f.set(QueueState::Merged, &["alpha#2"]);
        f.park("alpha#3", ParkedFrom::Dependency, None);
        f.park("beta#9", ParkedFrom::Run, None);
        f.no_runner();

        let s = f.wait(&["alpha"]);
        assert_eq!(s.outcome, QueueWaitOutcome::RunnerGone);
        assert_eq!(
            causes(&s),
            [("alpha#1".to_string(), QueueWaitCause::LeftToRun)]
        );
    }

    #[test]
    fn repos_limit_every_condition() {
        let f = Fixture::new();
        // beta is done; alpha has a parked, a gated and a pending item.
        f.set(QueueState::Merged, &["beta#9"]);
        f.park("alpha#1", ParkedFrom::Run, None);
        f.gate("alpha#2", "run2", "human_approval", false);
        let s = f.wait(&["beta"]);
        assert_eq!(s.outcome, QueueWaitOutcome::NothingToRun);
        assert_eq!((s.remaining, s.items.len()), (0, 0));
        assert_eq!(s.repos, ["beta"]);

        // A stopped runner matters only to a repo with items left.
        f.no_runner();
        assert_eq!(f.wait(&["beta"]).outcome, QueueWaitOutcome::NothingToRun);
        f.set(QueueState::Pending, &["beta#9"]);
        let s = f.wait(&["beta"]);
        assert_eq!(s.outcome, QueueWaitOutcome::RunnerGone);
        assert_eq!(
            causes(&s),
            [("beta#9".to_string(), QueueWaitCause::LeftToRun)]
        );

        let s = f.wait(&["beta", "alpha", "beta"]);
        assert_eq!(s.outcome, QueueWaitOutcome::GateWaiting);
        assert_eq!(s.repos, ["beta", "alpha"]);
    }

    #[test]
    fn an_unknown_repo_is_an_error() {
        let f = Fixture::new();
        let err = f
            .try_wait(&options(&["alpha", "nope"]), &mut |_| {})
            .unwrap_err();
        assert!(matches!(err, ConductorError::RepoNotFound { slug } if slug == "nope"));
    }

    #[test]
    fn a_dead_runner_is_reported_at_once() {
        let f = Fixture::new();
        // A fresh heartbeat, but the process is gone.
        f.runner_of(1, 0);
        let s = f.wait(&[]);
        assert_eq!(s.outcome, QueueWaitOutcome::RunnerGone);
        assert_eq!(s.items.len(), 4);
        assert!(format_queue_wait(&s).ends_with("next: conductor queue run\n"));
    }

    #[test]
    fn an_old_heartbeat_of_a_live_runner_must_last_for_the_grace() {
        let f = Fixture::new();
        f.runner(3600);
        assert_eq!(f.wait(&[]).outcome, QueueWaitOutcome::Timeout);

        // A fresh heartbeat in between starts the grace over.
        let grace = Duration::from_millis(60);
        let opts = QueueWaitOptions {
            timeout: Some(Duration::from_secs(30)),
            progress_interval: Duration::ZERO,
            silent_grace: grace,
            ..options(&[])
        };
        let mut polls = 0;
        let mut old_again = None;
        let s = f
            .try_wait(&opts, &mut |_| {
                polls += 1;
                match polls {
                    1 => f.runner(0),
                    2 => {
                        f.runner(3600);
                        old_again = Some(Instant::now());
                    }
                    _ => {}
                }
            })
            .unwrap();
        assert_eq!(s.outcome, QueueWaitOutcome::RunnerGone);
        assert!(old_again.expect("the heartbeat was renewed").elapsed() >= grace);
    }

    #[test]
    fn text_labels_an_already_fixed_park_as_such_not_as_failed() {
        let f = Fixture::new();
        let found = crate::queue::AlreadyFixed {
            run_id: "01RUN".into(),
            base: "main".into(),
            fixed_by: None,
            comment_url: None,
        };
        let id = f.id("alpha#1");
        park_item(
            &f.conn,
            &id,
            "the reason",
            ParkedFrom::Run,
            None,
            None,
            Some(&found),
        )
        .unwrap();

        let text = format_queue_wait(&f.wait(&[]));
        // In `off` no agent may retry it (#4514).
        assert!(
            text.lines()
                .any(|l| l == "already fixed: alpha#1: the reason (a person's)"),
            "{text}"
        );
        assert!(!text.contains("failed:"), "{text}");
    }

    #[test]
    fn json_and_text_explain_a_park() {
        let f = Fixture::new();
        f.park("alpha#1", ParkedFrom::Merge, Some(SignOff::Needed));
        insert_test_wf_run(&f.conn, "merge1", "verify-and-merge", "failed", None);
        set_merge_run(&f.conn, &f.id("alpha#1"), Some("merge1")).unwrap();
        f.park("alpha#2", ParkedFrom::Run, None);

        let s = f.wait(&[]);
        let json = wait_json(&s);
        assert_eq!(json["outcome"], "parked");
        assert_eq!(json["remaining"], 2);
        assert_eq!(json["runner"]["running"], true);
        let item = &json["items"][0];
        assert_eq!(item["repo"], "alpha");
        assert_eq!(item["ticket"], "1");
        assert_eq!(item["cause"], "parked");
        assert_eq!(item["parked_reason"], "the reason");
        assert_eq!(item["parked_from"], "merge");
        assert_eq!(item["sign_off"], "needed");
        assert_eq!(item["run_id"], "merge1");
        assert!(item["waiting_gate"].is_null());

        let text = format_queue_wait(&s);
        assert!(text.starts_with("outcome: parked\n"), "{text}");
        // In `off` no agent may answer either (#4514).
        assert!(
            text.contains("sign-off: alpha#1: the reason (a person's)\n"),
            "{text}"
        );
        assert!(text.contains("conductor queue approve alpha#1"), "{text}");
        assert!(
            text.contains("failed: alpha#2: the reason (a person's)\n"),
            "{text}"
        );
        assert!(
            text.contains("  retry: Starts the ticket over with a new run.\n"),
            "{text}"
        );
        assert!(text.contains("conductor queue retry alpha#2"), "{text}");
        assert!(!text.contains("parked:"), "{text}");
        assert!(item["retry"].is_null(), "a sign-off isn't retried");
        assert_eq!(json["items"][1]["state"], "parked");
        assert_eq!(
            json["items"][1]["retry"]["options"][0]["action"],
            "start_over"
        );
    }

    /// Each gate, sign-off, held check and failed item of `queue wait` says whether an agent may
    /// answer it now (#4514), under the mode in force when the wait returned, and the text marks
    /// the ones no agent may answer.
    #[test]
    fn each_request_says_whether_an_agent_may_answer_it_now() {
        let f = Fixture::new();
        let checkout = tempfile::tempdir().unwrap();
        crate::test_helpers::let_agents_act(&f.conn, "r1", checkout.path());
        f.park("alpha#1", ParkedFrom::Merge, Some(SignOff::Needed));
        f.park("alpha#2", ParkedFrom::Run, None);
        edit_item(&f.conn, &f.id("alpha#3"), |item| {
            item.state = QueueState::Parked;
            item.parked_from = Some(ParkedFrom::Run);
            item.parked_reason = Some("not ready: Which API?".into());
            item.check = Some(check(CheckState::Held));
        })
        .unwrap();
        // A gate of a kind no watch mode names, in a repo without a policy: a person's.
        f.gate("beta#9", "run9", "human_review", false);
        let modes = f.config.watch_modes();
        for mode in ["off", "night"] {
            crate::queue::watch::modes::store_mode(&f.conn, &modes, mode, None, t0()).unwrap();
            let s = f.wait(&[]);
            let json = wait_json(&s);
            let items = json["items"].as_array().unwrap().clone();
            let of = |ticket: &str| {
                items
                    .iter()
                    .find(|i| i["ticket"] == ticket)
                    .unwrap_or_else(|| panic!("{ticket} isn't listed: {json}"))
                    .clone()
            };
            let night = mode == "night";
            for ticket in ["1", "2", "3"] {
                let may = &of(ticket)["agent_may"];
                assert_eq!(may["allowed"], night, "{mode} alpha#{ticket}: {may}");
                assert_eq!(
                    may["reason"].is_null(),
                    night,
                    "{mode} alpha#{ticket}: {may}"
                );
            }
            assert_eq!(of("1")["agent_may"]["kinds"], json!(["pipeline"]));
            assert_eq!(of("2")["agent_may"]["kinds"], json!([]));
            let gate = of("9");
            assert_eq!(gate["agent_may"]["allowed"], false, "{gate}");
            assert_eq!(gate["waiting_gate"]["agent_may"], gate["agent_may"]);
            let reason = gate["agent_may"]["reason"].as_str().unwrap();
            assert!(reason.contains("this gate is a person's"), "{reason}");

            let text = format_queue_wait(&s);
            assert!(
                text.contains("waits at the-gate [human_review] (a person's)\n"),
                "{text}"
            );
            let mark = if night { "" } else { " (a person's)" };
            for line in [
                format!("sign-off: alpha#1: the reason{mark}\n"),
                format!("failed: alpha#2: the reason{mark}\n"),
                format!("not ready: alpha#3: not ready: Which API?{mark}\n"),
            ] {
                assert!(text.contains(&line), "{mode}: {line:?} in {text}");
            }
        }
    }

    /// Give `spec` a ticket run `run` with `status` and make it `running` (#3951).
    fn run_item(f: &Fixture, spec: &str, run: &str, status: &str) {
        insert_test_wf_run(&f.conn, run, "ticket-to-pr", status, None);
        set_run(&f.conn, &f.id(spec), run).unwrap();
        f.set(QueueState::Running, &[spec]);
    }

    /// Give `spec` a running ticket run `run` with a step `{run}-step` of `role` that started
    /// `minutes` ago. With no history the limit is the default, 45 minutes.
    fn working(f: &Fixture, spec: &str, run: &str, role: &str, minutes: i64) {
        run_item(f, spec, run, "running");
        let name = match role {
            "script" => "verify",
            _ => "implement",
        };
        let started = t0() - chrono::Duration::minutes(minutes);
        insert_test_wf_step(
            &f.conn,
            &format!("{run}-step"),
            run,
            name,
            role,
            "running",
            0,
            &started.to_rfc3339(),
            None,
            None,
        );
    }

    #[test]
    fn a_slow_step_ends_the_wait_once() {
        let f = Fixture::new();
        working(&f, "alpha#1", "run1", "script", 40);
        assert_eq!(f.wait(&[]).outcome, QueueWaitOutcome::Timeout);

        working(&f, "alpha#2", "run2", "script", 600);
        // Another repo's wait neither returns it nor uses up its report.
        assert_eq!(f.wait(&["beta"]).outcome, QueueWaitOutcome::Timeout);
        let s = f.wait(&[]);
        assert_eq!(s.outcome, QueueWaitOutcome::Delayed(DelayLevel::Slow));
        assert_eq!(
            causes(&s),
            [(
                "alpha#2".to_string(),
                QueueWaitCause::Delayed(DelayLevel::Slow)
            )]
        );
        assert_eq!(s.items[0].run_id(), Some("run2"));

        let json = wait_json(&s);
        assert_eq!(json["outcome"], "slow");
        assert_eq!(json["items"][0]["cause"], "slow");
        assert_eq!(json["items"][0]["state"], "running");
        let step = &json["items"][0]["delayed_step"];
        assert_eq!(step["level"], "slow");
        assert_eq!(step["run_id"], "run2");
        assert_eq!(step["step_id"], "run2-step");
        assert_eq!(step["step_name"], "verify");
        assert_eq!(step["limit_secs"], 45 * 60);
        assert_eq!(step["limit_source"], "default");
        assert!(step["elapsed_secs"].as_i64().unwrap() >= 600 * 60, "{step}");
        assert!(step["last_change_secs"].is_null(), "{step}");
        let text = format_queue_wait(&s);
        assert!(text.starts_with("outcome: slow\n"), "{text}");
        assert!(
            text.contains("slow: alpha#2 (running): verify 600 min, limit 45 min (the default; "),
            "{text}"
        );
        assert!(
            text.contains("next: conductor workflow step-log run2 verify\n"),
            "{text}"
        );

        // The next wait, of this watcher or another, goes on.
        assert_eq!(f.wait(&[]).outcome, QueueWaitOutcome::Timeout);
        // `queue status` shows it all the same.
        let entries = crate::queue::snapshot_at(&f.conn, &f.config, t0()).unwrap();
        let json = crate::queue::status_json(&entries, &RunnerStatus::default());
        let levels: Vec<_> = json["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["delayed_step"]["level"].as_str())
            .collect();
        assert_eq!(levels, [None, Some("slow"), None, None]);
    }

    /// A stuck sign on an agent step of a child run of the item's run (#4090).
    fn stuck_sign_on(f: &Fixture, run: &str) -> crate::workflow::stuck_signs::StuckSignSeen {
        let child = format!("{run}-child");
        insert_test_wf_run(&f.conn, &child, "implement-wf", "running", None);
        link_child(&f.conn, run, &child);
        let seen = crate::workflow::stuck_signs::StuckSignSeen {
            sign: crate::workflow::stuck_signs::StuckSign::NoChange,
            run_id: child,
            step_name: "implement".to_string(),
            iteration: 0,
            step_id: format!("{run}-implement"),
            agent_run_id: None,
            detail: "no change to the worktree in 20 turns (turns 1\u{2013}20)".to_string(),
            turn: 20,
            seen_at: t0().to_rfc3339(),
        };
        assert!(crate::workflow::stuck_signs::record(&f.conn, &seen).unwrap());
        seen
    }

    #[test]
    fn a_stuck_sign_ends_the_wait_once() {
        let f = Fixture::new();
        working(&f, "alpha#2", "run2", "script", 5);
        assert_eq!(f.wait(&[]).outcome, QueueWaitOutcome::Timeout);
        stuck_sign_on(&f, "run2");
        // A wait that leaves it out neither returns it nor uses it up.
        let s = wait_for(&f, &[QueueWaitEvent::Gate, QueueWaitEvent::Parked]);
        assert_eq!(s.outcome, QueueWaitOutcome::Timeout);

        let s = f.wait(&[]);
        assert_eq!(s.outcome, QueueWaitOutcome::Stuck);
        assert_eq!(s.outcome.exit_code(), 12);
        assert_eq!(causes(&s), [("alpha#2".to_string(), QueueWaitCause::Stuck)]);
        assert_eq!(s.items[0].run_id(), Some("run2-child"));
        let json = wait_json(&s);
        assert_eq!(json["outcome"], "stuck");
        assert_eq!(json["items"][0]["cause"], "stuck");
        assert_eq!(json["items"][0]["state"], "running", "it only warns");
        let sign = &json["items"][0]["stuck_sign"];
        assert_eq!(sign["sign"], "no_change");
        assert_eq!(sign["step_name"], "implement");
        assert_eq!(sign["run_id"], "run2-child");
        let text = format_queue_wait(&s);
        assert!(text.starts_with("outcome: stuck\n"), "{text}");
        assert!(
            text.contains(
                "stuck: alpha#2 (running): implement: no change to the worktree in 20 turns"
            ),
            "{text}"
        );

        // Returned once, whoever waits; `queue status` still shows it.
        assert_eq!(f.wait(&[]).outcome, QueueWaitOutcome::Timeout);
        let entries = crate::queue::snapshot_at(&f.conn, &f.config, t0()).unwrap();
        let json = crate::queue::status_json(&entries, &RunnerStatus::default());
        let shown = json["items"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|i| i.get("stuck_signs").is_some())
            .count();
        assert_eq!(shown, 1, "{json}");
    }

    #[test]
    fn a_slow_step_goes_before_a_stuck_sign_and_leaves_it_for_the_next_wait() {
        let f = Fixture::new();
        working(&f, "alpha#1", "run1", "script", 600);
        working(&f, "alpha#2", "run2", "script", 5);
        stuck_sign_on(&f, "run2");
        let s = f.wait(&[]);
        assert_eq!(s.outcome, QueueWaitOutcome::Delayed(DelayLevel::Slow));
        assert!(wait_json(&s)["items"][0].get("stuck_sign").is_none());
        assert_eq!(f.wait(&[]).outcome, QueueWaitOutcome::Stuck);
    }

    #[test]
    fn a_stalled_step_goes_before_a_slow_one() {
        let f = Fixture::new();
        working(&f, "alpha#1", "run1", "script", 600);
        working(&f, "alpha#2", "run2", "actor", 60);
        let s = f.wait(&[]);
        assert_eq!(s.outcome, QueueWaitOutcome::Delayed(DelayLevel::Stalled));
        assert_eq!(
            causes(&s),
            [
                (
                    "alpha#2".to_string(),
                    QueueWaitCause::Delayed(DelayLevel::Stalled)
                ),
                (
                    "alpha#1".to_string(),
                    QueueWaitCause::Delayed(DelayLevel::Slow)
                ),
            ]
        );
        let json = wait_json(&s);
        assert_eq!(json["items"][0]["delayed_step"]["level"], "stalled");
        let idle = json["items"][0]["delayed_step"]["last_change_secs"].as_i64();
        assert!(idle.unwrap() >= 60 * 60, "{json}");
        let text = format_queue_wait(&s);
        assert!(
            text.contains("stalled: alpha#2 (running): implement 60 min"),
            "{text}"
        );
        assert!(text.contains("no change for 60 min\n"), "{text}");
        assert_eq!(f.wait(&[]).outcome, QueueWaitOutcome::Timeout);

        // Half an hour later it is still stalled, which is news again.
        f.conn
            .execute(
                "UPDATE step_delay_reports SET stalled_reported_at = ?1",
                [(t0() - chrono::Duration::minutes(31)).to_rfc3339()],
            )
            .unwrap();
        let s = f.wait(&[]);
        assert_eq!(
            causes(&s),
            [(
                "alpha#2".to_string(),
                QueueWaitCause::Delayed(DelayLevel::Stalled)
            )]
        );
    }

    #[test]
    fn an_item_with_two_delayed_steps_is_listed_once_per_wait() {
        let f = Fixture::new();
        working(&f, "alpha#1", "run1", "script", 60);
        insert_test_wf_step(
            &f.conn,
            "run1-other",
            "run1",
            "build",
            "script",
            "running",
            0,
            &(t0() - chrono::Duration::minutes(600)).to_rfc3339(),
            None,
            None,
        );
        for step in ["build", "verify"] {
            let s = f.wait(&[]);
            assert_eq!(s.outcome, QueueWaitOutcome::Delayed(DelayLevel::Slow));
            assert_eq!(s.items.len(), 1);
            assert_eq!(s.items[0].delayed_step.as_ref().unwrap().step_name, step);
        }
        assert_eq!(f.wait(&[]).outcome, QueueWaitOutcome::Timeout);
    }

    #[test]
    fn a_gate_and_a_failure_go_before_a_delay_and_use_up_no_report() {
        let f = Fixture::new();
        working(&f, "alpha#1", "run1", "actor", 600);
        f.park("alpha#2", ParkedFrom::Run, None);
        let s = f.wait(&[]);
        assert_eq!(s.outcome, QueueWaitOutcome::Parked);
        assert_eq!(s.items.len(), 1);
        f.gate("alpha#3", "run3", "human_approval", false);
        assert_eq!(f.wait(&[]).outcome, QueueWaitOutcome::GateWaiting);

        f.set(QueueState::Merged, &["alpha#2", "alpha#3"]);
        assert_eq!(
            f.wait(&[]).outcome,
            QueueWaitOutcome::Delayed(DelayLevel::Stalled)
        );
    }

    #[test]
    fn a_delay_goes_before_a_gone_runner_once() {
        let f = Fixture::new();
        working(&f, "alpha#1", "run1", "actor", 600);
        f.no_runner();
        assert_eq!(
            f.wait(&[]).outcome,
            QueueWaitOutcome::Delayed(DelayLevel::Stalled)
        );
        let s = f.wait(&[]);
        assert_eq!(s.outcome, QueueWaitOutcome::RunnerGone);
        assert!(wait_json(&s)["items"][0]["delayed_step"].is_null());
    }

    #[test]
    fn a_merge_run_is_checked_too_and_a_failed_lookup_is_not_an_error() {
        let f = Fixture::new();
        working(&f, "alpha#1", "merge1", "script", 600);
        set_merge_run(&f.conn, &f.id("alpha#1"), Some("merge1")).unwrap();
        f.set(QueueState::Merging, &["alpha#1"]);
        f.conn
            .execute_batch("ALTER TABLE step_delay_reports RENAME TO hidden")
            .unwrap();
        assert_eq!(f.wait(&[]).outcome, QueueWaitOutcome::Timeout);
        f.conn
            .execute_batch("ALTER TABLE hidden RENAME TO step_delay_reports")
            .unwrap();
        let s = f.wait(&[]);
        assert_eq!(s.outcome, QueueWaitOutcome::Delayed(DelayLevel::Slow));
        assert_eq!(wait_json(&s)["items"][0]["state"], "merging");
    }

    #[test]
    fn a_gone_runner_lists_the_items_whose_runs_ended() {
        let f = Fixture::new();
        f.set(QueueState::Merged, &["alpha#2", "alpha#3", "beta#9"]);
        run_item(&f, "alpha#1", "run1", "completed");
        f.no_runner();

        let s = f.wait(&[]);
        // The outcome and exit code don't change: only the runner moves the item (#3951).
        assert_eq!(s.outcome, QueueWaitOutcome::RunnerGone);
        assert_eq!(s.outcome.exit_code(), 6);
        assert_eq!(s.remaining, 1);
        assert_eq!(
            causes(&s),
            [("alpha#1".to_string(), QueueWaitCause::LeftToRun)]
        );
        assert_eq!(s.items[0].run_status, Some(WorkflowRunStatus::Completed));
        assert_eq!(wait_json(&s)["items"][0]["run_status"], "completed");

        let text = format_queue_wait(&s);
        assert!(
            text.contains(
                "left to run: alpha#1 (running; run completed; the runner will update it)\n"
            ),
            "{text}"
        );
        assert!(
            text.contains(
                "runs ended, waiting for the runner to record them:\n  alpha#1 (running): run \
                 completed; the runner will update it\nnext: conductor queue run\n"
            ),
            "{text}"
        );
        let stored = resolve_item(&f.conn, "alpha#1").unwrap();
        assert_eq!(stored.state, QueueState::Running);
    }

    #[test]
    fn a_gone_runner_with_a_live_run_lists_no_ended_run() {
        let f = Fixture::new();
        f.set(QueueState::Merged, &["alpha#2", "alpha#3", "beta#9"]);
        run_item(&f, "alpha#1", "run1", "running");
        f.no_runner();

        let s = f.wait(&[]);
        assert_eq!(s.outcome, QueueWaitOutcome::RunnerGone);
        assert_eq!(s.items[0].run_status, Some(WorkflowRunStatus::Running));
        assert_eq!(s.items[0].run_lag(), None);
        let text = format_queue_wait(&s);
        assert!(text.contains("left to run: alpha#1 (running)\n"), "{text}");
        assert!(!text.contains("runs ended"), "{text}");
    }

    /// The `run_lag` of `spec` as `queue status` works it out.
    fn status_lag(f: &Fixture, spec: &str) -> Option<String> {
        crate::queue::snapshot_at(&f.conn, &f.config, t0())
            .unwrap()
            .into_iter()
            .find(|e| e.item.label() == spec)
            .unwrap()
            .run_lag()
    }

    #[test]
    fn a_gone_runner_lists_a_gated_item_whose_run_went_on() {
        let f = Fixture::new();
        f.set(QueueState::Merged, &["alpha#2", "alpha#3", "beta#9"]);
        f.gate("alpha#1", "run1", "human_approval", false);
        answer(&f, "run1");
        f.conn
            .execute(
                "UPDATE workflow_runs SET status = 'running' WHERE id = 'run1'",
                [],
            )
            .unwrap();
        f.no_runner();

        let s = f.wait(&[]);
        assert_eq!(s.outcome, QueueWaitOutcome::RunnerGone);
        assert!(s.items[0].waiting_for_slot.is_none());
        assert_eq!(s.items[0].run_lag(), status_lag(&f, "alpha#1"));
        let text = format_queue_wait(&s);
        assert!(
            text.contains(
                "left to run: alpha#1 (gated; gate answered and the run went on; the runner \
                 will update it)\n"
            ),
            "{text}"
        );
    }

    #[test]
    fn a_gone_runner_reports_no_lag_for_an_answer_held_for_a_slot() {
        let f = Fixture::new();
        f.set(QueueState::Merged, &["alpha#2", "alpha#3", "beta#9"]);
        // A child run that waits for a place after an answer, which the item's own run shows.
        f.gate("alpha#1", "child1", "human_approval", false);
        answer(&f, "child1");
        suspend_for_place(&f.conn, "child1", &PoolKey::new(AGENT_POOL), "implement");
        insert_test_wf_run(&f.conn, "run1", "ticket-to-pr", "running", None);
        f.conn
            .execute(
                "UPDATE workflow_runs SET parent_workflow_run_id = 'run1' WHERE id = 'child1'",
                [],
            )
            .unwrap();
        inherit_wait(&f.conn, "run1", "child1");
        set_run(&f.conn, &f.id("alpha#1"), "run1").unwrap();
        f.no_runner();

        let s = f.wait(&[]);
        assert_eq!(s.outcome, QueueWaitOutcome::RunnerGone);
        assert_eq!(s.items[0].run_status, Some(WorkflowRunStatus::Waiting));
        assert!(s.items[0].waiting_for_slot.is_some());
        assert_eq!(s.items[0].run_lag(), None);
        assert_eq!(status_lag(&f, "alpha#1"), None);
        let text = format_queue_wait(&s);
        assert!(text.contains("left to run: alpha#1 (running)\n"), "{text}");
        assert!(!text.contains("runs ended"), "{text}");
    }

    #[test]
    fn a_pending_item_has_no_run_status() {
        let f = Fixture::new();
        f.no_runner();
        let s = f.wait(&["beta"]);
        assert_eq!(s.outcome, QueueWaitOutcome::RunnerGone);
        assert_eq!(s.items[0].run_status, None);
        assert!(wait_json(&s)["items"][0]["run_status"].is_null());
    }

    /// [`options`] that end the wait only on `events` (#4174).
    fn exit_on(events: &[QueueWaitEvent]) -> QueueWaitOptions {
        QueueWaitOptions {
            exit_on: events.to_vec(),
            ..options(&[])
        }
    }

    fn wait_for(f: &Fixture, events: &[QueueWaitEvent]) -> QueueWaitSummary {
        f.try_wait(&exit_on(events), &mut |_| {}).unwrap()
    }

    /// `gate,parked,stalled,done`: what a person must act on, and the end.
    const NOT_SLOW: [QueueWaitEvent; 4] = [
        QueueWaitEvent::Gate,
        QueueWaitEvent::Parked,
        QueueWaitEvent::Stalled,
        QueueWaitEvent::Done,
    ];

    #[test]
    fn exit_on_without_slow_keeps_waiting_through_a_slow_step_and_leaves_it_unclaimed() {
        let f = Fixture::new();
        working(&f, "alpha#2", "run2", "script", 600);
        let s = wait_for(&f, &NOT_SLOW);
        assert_eq!(s.outcome, QueueWaitOutcome::Timeout);
        assert!(s.items.is_empty());

        // Its report is still there for a wait that asks for it.
        let s = f.wait(&[]);
        assert_eq!(s.outcome, QueueWaitOutcome::Delayed(DelayLevel::Slow));
        assert_eq!(s.items[0].item.label(), "alpha#2");

        // A stalled step still ends a wait that asks for it, without the slow one.
        working(&f, "alpha#1", "run1", "actor", 600);
        f.conn
            .execute("DELETE FROM step_delay_reports", [])
            .unwrap();
        let s = wait_for(&f, &NOT_SLOW);
        assert_eq!(s.outcome, QueueWaitOutcome::Delayed(DelayLevel::Stalled));
        assert_eq!(
            causes(&s),
            [(
                "alpha#1".to_string(),
                QueueWaitCause::Delayed(DelayLevel::Stalled)
            )]
        );
        // Without `stalled` either, the wait goes on, and the slow report is left too.
        f.conn
            .execute("DELETE FROM step_delay_reports", [])
            .unwrap();
        let s = wait_for(&f, &[QueueWaitEvent::Gate, QueueWaitEvent::Parked]);
        assert_eq!(s.outcome, QueueWaitOutcome::Timeout);
        assert_eq!(
            f.wait(&[]).outcome,
            QueueWaitOutcome::Delayed(DelayLevel::Stalled)
        );
    }

    #[test]
    fn exit_on_keeps_4_and_5() {
        let f = Fixture::new();
        working(&f, "alpha#3", "run3", "script", 600);
        f.park("alpha#1", ParkedFrom::Run, None);
        let s = wait_for(&f, &NOT_SLOW);
        assert_eq!(s.outcome, QueueWaitOutcome::Parked);
        assert_eq!(s.outcome.exit_code(), 5);
        assert_eq!(
            causes(&s),
            [("alpha#1".to_string(), QueueWaitCause::Parked)]
        );

        f.gate("alpha#2", "run2", "human_approval", false);
        let s = wait_for(&f, &NOT_SLOW);
        assert_eq!(s.outcome, QueueWaitOutcome::GateWaiting);
        assert_eq!(s.outcome.exit_code(), 4);
        assert_eq!(
            causes(&s),
            [
                ("alpha#1".to_string(), QueueWaitCause::Parked),
                ("alpha#2".to_string(), QueueWaitCause::Gate),
            ]
        );
    }

    #[test]
    fn exit_on_parked_only_skips_a_gate_and_returns_the_failure() {
        let f = Fixture::new();
        f.gate("alpha#2", "run2", "human_approval", false);
        assert_eq!(
            wait_for(&f, &[QueueWaitEvent::Parked]).outcome,
            QueueWaitOutcome::Timeout
        );

        f.park("alpha#1", ParkedFrom::Run, None);
        let s = wait_for(&f, &[QueueWaitEvent::Parked]);
        assert_eq!(s.outcome, QueueWaitOutcome::Parked);
        assert_eq!(
            causes(&s),
            [("alpha#1".to_string(), QueueWaitCause::Parked)]
        );

        // And the other way round: a gate-only wait passes over the failure.
        f.set(QueueState::Merged, &["alpha#2"]);
        assert_eq!(
            wait_for(&f, &[QueueWaitEvent::Gate]).outcome,
            QueueWaitOutcome::Timeout
        );
    }

    #[test]
    fn exit_on_without_done_times_out_on_an_empty_queue() {
        let f = Fixture::new();
        f.set(
            QueueState::Merged,
            &["alpha#1", "alpha#2", "alpha#3", "beta#9"],
        );
        assert_eq!(
            wait_for(&f, &[QueueWaitEvent::Gate, QueueWaitEvent::Parked]).outcome,
            QueueWaitOutcome::Timeout
        );
        assert_eq!(
            wait_for(&f, &[QueueWaitEvent::Done]).outcome,
            QueueWaitOutcome::NothingToRun
        );
    }

    #[test]
    fn exit_on_without_runner_gone_waits_for_the_runner() {
        let f = Fixture::new();
        f.no_runner();
        assert_eq!(wait_for(&f, &NOT_SLOW).outcome, QueueWaitOutcome::Timeout);
        assert_eq!(
            wait_for(&f, &[QueueWaitEvent::RunnerGone]).outcome,
            QueueWaitOutcome::RunnerGone
        );
    }

    #[test]
    fn a_being_fixed_item_does_not_end_the_wait_until_its_mark_runs_out() {
        let f = Fixture::new();
        f.set(QueueState::Merged, &["alpha#2", "alpha#3", "beta#9"]);
        f.park("alpha#1", ParkedFrom::Run, None);
        assert_eq!(f.wait(&[]).outcome, QueueWaitOutcome::Parked);

        crate::queue::mark_fixing(
            &f.conn,
            "alpha#1",
            "fixing it",
            None,
            t0(),
            crate::queue::Actor::Person,
        )
        .unwrap();
        // Neither parked nor nothing to run: the item is left to run while it is fixed.
        let s = f.wait(&[]);
        assert_eq!(s.outcome, QueueWaitOutcome::Timeout);
        assert_eq!(s.remaining, 1);

        edit_item(&f.conn, &f.id("alpha#1"), |item| {
            let mark = item.being_fixed.as_mut().unwrap();
            mark.until = "2000-01-01T00:00:00Z".into();
        })
        .unwrap();
        let s = f.wait(&[]);
        assert_eq!(s.outcome, QueueWaitOutcome::Parked);
        assert_eq!(
            causes(&s),
            [("alpha#1".to_string(), QueueWaitCause::Parked)]
        );
        assert!(wait_json(&s)["items"][0]["being_fixed"].is_null());
    }

    #[test]
    fn json_has_a_held_tickets_questions_and_a_gates_run_and_step() {
        let f = Fixture::new();
        f.park("alpha#1", ParkedFrom::Run, None);
        edit_item(&f.conn, &f.id("alpha#1"), |item| {
            item.check = Some(check(CheckState::Held));
        })
        .unwrap();
        // The questions are those of the ticket's remembered verdict, as the check stores it.
        let ticket_id = crate::queue::get_item(&f.conn, &f.id("alpha#1"))
            .unwrap()
            .ticket_id;
        let verdict = StoredVerdict {
            fingerprint: "fp".into(),
            verdict: Verdict::NotReady,
            questions: Some("1. Which API?\n2. Which version?".into()),
            run_id: None,
            checked_at: t0().to_rfc3339(),
        };
        upsert_verdict(&f.conn, &ticket_id, &verdict).unwrap();
        f.gate("alpha#2", "run2", "human_approval", false);
        f.conn
            .execute(
                "UPDATE workflow_run_steps SET gate_prompt = 'Check it, then approve.' \
                 WHERE workflow_run_id = 'run2'",
                [],
            )
            .unwrap();

        let s = f.wait(&[]);
        assert_eq!(s.outcome, QueueWaitOutcome::GateWaiting);
        assert_eq!(
            causes(&s),
            [
                ("alpha#1".to_string(), QueueWaitCause::NotReady),
                ("alpha#2".to_string(), QueueWaitCause::Gate),
            ]
        );
        let json = wait_json(&s);
        let held = &json["items"][0];
        assert_eq!(held["cause"], "not_ready");
        assert_eq!(held["parked_reason"], "not ready: the reason");
        assert_eq!(
            held["check"]["questions"],
            "1. Which API?\n2. Which version?"
        );
        let gate = &json["items"][1]["waiting_gate"];
        assert_eq!(gate["run_id"], "run2");
        assert_eq!(gate["step_id"], "run2-gate");
        assert_eq!(gate["step_name"], "the-gate");
        assert_eq!(gate["prompt"], "Check it, then approve.");

        // A wait for parked items only returns the held ticket alone, questions and all.
        let s = wait_for(&f, &[QueueWaitEvent::Parked]);
        assert_eq!(s.outcome, QueueWaitOutcome::Parked);
        let json = wait_json(&s);
        assert_eq!(json["items"].as_array().unwrap().len(), 1);
        assert_eq!(
            json["items"][0]["check"]["questions"],
            "1. Which API?\n2. Which version?"
        );
    }

    /// [`options`] that ignore `specs` (#4302).
    fn ignoring(specs: &[&str]) -> QueueWaitOptions {
        QueueWaitOptions {
            ignore: specs.iter().map(|s| s.to_string()).collect(),
            ..options(&[])
        }
    }

    fn wait_ignoring(f: &Fixture, specs: &[&str]) -> QueueWaitSummary {
        f.try_wait(&ignoring(specs), &mut |_| {}).unwrap()
    }

    /// [`wait_ignoring`], where `change` happens after the first poll. The wait must return for
    /// it: its timeout is long.
    fn wait_ignoring_through(f: &Fixture, specs: &[&str], change: impl Fn()) -> QueueWaitSummary {
        let opts = QueueWaitOptions {
            timeout: Some(Duration::from_secs(30)),
            progress_interval: Duration::ZERO,
            ..ignoring(specs)
        };
        let mut polls = 0;
        let s = f
            .try_wait(&opts, &mut |_| {
                polls += 1;
                if polls == 1 {
                    change();
                }
            })
            .unwrap();
        assert!(polls > 0, "the ignored item ended the wait: {:?}", s.items);
        s
    }

    /// `(label, cause, ignored)` of every item in the summary.
    fn listed(s: &QueueWaitSummary) -> Vec<(String, QueueWaitCause, bool)> {
        s.items
            .iter()
            .map(|i| (i.item.label(), i.cause, i.ignored))
            .collect()
    }

    /// Open another person gate, the step `step`, in `run`.
    fn open_gate(f: &Fixture, run: &str, step: &str) {
        insert_test_wf_step(
            &f.conn,
            step,
            run,
            "another-gate",
            "gate",
            "waiting",
            1,
            "2026-01-01T00:02:00Z",
            None,
            None,
        );
        f.conn
            .execute(
                "UPDATE workflow_run_steps SET gate_type = 'human_approval' WHERE id = ?1",
                [step],
            )
            .unwrap();
    }

    fn run_ended_at(f: &Fixture, run: &str, at: &str) {
        f.conn
            .execute(
                "UPDATE workflow_runs SET ended_at = ?1 WHERE id = ?2",
                [at, run],
            )
            .unwrap();
    }

    /// Park `spec` as failed by its ticket run `run`, which ended at `at`.
    fn fail_run(f: &Fixture, spec: &str, run: &str, at: &str) {
        run_item(f, spec, run, "failed");
        run_ended_at(f, run, at);
        f.park(spec, ParkedFrom::Run, None);
    }

    /// Hold `spec` as not ready.
    fn hold_not_ready(f: &Fixture, spec: &str) {
        f.park(spec, ParkedFrom::Run, None);
        edit_item(&f.conn, &f.id(spec), |item| {
            item.check = Some(check(CheckState::Held));
        })
        .unwrap();
    }

    /// The wait goes on past the ignored alpha#1, which waits with `cause`, and returns for
    /// another item's gate.
    fn goes_on_past_the_ignored_item(f: &Fixture, cause: QueueWaitCause) {
        let ignored = ("alpha#1".to_string(), cause, true);
        let s = wait_ignoring(f, &["alpha#1"]);
        assert_eq!(s.outcome, QueueWaitOutcome::Timeout);
        assert_eq!(listed(&s), vec![ignored.clone()]);
        assert_eq!(s.remaining, 3, "the ignored item isn't left to run");
        assert!(s.nothing_to_ignore.is_empty());

        f.gate("alpha#2", "run2", "human_approval", false);
        let s = wait_ignoring(f, &["alpha#1"]);
        assert_eq!(s.outcome, QueueWaitOutcome::GateWaiting);
        assert_eq!(
            listed(&s),
            [
                ("alpha#2".to_string(), QueueWaitCause::Gate, false),
                ignored
            ]
        );
    }

    #[test]
    fn an_ignored_gate_doesnt_end_the_wait_but_another_items_gate_does() {
        let f = Fixture::new();
        f.gate("alpha#1", "run1", "human_approval", false);
        goes_on_past_the_ignored_item(&f, QueueWaitCause::Gate);
    }

    #[test]
    fn an_ignored_failure_doesnt_end_the_wait_but_another_items_gate_does() {
        let f = Fixture::new();
        f.park("alpha#1", ParkedFrom::Run, None);
        goes_on_past_the_ignored_item(&f, QueueWaitCause::Parked);
    }

    #[test]
    fn an_ignored_not_ready_ticket_doesnt_end_the_wait_but_another_items_gate_does() {
        let f = Fixture::new();
        hold_not_ready(&f, "alpha#1");
        goes_on_past_the_ignored_item(&f, QueueWaitCause::NotReady);
    }

    #[test]
    fn an_ignored_sign_off_doesnt_end_the_wait_but_another_items_failure_does() {
        let f = Fixture::new();
        f.park("alpha#1", ParkedFrom::Merge, Some(SignOff::Needed));
        let ignored = ("alpha#1".to_string(), QueueWaitCause::Parked, true);
        let s = wait_ignoring(&f, &["alpha#1"]);
        assert_eq!(s.outcome, QueueWaitOutcome::Timeout);
        assert_eq!(listed(&s), vec![ignored.clone()]);

        f.park("alpha#2", ParkedFrom::Run, None);
        let s = wait_ignoring(&f, &["alpha#1"]);
        assert_eq!(s.outcome, QueueWaitOutcome::Parked);
        assert_eq!(
            listed(&s),
            [
                ("alpha#2".to_string(), QueueWaitCause::Parked, false),
                ignored
            ]
        );
    }

    #[test]
    fn an_ignored_item_that_opens_another_gate_ends_the_wait() {
        let f = Fixture::new();
        f.gate("alpha#1", "run1", "human_approval", false);
        let s = wait_ignoring_through(&f, &["alpha#1"], || {
            answer(&f, "run1");
            open_gate(&f, "run1", "run1-gate2");
        });
        assert_eq!(s.outcome, QueueWaitOutcome::GateWaiting);
        assert_eq!(
            listed(&s),
            [("alpha#1".to_string(), QueueWaitCause::Gate, false)]
        );
        assert_eq!(
            s.items[0].waiting_gate.as_ref().unwrap().step_id,
            "run1-gate2"
        );
    }

    #[test]
    fn an_ignored_gated_item_that_then_fails_ends_the_wait() {
        let f = Fixture::new();
        f.gate("alpha#1", "run1", "human_approval", false);
        let s = wait_ignoring_through(&f, &["alpha#1"], || {
            answer(&f, "run1");
            f.park("alpha#1", ParkedFrom::Run, None);
        });
        assert_eq!(s.outcome, QueueWaitOutcome::Parked);
        assert_eq!(
            listed(&s),
            [("alpha#1".to_string(), QueueWaitCause::Parked, false)]
        );
    }

    /// The ignored gate is the older one, which `queue status` shows, and must not hide the other.
    #[test]
    fn a_second_gate_beside_the_ignored_one_ends_the_wait() {
        let f = Fixture::new();
        f.gate("alpha#1", "run1", "human_approval", false);
        let s = wait_ignoring_through(&f, &["alpha#1"], || open_gate(&f, "run1", "run1-gate2"));
        assert_eq!(s.outcome, QueueWaitOutcome::GateWaiting);
        assert_eq!(
            listed(&s),
            [("alpha#1".to_string(), QueueWaitCause::Gate, false)]
        );
        assert_eq!(
            s.items[0].waiting_gate.as_ref().unwrap().step_id,
            "run1-gate2"
        );

        // A wait without gates goes on, and lists the item for the gate it ignores.
        let opts = QueueWaitOptions {
            exit_on: vec![QueueWaitEvent::Parked],
            ..ignoring(&["alpha#1"])
        };
        let s = f.try_wait(&opts, &mut |_| {}).unwrap();
        assert_eq!(s.outcome, QueueWaitOutcome::Timeout);
        assert_eq!(
            listed(&s),
            [("alpha#1".to_string(), QueueWaitCause::Gate, true)]
        );
        assert_eq!(
            s.items[0].waiting_gate.as_ref().unwrap().step_id,
            "run1-gate"
        );
    }

    #[test]
    fn an_ignored_failure_that_runs_again_and_fails_the_same_way_ends_the_wait() {
        let parked = [("alpha#1".to_string(), QueueWaitCause::Parked, false)];

        // Started over, in a new run.
        let f = Fixture::new();
        fail_run(&f, "alpha#1", "run1", "2026-01-01T01:00:00Z");
        let s = wait_ignoring_through(&f, &["alpha#1"], || {
            fail_run(&f, "alpha#1", "run2", "2026-01-01T02:00:00Z");
        });
        assert_eq!(s.outcome, QueueWaitOutcome::Parked);
        assert_eq!(listed(&s), parked);

        // Resumed, in the same run.
        let f = Fixture::new();
        fail_run(&f, "alpha#1", "run1", "2026-01-01T01:00:00Z");
        let s = wait_ignoring_through(&f, &["alpha#1"], || {
            run_ended_at(&f, "run1", "2026-01-01T02:00:00Z");
        });
        assert_eq!(s.outcome, QueueWaitOutcome::Parked);
        assert_eq!(listed(&s), parked);
    }

    #[test]
    fn an_ignored_failure_stays_ignored_through_a_move_and_a_being_fixed_mark() {
        let f = Fixture::new();
        f.set(QueueState::Merged, &["alpha#3", "beta#9"]);
        f.park("alpha#1", ParkedFrom::Run, None);
        let id = f.id("alpha#1");
        // The gate opens last, and ends the wait.
        let opts = QueueWaitOptions {
            timeout: Some(Duration::from_secs(30)),
            progress_interval: Duration::ZERO,
            ..ignoring(&["alpha#1"])
        };
        let mut remaining = Vec::new();
        let s = f
            .try_wait(&opts, &mut |p| {
                remaining.push(p.remaining);
                match remaining.len() {
                    1 => {
                        let last = crate::queue::QueuePlace::Last;
                        let ids = std::slice::from_ref(&id);
                        crate::queue::change::move_items_to_at(&f.conn, ids, &last, t0()).unwrap();
                    }
                    2 => {
                        crate::queue::mark_fixing(
                            &f.conn,
                            "alpha#1",
                            "on it",
                            None,
                            t0(),
                            crate::queue::Actor::Person,
                        )
                        .unwrap();
                    }
                    3 => edit_item(&f.conn, &id, |item| {
                        let mark = item.being_fixed.as_mut().unwrap();
                        mark.until = "2000-01-01T00:00:00Z".into();
                    })
                    .unwrap(),
                    4 => f.gate("alpha#2", "run2", "human_approval", false),
                    _ => {}
                }
            })
            .unwrap();
        // While the mark lasts the item is left to run, as any item being fixed.
        assert_eq!(remaining, [1, 1, 2, 1]);
        assert_eq!(s.outcome, QueueWaitOutcome::GateWaiting);
        assert_eq!(
            listed(&s),
            [
                ("alpha#2".to_string(), QueueWaitCause::Gate, false),
                ("alpha#1".to_string(), QueueWaitCause::Parked, true),
            ]
        );
    }

    #[test]
    fn with_only_ignored_items_left_there_is_nothing_to_run() {
        let f = Fixture::new();
        f.set(QueueState::Merged, &["alpha#3", "beta#9"]);
        f.gate("alpha#1", "run1", "human_approval", false);
        f.park("alpha#2", ParkedFrom::Run, None);

        let s = wait_ignoring(&f, &["alpha#1", "alpha#2"]);
        assert_eq!(s.outcome, QueueWaitOutcome::NothingToRun);
        assert_eq!(s.outcome.exit_code(), 0);
        assert_eq!(s.remaining, 0);
        let ignored = [
            ("alpha#1".to_string(), QueueWaitCause::Gate, true),
            ("alpha#2".to_string(), QueueWaitCause::Parked, true),
        ];
        assert_eq!(listed(&s), ignored);
        let json = wait_json(&s);
        assert_eq!(json["outcome"], "nothing_to_run");
        for (i, cause) in ["gate", "parked"].iter().enumerate() {
            assert_eq!(json["items"][i]["cause"], *cause);
            assert_eq!(json["items"][i]["ignored"], true);
        }
        assert_eq!(json["nothing_to_ignore"], json!([]));
        let text = format_queue_wait(&s);
        assert!(
            text.contains(
                "ignored, still waiting for a person:\ngate: alpha#1 (gated) waits at the-gate"
            ),
            "{text}"
        );
        assert!(
            text.contains("failed: alpha#2: the reason (a person's)\n"),
            "{text}"
        );

        // Neither is stranded without a runner.
        f.no_runner();
        let s = wait_ignoring(&f, &["alpha#1", "alpha#2"]);
        assert_eq!(s.outcome, QueueWaitOutcome::NothingToRun);
        assert_eq!(listed(&s), ignored);
    }

    #[test]
    fn an_ignored_item_that_needs_nobody_is_accepted_and_named() {
        let f = Fixture::new();
        f.set(QueueState::Running, &["alpha#1"]);
        f.set(QueueState::Merged, &["beta#9"]);
        f.park("alpha#2", ParkedFrom::Run, None);
        crate::queue::mark_fixing(
            &f.conn,
            "alpha#2",
            "on it",
            None,
            t0(),
            crate::queue::Actor::Person,
        )
        .unwrap();

        // Each form of a ticket, and one named twice.
        let s = wait_ignoring(&f, &["alpha#1", "#9", "2", "1"]);
        assert_eq!(s.outcome, QueueWaitOutcome::Timeout);
        assert!(s.items.is_empty());
        assert_eq!(s.nothing_to_ignore, ["alpha#1", "beta#9", "alpha#2"]);
        assert_eq!(
            wait_json(&s)["nothing_to_ignore"],
            json!(["alpha#1", "beta#9", "alpha#2"])
        );
        let text = format_queue_wait(&s);
        assert!(
            text.contains("nothing to ignore: alpha#1 needed nobody when the wait started\n"),
            "{text}"
        );

        // Nothing is ignored for it, so what it needs later ends the wait.
        let s = wait_ignoring_through(&f, &["alpha#1"], || {
            f.park("alpha#1", ParkedFrom::Run, None);
        });
        assert_eq!(s.outcome, QueueWaitOutcome::Parked);
        assert_eq!(
            listed(&s),
            [("alpha#1".to_string(), QueueWaitCause::Parked, false)]
        );
    }

    /// Delete the queue item of `spec`, as `queue remove` does: its ticket stays synced.
    fn remove(f: &Fixture, spec: &str) {
        crate::queue::remove_item(&f.conn, &f.id(spec)).unwrap();
    }

    #[test]
    fn an_ignored_ticket_that_left_the_queue_is_accepted_and_named() {
        let f = Fixture::new();
        let ticket_id = crate::queue::get_item(&f.conn, &f.id("alpha#1"))
            .unwrap()
            .ticket_id;
        remove(&f, "alpha#1");

        // Its label, its ticket ULID, and the same ticket named twice: named once.
        let s = wait_ignoring(&f, &["alpha#1", ticket_id.as_str(), "alpha#1"]);
        assert_eq!(s.outcome, QueueWaitOutcome::Timeout);
        assert!(s.items.is_empty());
        assert_eq!(s.nothing_to_ignore, ["alpha#1"]);
        assert_eq!(wait_json(&s)["nothing_to_ignore"], json!(["alpha#1"]));
        let text = format_queue_wait(&s);
        assert!(
            text.contains("nothing to ignore: alpha#1 needed nobody when the wait started\n"),
            "{text}"
        );
    }

    #[test]
    fn a_gate_of_another_item_ends_a_wait_that_ignores_a_ticket_that_left_the_queue() {
        let f = Fixture::new();
        remove(&f, "alpha#1");

        let s = wait_ignoring_through(&f, &["alpha#1"], || {
            f.gate("alpha#2", "run2", "human_approval", false);
        });
        assert_eq!(s.outcome, QueueWaitOutcome::GateWaiting);
        assert_eq!(
            listed(&s),
            [("alpha#2".to_string(), QueueWaitCause::Gate, false)]
        );
        assert_eq!(s.nothing_to_ignore, ["alpha#1"]);
    }

    #[test]
    fn ignoring_an_unknown_ticket_or_one_of_another_repo_is_an_error() {
        let f = Fixture::new();
        let refused = |opts: QueueWaitOptions| {
            let err = f.try_wait(&opts, &mut |_| {}).unwrap_err();
            assert!(matches!(err, ConductorError::InvalidInput(_)), "{err}");
            err.to_string()
        };
        let err = refused(ignoring(&["alpha#1", "alpha#99"]));
        assert!(err.contains("no queue item matches 'alpha#99'"), "{err}");

        for spec in ["beta#9", "9"] {
            let err = refused(QueueWaitOptions {
                repos: vec!["alpha".into()],
                ..ignoring(&[spec])
            });
            assert!(
                err.contains(&format!("can't ignore '{spec}': beta#9 isn't in a repo")),
                "{err}"
            );
        }

        // A repo conductor doesn't know.
        let err = refused(ignoring(&["gamma#1"]));
        assert!(err.contains("no queue item matches 'gamma#1'"), "{err}");

        // A bare number names no repo, so a known ticket with no queue item is still an error.
        remove(&f, "alpha#1");
        for spec in ["1", "#1"] {
            let err = refused(ignoring(&[spec]));
            assert!(
                err.contains(&format!("no queue item matches '{spec}'")),
                "{err}"
            );
        }

        // A known ticket with no queue item, outside the repos of the wait.
        remove(&f, "beta#9");
        let err = refused(QueueWaitOptions {
            repos: vec!["alpha".into()],
            ..ignoring(&["beta#9"])
        });
        assert!(
            err.contains("can't ignore 'beta#9': beta#9 isn't in a repo"),
            "{err}"
        );
    }

    #[test]
    fn a_stalled_step_of_an_ignored_item_still_ends_the_wait() {
        let f = Fixture::new();
        f.set(QueueState::Merged, &["alpha#2", "alpha#3", "beta#9"]);
        f.gate("alpha#1", "run1", "human_approval", false);
        // Another step works beside the gate.
        f.conn
            .execute(
                "UPDATE workflow_runs SET status = 'running' WHERE id = 'run1'",
                [],
            )
            .unwrap();
        insert_test_wf_step(
            &f.conn,
            "run1-step",
            "run1",
            "implement",
            "actor",
            "running",
            1,
            &(t0() - chrono::Duration::minutes(600)).to_rfc3339(),
            None,
            None,
        );
        let s = wait_ignoring(&f, &["alpha#1"]);
        assert_eq!(s.outcome, QueueWaitOutcome::Delayed(DelayLevel::Stalled));
        assert_eq!(
            listed(&s),
            [(
                "alpha#1".to_string(),
                QueueWaitCause::Delayed(DelayLevel::Stalled),
                false
            )]
        );

        // Reported once: the next wait has only the ignored gate left.
        let s = wait_ignoring(&f, &["alpha#1"]);
        assert_eq!(s.outcome, QueueWaitOutcome::NothingToRun);
        assert_eq!(
            listed(&s),
            [("alpha#1".to_string(), QueueWaitCause::Gate, true)]
        );
    }

    #[test]
    fn ignoring_an_item_changes_nothing_for_anyone_else() {
        let f = Fixture::new();
        f.gate("alpha#1", "run1", "human_approval", false);
        let before = resolve_item(&f.conn, "alpha#1").unwrap();
        assert_eq!(
            wait_ignoring(&f, &["alpha#1"]).outcome,
            QueueWaitOutcome::Timeout
        );
        assert_eq!(resolve_item(&f.conn, "alpha#1").unwrap(), before);
        assert!(needs(&f, "alpha#1"));
        let s = f.wait(&[]);
        assert_eq!(s.outcome, QueueWaitOutcome::GateWaiting);
        assert_eq!(
            listed(&s),
            [("alpha#1".to_string(), QueueWaitCause::Gate, false)]
        );
    }

    /// [`options`] with the cursor `cursor` (#4517).
    fn since(cursor: &str) -> QueueWaitOptions {
        QueueWaitOptions {
            since: Some(cursor.to_string()),
            ..options(&[])
        }
    }

    fn wait_since(f: &Fixture, cursor: &str) -> QueueWaitSummary {
        f.try_wait(&since(cursor), &mut |_| {}).unwrap()
    }

    /// A wait with `opts` and a long timeout, where `change` happens after the first poll, and how
    /// many polls went by before it returned. With none, it returned at its first.
    fn wait_through(
        f: &Fixture,
        opts: QueueWaitOptions,
        change: impl Fn(),
    ) -> (QueueWaitSummary, usize) {
        let opts = QueueWaitOptions {
            timeout: Some(Duration::from_secs(30)),
            progress_interval: Duration::ZERO,
            ..opts
        };
        let mut polls = 0;
        let s = f
            .try_wait(&opts, &mut |_| {
                polls += 1;
                if polls == 1 {
                    change();
                }
            })
            .unwrap();
        (s, polls)
    }

    /// `(label, cause, seen)` of every item in the summary.
    fn seen_listed(s: &QueueWaitSummary) -> Vec<(String, QueueWaitCause, bool)> {
        s.items
            .iter()
            .map(|i| (i.item.label(), i.cause, i.seen))
            .collect()
    }

    #[test]
    fn a_wait_with_the_cursor_doesnt_end_for_the_gate_it_reported_but_for_a_new_one() {
        let f = Fixture::new();
        f.gate("alpha#1", "run1", "human_approval", false);
        let first = f.wait(&[]);
        assert_eq!(first.outcome, QueueWaitOutcome::GateWaiting);
        let a = ("alpha#1".to_string(), QueueWaitCause::Gate, true);

        let s = wait_since(&f, &first.cursor);
        assert_eq!(s.outcome, QueueWaitOutcome::Timeout);
        assert_eq!(seen_listed(&s), std::slice::from_ref(&a));
        assert_eq!(s.remaining, 3, "the seen item isn't left to run");

        let (s, polls) = wait_through(&f, since(&first.cursor), || {
            f.gate("alpha#2", "run2", "human_approval", false);
        });
        assert!(polls > 0, "the seen gate ended the wait: {:?}", s.items);
        assert_eq!(s.outcome, QueueWaitOutcome::GateWaiting);
        assert_eq!(
            seen_listed(&s),
            [("alpha#2".to_string(), QueueWaitCause::Gate, false), a]
        );

        // The cursor of that result has seen both.
        let s = wait_since(&f, &s.cursor);
        assert_eq!(s.outcome, QueueWaitOutcome::Timeout);
        assert!(s.items.iter().all(|i| i.seen), "{:?}", seen_listed(&s));
    }

    #[test]
    fn a_gate_that_opens_between_two_waits_ends_the_second_at_once() {
        let f = Fixture::new();
        f.gate("alpha#1", "run1", "human_approval", false);
        let first = f.wait(&[]);
        assert_eq!(first.outcome, QueueWaitOutcome::GateWaiting);

        // Another item's gate.
        f.gate("alpha#2", "run2", "human_approval", false);
        let (s, polls) = wait_through(&f, since(&first.cursor), || {});
        assert_eq!(polls, 0, "the wait didn't end at once");
        assert_eq!(s.outcome, QueueWaitOutcome::GateWaiting);
        assert_eq!(
            seen_listed(&s),
            [
                ("alpha#2".to_string(), QueueWaitCause::Gate, false),
                ("alpha#1".to_string(), QueueWaitCause::Gate, true),
            ]
        );

        // The seen item's gate answered, and another one opened.
        let f = Fixture::new();
        f.gate("alpha#1", "run1", "human_approval", false);
        let first = f.wait(&[]);
        answer(&f, "run1");
        open_gate(&f, "run1", "run1-gate2");
        let (s, polls) = wait_through(&f, since(&first.cursor), || {});
        assert_eq!(polls, 0, "the wait didn't end at once");
        assert_eq!(
            seen_listed(&s),
            [("alpha#1".to_string(), QueueWaitCause::Gate, false)]
        );
        assert_eq!(
            s.items[0].waiting_gate.as_ref().unwrap().step_id,
            "run1-gate2"
        );
    }

    /// The gate seen is the older one, and must not hide the other; once both are reported,
    /// neither ends the next wait.
    #[test]
    fn a_second_gate_beside_the_seen_one_ends_the_wait_once() {
        let f = Fixture::new();
        f.gate("alpha#1", "run1", "human_approval", false);
        let first = f.wait(&[]);
        let (s, polls) = wait_through(&f, since(&first.cursor), || {
            open_gate(&f, "run1", "run1-gate2")
        });
        assert!(polls > 0);
        assert_eq!(s.outcome, QueueWaitOutcome::GateWaiting);
        assert_eq!(
            seen_listed(&s),
            [("alpha#1".to_string(), QueueWaitCause::Gate, false)]
        );
        assert_eq!(
            s.items[0].waiting_gate.as_ref().unwrap().step_id,
            "run1-gate2"
        );

        let s = wait_since(&f, &s.cursor);
        assert_eq!(s.outcome, QueueWaitOutcome::Timeout);
        assert_eq!(
            seen_listed(&s),
            [("alpha#1".to_string(), QueueWaitCause::Gate, true)]
        );
    }

    #[test]
    fn a_seen_failure_that_is_retried_and_fails_again_ends_the_wait() {
        let parked = [("alpha#1".to_string(), QueueWaitCause::Parked, false)];

        // Resumed, in the same run.
        let f = Fixture::new();
        fail_run(&f, "alpha#1", "run1", "2026-01-01T01:00:00Z");
        let first = f.wait(&[]);
        assert_eq!(first.outcome, QueueWaitOutcome::Parked);
        let s = wait_since(&f, &first.cursor);
        assert_eq!(s.outcome, QueueWaitOutcome::Timeout);
        assert_eq!(
            seen_listed(&s),
            [("alpha#1".to_string(), QueueWaitCause::Parked, true)]
        );
        let (s, polls) = wait_through(&f, since(&first.cursor), || {
            run_ended_at(&f, "run1", "2026-01-01T02:00:00Z");
        });
        assert!(polls > 0);
        assert_eq!(s.outcome, QueueWaitOutcome::Parked);
        assert_eq!(seen_listed(&s), parked);

        // Started over, in a new run.
        let f = Fixture::new();
        fail_run(&f, "alpha#1", "run1", "2026-01-01T01:00:00Z");
        let first = f.wait(&[]);
        let (s, polls) = wait_through(&f, since(&first.cursor), || {
            fail_run(&f, "alpha#1", "run2", "2026-01-01T02:00:00Z");
        });
        assert!(polls > 0);
        assert_eq!(s.outcome, QueueWaitOutcome::Parked);
        assert_eq!(seen_listed(&s), parked);
    }

    #[test]
    fn a_seen_ready_check_hold_that_a_later_check_holds_again_ends_the_wait() {
        let f = Fixture::new();
        hold_not_ready(&f, "alpha#1");
        let held_by = |run: &str| {
            edit_item(&f.conn, &f.id("alpha#1"), |item| {
                let check = item.check.as_mut().unwrap();
                check.run_id = Some(run.to_string());
                check.fingerprint = Some(format!("fp-{run}"));
            })
            .unwrap();
        };
        held_by("check1");
        let first = f.wait(&[]);
        assert_eq!(first.outcome, QueueWaitOutcome::Parked);
        let s = wait_since(&f, &first.cursor);
        assert_eq!(s.outcome, QueueWaitOutcome::Timeout);
        assert_eq!(
            seen_listed(&s),
            [("alpha#1".to_string(), QueueWaitCause::NotReady, true)]
        );

        let (s, polls) = wait_through(&f, since(&first.cursor), || held_by("check2"));
        assert!(polls > 0);
        assert_eq!(s.outcome, QueueWaitOutcome::Parked);
        assert_eq!(
            seen_listed(&s),
            [("alpha#1".to_string(), QueueWaitCause::NotReady, false)]
        );
    }

    #[test]
    fn seen_items_are_listed_as_seen_after_the_new_ones_and_before_the_ignored_ones() {
        let f = Fixture::new();
        f.gate("alpha#1", "run1", "human_approval", false);
        let first = f.wait(&[]);
        f.park("alpha#2", ParkedFrom::Run, None);
        f.gate("alpha#3", "run3", "human_approval", false);
        let opts = QueueWaitOptions {
            ignore: vec!["alpha#2".into()],
            ..since(&first.cursor)
        };
        let s = f.try_wait(&opts, &mut |_| {}).unwrap();
        assert_eq!(s.outcome, QueueWaitOutcome::GateWaiting);
        assert_eq!(
            listed(&s),
            [
                ("alpha#3".to_string(), QueueWaitCause::Gate, false),
                ("alpha#1".to_string(), QueueWaitCause::Gate, false),
                ("alpha#2".to_string(), QueueWaitCause::Parked, true),
            ]
        );
        assert_eq!(
            seen_listed(&s).iter().map(|i| i.2).collect::<Vec<_>>(),
            [false, true, false]
        );
        let json = wait_json(&s);
        for (i, seen) in [false, true, false].iter().enumerate() {
            assert_eq!(json["items"][i]["seen"], *seen);
        }
        let text = format_queue_wait(&s);
        assert!(
            text.contains(
                "seen, still waiting for a person:\ngate: alpha#1 (gated) waits at the-gate"
            ),
            "{text}"
        );
        let (seen_at, ignored_at) = (
            text.find("seen, still waiting").unwrap(),
            text.find("ignored, still waiting").unwrap(),
        );
        assert!(seen_at < ignored_at, "{text}");
    }

    #[test]
    fn with_only_seen_items_left_there_is_nothing_to_run() {
        let f = Fixture::new();
        f.set(QueueState::Merged, &["alpha#3", "beta#9"]);
        f.gate("alpha#1", "run1", "human_approval", false);
        f.park("alpha#2", ParkedFrom::Run, None);
        let first = f.wait(&[]);
        assert_eq!(first.outcome, QueueWaitOutcome::GateWaiting);

        let s = wait_since(&f, &first.cursor);
        assert_eq!(s.outcome, QueueWaitOutcome::NothingToRun);
        assert_eq!(s.outcome.exit_code(), 0);
        assert_eq!(s.remaining, 0);
        assert_eq!(
            seen_listed(&s),
            [
                ("alpha#1".to_string(), QueueWaitCause::Gate, true),
                ("alpha#2".to_string(), QueueWaitCause::Parked, true),
            ]
        );
        let json = wait_json(&s);
        assert_eq!(json["outcome"], "nothing_to_run");
        assert_eq!(json["items"][0]["seen"], true);
        assert_eq!(json["items"][0]["ignored"], false);

        // Neither is stranded without a runner.
        f.no_runner();
        let s = wait_since(&f, &first.cursor);
        assert_eq!(s.outcome, QueueWaitOutcome::NothingToRun);
    }

    #[test]
    fn an_unreadable_cursor_is_an_error_and_records_no_wait() {
        let f = Fixture::new();
        f.gate("alpha#1", "run1", "human_approval", false);
        let watches = || -> i64 {
            f.conn
                .query_row("SELECT COUNT(*) FROM queue_watches", [], |r| r.get(0))
                .unwrap()
        };
        let before = watches();
        for bad in ["junk", "c1.!!!", "c1.bm90IGpzb24", "c9.e30", ""] {
            let err = f.try_wait(&since(bad), &mut |_| {}).unwrap_err();
            assert!(
                matches!(err, ConductorError::InvalidInput(_)),
                "{bad}: {err}"
            );
            assert!(
                err.to_string().contains("start the wait without --since"),
                "{bad}: {err}"
            );
        }
        assert_eq!(watches(), before);
    }

    #[test]
    fn without_since_the_outcomes_are_the_same_and_nothing_is_written_for_the_cursor() {
        let f = Fixture::new();
        f.gate("alpha#1", "run1", "human_approval", false);
        f.park("alpha#2", ParkedFrom::Run, None);
        let read = |sql: &str| -> Vec<String> {
            let mut stmt = f.conn.prepare(sql).unwrap();
            let rows = stmt
                .query_map([], |r| r.get::<_, Option<String>>(0))
                .unwrap()
                .map(|r| r.unwrap().unwrap_or_default())
                .collect();
            rows
        };
        let meta = "SELECT key || '=' || value FROM _conductor_meta ORDER BY key";
        let schema = "SELECT sql FROM sqlite_master ORDER BY name";
        let watch_columns = "SELECT name FROM pragma_table_info('queue_watches') ORDER BY cid";
        let (meta_before, schema_before, columns_before) =
            (read(meta), read(schema), read(watch_columns));

        let s = f.wait(&[]);
        assert_eq!(s.outcome, QueueWaitOutcome::GateWaiting);
        assert_eq!(
            listed(&s),
            [
                ("alpha#1".to_string(), QueueWaitCause::Gate, false),
                ("alpha#2".to_string(), QueueWaitCause::Parked, false),
            ]
        );
        assert!(s.items.iter().all(|i| !i.seen));
        assert!(
            s.cursor.starts_with("c1.") && s.cursor.len() > 3,
            "{}",
            s.cursor
        );
        let json = wait_json(&s);
        assert_eq!(json["cursor"], s.cursor);
        assert_eq!(json["items"][0]["seen"], false);
        let text = format_queue_wait(&s);
        assert!(!text.contains("seen"), "{text}");
        assert!(!text.contains(&s.cursor), "{text}");

        assert_eq!(read(meta), meta_before);
        assert_eq!(read(schema), schema_before);
        assert_eq!(read(watch_columns), columns_before);
        // The next wait without one ends for them again.
        assert_eq!(f.wait(&[]).outcome, QueueWaitOutcome::GateWaiting);
    }

    /// Unlike an ignored item, a seen one is left in the caller's hands (#4473).
    #[test]
    fn a_seen_item_isnt_left_to_its_owner() {
        let f = Fixture::new();
        f.gate("alpha#1", "run1", "human_approval", false);
        let first = f.wait(&[]);
        let s = wait_since(&f, &first.cursor);
        assert_eq!(s.outcome, QueueWaitOutcome::Timeout);
        let ignored: String = f
            .conn
            .query_row(
                "SELECT ignored_item_ids FROM queue_watches ORDER BY started_at DESC, id DESC \
                 LIMIT 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(ignored, "[]");
    }

    #[test]
    fn a_seen_item_over_the_cap_ends_the_next_wait_only_once_retried_or_the_cap_changes() {
        let f = Fixture::new();
        running_at_cost(&f, 25.0);
        let first = wait_capped(&f, 20.0);
        assert_eq!(first.outcome, QueueWaitOutcome::OverCost);
        let opts = |cap: f64, cursor: &str| QueueWaitOptions {
            since: Some(cursor.to_string()),
            ..capped(cap)
        };
        let s = f.try_wait(&opts(20.0, &first.cursor), &mut |_| {}).unwrap();
        assert_eq!(s.outcome, QueueWaitOutcome::Timeout);
        assert_eq!(
            seen_listed(&s),
            [("alpha#1".to_string(), QueueWaitCause::OverCost, true)]
        );
        // Still seen by the cursor of that result.
        let again = f.try_wait(&opts(20.0, &s.cursor), &mut |_| {}).unwrap();
        assert_eq!(again.outcome, QueueWaitOutcome::Timeout);

        // Another cap that it is over too.
        let s = f.try_wait(&opts(10.0, &first.cursor), &mut |_| {}).unwrap();
        assert_eq!(s.outcome, QueueWaitOutcome::OverCost);

        // Retried, in a new run that is over the cap too.
        run_item(&f, "alpha#1", "run2", "running");
        spend(&f.conn, "run2", 30.0);
        let s = f.try_wait(&opts(20.0, &first.cursor), &mut |_| {}).unwrap();
        assert_eq!(s.outcome, QueueWaitOutcome::OverCost);
        assert_eq!(
            seen_listed(&s),
            [("alpha#1".to_string(), QueueWaitCause::OverCost, false)]
        );
    }

    #[test]
    fn a_stalled_step_of_a_seen_item_still_ends_the_wait() {
        let f = Fixture::new();
        f.set(QueueState::Merged, &["alpha#2", "alpha#3", "beta#9"]);
        f.gate("alpha#1", "run1", "human_approval", false);
        let first = f.wait(&[]);
        assert_eq!(first.outcome, QueueWaitOutcome::GateWaiting);
        // Another step works beside the gate.
        f.conn
            .execute(
                "UPDATE workflow_runs SET status = 'running' WHERE id = 'run1'",
                [],
            )
            .unwrap();
        insert_test_wf_step(
            &f.conn,
            "run1-step",
            "run1",
            "implement",
            "actor",
            "running",
            1,
            &(t0() - chrono::Duration::minutes(600)).to_rfc3339(),
            None,
            None,
        );
        let s = wait_since(&f, &first.cursor);
        assert_eq!(s.outcome, QueueWaitOutcome::Delayed(DelayLevel::Stalled));
        assert_eq!(
            seen_listed(&s),
            [(
                "alpha#1".to_string(),
                QueueWaitCause::Delayed(DelayLevel::Stalled),
                false
            )]
        );

        // The gate stays seen through that result's cursor.
        let s = wait_since(&f, &s.cursor);
        assert_eq!(s.outcome, QueueWaitOutcome::NothingToRun);
        assert_eq!(
            seen_listed(&s),
            [("alpha#1".to_string(), QueueWaitCause::Gate, true)]
        );
    }

    #[test]
    fn parse_cost_cap_takes_zero_or_more_finite_dollars() {
        assert_eq!(parse_cost_cap(" 20 "), Ok(20.0));
        assert_eq!(parse_cost_cap("0"), Ok(0.0));
        for bad in ["-1", "inf", "NaN", "lots", ""] {
            assert!(parse_cost_cap(bad).is_err(), "{bad} was taken");
        }
    }

    #[test]
    fn wait_events_parse_by_name() {
        for event in QueueWaitEvent::ALL {
            assert_eq!(event.as_str().parse::<QueueWaitEvent>(), Ok(event));
            assert_eq!(json!(event), event.as_str());
        }
        let err = "bogus".parse::<QueueWaitEvent>().unwrap_err();
        assert!(err.contains("bogus"), "{err}");
        assert!(err.contains("runner-gone"), "{err}");

        let list =
            QueueWaitEvent::parse_list(&["gate,parked".into(), "done".into(), "gate".into()])
                .unwrap();
        assert_eq!(
            list,
            [
                QueueWaitEvent::Gate,
                QueueWaitEvent::Parked,
                QueueWaitEvent::Done
            ]
        );
        assert!(QueueWaitEvent::parse_list(&[]).is_err());
        assert!(QueueWaitEvent::parse_list(&[" , ".into()]).is_err());
        assert!(QueueWaitEvent::parse_list(&["gate,nope".into()]).is_err());
        assert_eq!(QueueWaitOptions::default().exit_on, QueueWaitEvent::ALL);
        assert_eq!(
            QueueWaitEvent::parse_list(&["over-cost,usage-hold".into()]).unwrap(),
            [QueueWaitEvent::OverCost, QueueWaitEvent::UsageHold]
        );
        assert!(QueueWaitEvent::ALL.contains(&QueueWaitEvent::OverCost));
        assert!(QueueWaitEvent::ALL.contains(&QueueWaitEvent::UsageHold));
        assert!(QueueWaitEvent::ALL.contains(&QueueWaitEvent::DiskHold));
        assert_eq!(
            QueueWaitEvent::parse_list(&["disk-hold".into()]).unwrap(),
            [QueueWaitEvent::DiskHold]
        );
        assert_eq!(QueueWaitEvent::ALL.len(), 13);
        assert_eq!(
            QueueWaitEvent::parse_list(&["release-ready".into()]).unwrap(),
            [QueueWaitEvent::ReleaseReady]
        );
        assert_eq!(
            QueueWaitEvent::parse_list(&["script-wait".into()]).unwrap(),
            [QueueWaitEvent::ScriptWait]
        );
        assert_eq!(QueueWaitOptions::default().cost_cap, None);
    }

    /// [`options`] with a cost cap of `cap` dollars (#3998).
    fn capped(cap: f64) -> QueueWaitOptions {
        QueueWaitOptions {
            cost_cap: Some(cap),
            ..options(&[])
        }
    }

    fn wait_capped(f: &Fixture, cap: f64) -> QueueWaitSummary {
        f.try_wait(&capped(cap), &mut |_| {}).unwrap()
    }

    /// `alpha#1` running `run1`, which has cost `cost`.
    fn running_at_cost(f: &Fixture, cost: f64) {
        run_item(f, "alpha#1", "run1", "running");
        spend(&f.conn, "run1", cost);
    }

    #[test]
    fn a_child_run_that_takes_an_item_over_the_cap_ends_the_wait() {
        let f = Fixture::new();
        running_at_cost(&f, 15.0);
        insert_test_wf_run(&f.conn, "child1", "iterate-pr", "running", None);
        link_child(&f.conn, "run1", "child1");
        // Its own run is under the cap.
        assert_eq!(wait_capped(&f, 20.0).outcome, QueueWaitOutcome::Timeout);

        spend(&f.conn, "child1", 8.25);
        let s = wait_capped(&f, 20.0);
        assert_eq!(s.outcome, QueueWaitOutcome::OverCost);
        assert_eq!(s.outcome.exit_code(), 8);
        assert_eq!(
            causes(&s),
            [("alpha#1".to_string(), QueueWaitCause::OverCost)]
        );
        let json = wait_json(&s);
        assert_eq!(json["outcome"], "over_cost");
        assert_eq!(json["cost_cap"], 20.0);
        assert!(json["usage_hold"].is_null());
        let item = &json["items"][0];
        assert_eq!(item["cause"], "over_cost");
        assert_eq!(item["repo"], "alpha");
        assert_eq!(item["ticket"], "1");
        assert_eq!(item["state"], "running");
        assert_eq!(item["run_id"], "run1");
        assert_eq!(item["cost_usd"], 23.25);
        let text = format_queue_wait(&s);
        assert!(text.starts_with("outcome: over_cost\n"), "{text}");
        assert!(
            text.contains("over cost: alpha#1 (running): $23.25 is over the cap of $20.00\n"),
            "{text}"
        );
        assert!(
            text.contains("next: conductor workflow run-stats run1; stop it, or raise --cost-cap"),
            "{text}"
        );
        // The wait only reports: the item and its run are as they were.
        assert_eq!(
            resolve_item(&f.conn, "alpha#1").unwrap().state,
            QueueState::Running
        );
    }

    #[test]
    fn a_gate_and_a_failure_go_before_over_cost() {
        let f = Fixture::new();
        running_at_cost(&f, 30.0);
        f.park("alpha#2", ParkedFrom::Run, None);
        let s = wait_capped(&f, 20.0);
        assert_eq!(s.outcome, QueueWaitOutcome::Parked);
        assert_eq!(
            causes(&s),
            [("alpha#2".to_string(), QueueWaitCause::Parked)]
        );

        f.gate("alpha#3", "run3", "human_approval", false);
        assert_eq!(wait_capped(&f, 20.0).outcome, QueueWaitOutcome::GateWaiting);

        f.set(QueueState::Merged, &["alpha#2", "alpha#3"]);
        assert_eq!(wait_capped(&f, 20.0).outcome, QueueWaitOutcome::OverCost);
    }

    #[test]
    fn without_a_cap_no_cost_ends_the_wait() {
        let f = Fixture::new();
        running_at_cost(&f, 1000.0);
        let s = f.wait(&[]);
        assert_eq!(s.outcome, QueueWaitOutcome::Timeout);
        let json = wait_json(&s);
        assert!(json["cost_cap"].is_null(), "{json}");
        assert!(json["usage_hold"].is_null(), "{json}");

        // Nor does a wait whose events leave `over-cost` out.
        let opts = QueueWaitOptions {
            exit_on: NOT_SLOW.to_vec(),
            ..capped(20.0)
        };
        let s = f.try_wait(&opts, &mut |_| {}).unwrap();
        assert_eq!(s.outcome, QueueWaitOutcome::Timeout);
    }

    #[test]
    fn over_cost_goes_before_a_slow_step_and_uses_up_no_report() {
        let f = Fixture::new();
        working(&f, "alpha#1", "run1", "script", 600);
        spend(&f.conn, "run1", 25.0);
        let s = wait_capped(&f, 20.0);
        assert_eq!(s.outcome, QueueWaitOutcome::OverCost);
        assert!(s.items[0].delayed_step.is_none());
        assert_eq!(s.items[0].run_id(), Some("run1"));

        // The slow step's report is still there.
        assert_eq!(
            f.wait(&[]).outcome,
            QueueWaitOutcome::Delayed(DelayLevel::Slow)
        );
    }

    #[test]
    fn an_item_over_the_cap_ends_every_wait_until_the_cap_is_raised() {
        let f = Fixture::new();
        running_at_cost(&f, 25.0);
        for _ in 0..2 {
            assert_eq!(wait_capped(&f, 20.0).outcome, QueueWaitOutcome::OverCost);
        }
        assert_eq!(wait_capped(&f, 30.0).outcome, QueueWaitOutcome::Timeout);
        // Equal to the cap isn't over it.
        assert_eq!(wait_capped(&f, 25.0).outcome, QueueWaitOutcome::Timeout);
    }

    #[test]
    fn a_merging_items_merge_run_counts_toward_the_cap() {
        let f = Fixture::new();
        run_item(&f, "alpha#1", "run1", "completed");
        spend(&f.conn, "run1", 12.0);
        insert_test_wf_run(&f.conn, "merge1", "merge-prepared", "running", None);
        set_merge_run(&f.conn, &f.id("alpha#1"), Some("merge1")).unwrap();
        f.set(QueueState::Merging, &["alpha#1"]);
        assert_eq!(wait_capped(&f, 20.0).outcome, QueueWaitOutcome::Timeout);

        spend(&f.conn, "merge1", 9.0);
        let s = wait_capped(&f, 20.0);
        assert_eq!(s.outcome, QueueWaitOutcome::OverCost);
        assert_eq!(s.items[0].cost_usd, Some(21.0));
        assert_eq!(s.items[0].run_id(), Some("merge1"));
    }

    #[test]
    fn queue_status_has_each_items_cost_with_its_child_and_merge_runs() {
        let f = Fixture::new();
        run_item(&f, "alpha#1", "run1", "completed");
        insert_test_wf_run(&f.conn, "child1", "iterate-pr", "completed", None);
        link_child(&f.conn, "run1", "child1");
        insert_test_wf_run(&f.conn, "merge1", "merge-prepared", "running", None);
        spend(&f.conn, "run1", 2.0);
        spend(&f.conn, "child1", 1.5);
        spend(&f.conn, "merge1", 0.25);
        set_merge_run(&f.conn, &f.id("alpha#1"), Some("merge1")).unwrap();
        f.set(QueueState::Merging, &["alpha#1"]);
        f.set(QueueState::Approved, &["alpha#2"]);

        let entries = crate::queue::snapshot_at(&f.conn, &f.config, t0()).unwrap();
        let json = crate::queue::status_json(&entries, &RunnerStatus::default());
        let item = |ticket: &str| {
            json["items"]
                .as_array()
                .unwrap()
                .iter()
                .find(|i| i["repo"] == "alpha" && i["ticket"] == ticket)
                .unwrap()
                .clone()
        };
        assert_eq!(item("1")["cost_usd"], 3.75);
        // Nothing recorded yet.
        assert_eq!(item("2")["cost_usd"], 0.0);
        // A pending item leaves it out.
        assert!(item("3").get("cost_usd").is_none());
    }

    /// The runner holds new starts until `until`, as a usage refusal makes it.
    fn hold_until(f: &Fixture, until: DateTime<Utc>) {
        crate::queue::seed_usage_hold(&f.conn, until, "the five-hour window is at 92%");
    }

    fn hours_ahead(hours: i64) -> DateTime<Utc> {
        t0() + chrono::Duration::hours(hours)
    }

    #[test]
    fn a_usage_hold_ends_the_wait_once_per_reset_time() {
        let f = Fixture::new();
        f.set(QueueState::Running, &["alpha#1"]);
        let until = hours_ahead(1);
        hold_until(&f, until);
        let until = until.to_rfc3339();
        let s = f.wait(&[]);
        assert_eq!(s.outcome, QueueWaitOutcome::UsageHold);
        assert_eq!(s.outcome.exit_code(), 9);
        assert!(s.items.is_empty());
        let json = wait_json(&s);
        assert_eq!(json["outcome"], "usage_hold");
        assert_eq!(json["usage_hold"]["resets_at"], until.as_str());
        assert_eq!(
            json["usage_hold"]["message"],
            "the five-hour window is at 92%"
        );
        let text = format_queue_wait(&s);
        assert!(
            text.contains(&format!(
                "the runner holds new starts for the usage limit until {until}: the five-hour \
                 window is at 92%\nnothing to do: it starts them again then\n"
            )),
            "{text}"
        );

        // The same hold doesn't end the next wait, of this watcher or any other.
        assert_eq!(f.wait(&[]).outcome, QueueWaitOutcome::Timeout);
        assert_eq!(f.wait(&["alpha"]).outcome, QueueWaitOutcome::Timeout);

        // A new reset time is a new hold.
        let later = hours_ahead(2);
        hold_until(&f, later);
        let s = f.wait(&[]);
        assert_eq!(s.outcome, QueueWaitOutcome::UsageHold);
        assert_eq!(s.usage_hold.unwrap().resets_at, later.to_rfc3339());
        assert_eq!(f.wait(&[]).outcome, QueueWaitOutcome::Timeout);
    }

    #[test]
    fn a_gate_goes_before_a_usage_hold_and_uses_up_no_report() {
        let f = Fixture::new();
        f.gate("alpha#1", "run1", "human_approval", false);
        hold_until(&f, hours_ahead(1));
        assert_eq!(f.wait(&[]).outcome, QueueWaitOutcome::GateWaiting);
        // A wait that leaves `usage-hold` out claims nothing either.
        assert_eq!(
            wait_for(&f, &[QueueWaitEvent::Parked]).outcome,
            QueueWaitOutcome::Timeout
        );

        answer(&f, "run1");
        assert_eq!(f.wait(&[]).outcome, QueueWaitOutcome::UsageHold);
    }

    #[test]
    fn a_past_hold_is_none_and_a_gone_runner_is_runner_gone() {
        let f = Fixture::new();
        hold_until(&f, t0() - chrono::Duration::minutes(1));
        assert_eq!(f.wait(&[]).outcome, QueueWaitOutcome::Timeout);

        hold_until(&f, hours_ahead(1));
        f.no_runner();
        assert_eq!(f.wait(&[]).outcome, QueueWaitOutcome::RunnerGone);
        // That wait reported no hold: a runner that starts again with it reports it.
        f.runner(0);
        assert_eq!(f.wait(&[]).outcome, QueueWaitOutcome::UsageHold);
    }

    /// The runner holds new work for disk space since `since` (#4449).
    fn disk_hold_since(f: &Fixture, since: DateTime<Utc>) {
        crate::queue::seed_disk_hold(
            &f.conn,
            Some(DiskHold {
                path: "/var/tmp".into(),
                free_gb: 4.2,
                free_bytes: 4_509_715_660,
                min_free_gb: 20,
                since: since.to_rfc3339(),
            }),
        );
    }

    #[test]
    fn a_disk_hold_ends_the_wait_once_per_hold_with_its_path_and_free_space() {
        let f = Fixture::new();
        f.set(QueueState::Running, &["alpha#1"]);
        disk_hold_since(&f, t0());
        let s = f.wait(&[]);
        assert_eq!(s.outcome, QueueWaitOutcome::DiskHold);
        assert_eq!(s.outcome.exit_code(), 10);
        assert!(s.items.is_empty());
        let json = wait_json(&s);
        assert_eq!(json["outcome"], "disk_hold");
        assert_eq!(json["disk_hold"]["path"], "/var/tmp");
        assert_eq!(json["disk_hold"]["free_gb"], 4.2);
        assert_eq!(json["disk_hold"]["min_free_gb"], 20);
        assert_eq!(json["disk_hold"]["since"], t0().to_rfc3339());
        assert_eq!(json["runner"]["disk_hold"]["path"], "/var/tmp");
        let text = format_queue_wait(&s);
        assert!(
            text.contains(&format!(
                "the runner starts nothing new until there is disk space, since {}: /var/tmp has \
                 4.2 GB free, below [queue] min_free_disk_gb = 20\n",
                t0().to_rfc3339()
            )),
            "{text}"
        );

        // The same hold doesn't end the next wait, of this watcher or any other.
        assert_eq!(f.wait(&[]).outcome, QueueWaitOutcome::Timeout);
        assert_eq!(f.wait(&["alpha"]).outcome, QueueWaitOutcome::Timeout);

        // A new hold is reported again.
        disk_hold_since(&f, hours_ahead(1));
        let s = f.wait(&[]);
        assert_eq!(s.outcome, QueueWaitOutcome::DiskHold);
        assert_eq!(s.disk_hold.unwrap().since, hours_ahead(1).to_rfc3339());
        assert_eq!(f.wait(&[]).outcome, QueueWaitOutcome::Timeout);
    }

    #[test]
    fn a_gate_and_a_usage_hold_go_before_a_disk_hold_and_a_gone_runner_reports_none() {
        let f = Fixture::new();
        f.gate("alpha#1", "run1", "human_approval", false);
        disk_hold_since(&f, t0());
        hold_until(&f, hours_ahead(1));
        assert_eq!(f.wait(&[]).outcome, QueueWaitOutcome::GateWaiting);
        // A wait that leaves `disk-hold` out claims nothing either.
        assert_eq!(
            wait_for(&f, &[QueueWaitEvent::Parked]).outcome,
            QueueWaitOutcome::Timeout
        );
        answer(&f, "run1");
        assert_eq!(f.wait(&[]).outcome, QueueWaitOutcome::UsageHold);

        f.no_runner();
        assert_eq!(f.wait(&[]).outcome, QueueWaitOutcome::RunnerGone);
        // That wait reported no hold: a runner that runs with it reports it.
        f.runner(0);
        assert_eq!(f.wait(&[]).outcome, QueueWaitOutcome::DiskHold);
    }

    // -----------------------------------------------------------------------------------
    // A release ready to ship (#4748)
    // -----------------------------------------------------------------------------------

    /// Item `spec` waits for release `version` to ship, as `queue add --after-release` queues it.
    fn after_release(f: &Fixture, spec: &str, version: &str) {
        edit_item(&f.conn, &f.id(spec), |item| {
            item.after_release = Some(crate::queue::runkon::item::AfterRelease {
                version: version.into(),
                shipped: false,
                open_at_ship: Vec::new(),
                shipped_at: None,
            });
        })
        .unwrap();
    }

    /// The runner last found release `version` of `repo` (of id `repo_id`) ready, with the issues
    /// `members` and the tickets `waiting` that wait for it, and `shipped` or not.
    fn ready_release(
        f: &Fixture,
        (repo_id, repo): (&str, &str),
        version: &str,
        members: &[&str],
        waiting: &[&str],
        shipped: bool,
    ) {
        crate::queue::seed_ready_release(
            &f.conn,
            crate::queue::release_wait::QueueRelease {
                repo: repo.into(),
                version: version.into(),
                state: format!("no release PR from release/{version} into main yet"),
                shipped,
                ready: true,
                open_issues: Vec::new(),
                not_queued: Vec::new(),
                waiting: waiting.iter().map(|w| w.to_string()).collect(),
                queued: None,
            },
            repo_id,
            members,
        );
    }

    /// alpha's 0.30.0 is ready; alpha#2 and alpha#3, of 0.30.1, wait for it, and alpha#1 merged.
    fn next_release_waits(f: &Fixture) {
        f.set(QueueState::Merged, &["alpha#1"]);
        after_release(f, "alpha#2", "0.30.0");
        after_release(f, "alpha#3", "0.30.0");
        ready_release(
            f,
            ("r1", "alpha"),
            "0.30.0",
            &["1"],
            &["alpha#2", "alpha#3"],
            false,
        );
    }

    fn versions(s: &QueueWaitSummary) -> Vec<(String, String)> {
        s.releases
            .iter()
            .map(|r| (r.release.repo.clone(), r.release.version.clone()))
            .collect()
    }

    #[test]
    fn a_ready_release_ends_the_wait_while_the_next_releases_items_wait_for_it() {
        let f = Fixture::new();
        next_release_waits(&f);
        let s = f.wait(&["alpha"]);
        assert_eq!(s.outcome, QueueWaitOutcome::ReleaseReady);
        assert_eq!(s.outcome.exit_code(), 13);
        assert_eq!(s.remaining, 2, "the items that wait for it are left to run");
        assert!(s.items.is_empty());
        assert_eq!(versions(&s), [("alpha".into(), "0.30.0".into())]);
        let json = wait_json(&s);
        assert_eq!(json["outcome"], "release_ready");
        assert_eq!(json["releases"][0]["repo"], "alpha");
        assert_eq!(json["releases"][0]["version"], "0.30.0");
        assert_eq!(json["releases"][0]["ready"], true);
        assert_eq!(json["releases"][0]["shipped"], false);
        assert_eq!(
            json["releases"][0]["waiting"],
            json!(["alpha#2", "alpha#3"])
        );
        assert_eq!(
            json["releases"][0]["state"],
            "no release PR from release/0.30.0 into main yet"
        );
        let text = format_queue_wait(&s);
        assert!(
            text.contains(
                "alpha 0.30.0 is ready to release: all its issues are closed. 2 tickets wait for \
                 it.\n"
            ),
            "{text}"
        );
        assert!(
            !text.contains("Start the release"),
            "alpha has no release workflow: {text}"
        );
    }

    #[test]
    fn a_ready_release_is_reported_once_per_set_of_issues_whoever_waits() {
        let f = Fixture::new();
        next_release_waits(&f);
        assert_eq!(f.wait(&[]).outcome, QueueWaitOutcome::ReleaseReady);
        // Neither this watcher nor another gets it again; the result still lists it.
        let s = f.wait(&[]);
        assert_eq!(s.outcome, QueueWaitOutcome::Timeout);
        assert_eq!(versions(&s), [("alpha".into(), "0.30.0".into())]);
        assert_eq!(f.wait(&["alpha"]).outcome, QueueWaitOutcome::Timeout);

        // An issue added to the milestone and closed: another set of issues, reported again.
        ready_release(
            &f,
            ("r1", "alpha"),
            "0.30.0",
            &["1", "4"],
            &["alpha#2", "alpha#3"],
            false,
        );
        assert_eq!(f.wait(&[]).outcome, QueueWaitOutcome::ReleaseReady);
        assert_eq!(f.wait(&[]).outcome, QueueWaitOutcome::Timeout);
    }

    #[test]
    fn a_wait_that_leaves_out_release_ready_doesnt_end_on_it_or_use_up_its_report() {
        let f = Fixture::new();
        next_release_waits(&f);
        let s = wait_for(&f, &NOT_SLOW);
        assert_eq!(s.outcome, QueueWaitOutcome::Timeout);
        assert_eq!(versions(&s), [("alpha".into(), "0.30.0".into())]);
        let s = wait_for(&f, &[QueueWaitEvent::Gate, QueueWaitEvent::ReleaseReady]);
        assert_eq!(s.outcome, QueueWaitOutcome::ReleaseReady);
    }

    #[test]
    fn with_nothing_left_to_run_the_wait_returns_nothing_to_run_with_the_ready_release() {
        let f = Fixture::new();
        f.set(
            QueueState::Merged,
            &["alpha#1", "alpha#2", "alpha#3", "beta#9"],
        );
        ready_release(&f, ("r1", "alpha"), "0.30.0", &["1", "2", "3"], &[], false);
        let s = f.wait(&[]);
        assert_eq!(s.outcome, QueueWaitOutcome::NothingToRun);
        assert_eq!(s.outcome.exit_code(), 0);
        assert_eq!(versions(&s), [("alpha".into(), "0.30.0".into())]);
        assert_eq!(wait_json(&s)["releases"][0]["version"], "0.30.0");
        let text = format_queue_wait(&s);
        assert!(
            text.contains("alpha 0.30.0 is ready to release: all its issues are closed.\n"),
            "{text}"
        );
    }

    #[test]
    fn a_gate_or_a_failed_item_goes_before_a_ready_release_and_uses_up_no_report() {
        let f = Fixture::new();
        next_release_waits(&f);
        f.gate("beta#9", "run1", "human_approval", false);
        let s = f.wait(&[]);
        assert_eq!(s.outcome, QueueWaitOutcome::GateWaiting);
        assert_eq!(versions(&s), [("alpha".into(), "0.30.0".into())]);

        answer(&f, "run1");
        f.park("beta#9", ParkedFrom::Run, None);
        let s = f.wait(&[]);
        assert_eq!(s.outcome, QueueWaitOutcome::Parked);
        assert_eq!(versions(&s), [("alpha".into(), "0.30.0".into())]);

        // Neither used up the report.
        f.set(QueueState::Merged, &["beta#9"]);
        assert_eq!(f.wait(&[]).outcome, QueueWaitOutcome::ReleaseReady);
    }

    #[test]
    fn a_shipped_release_and_one_of_a_repo_the_wait_leaves_out_arent_reported() {
        let f = Fixture::new();
        ready_release(&f, ("r1", "alpha"), "0.29.0", &["1"], &[], true);
        ready_release(&f, ("r2", "beta"), "2.0.0", &["9"], &["beta#9"], false);
        let s = f.wait(&["alpha"]);
        assert_eq!(s.outcome, QueueWaitOutcome::Timeout);
        assert!(s.releases.is_empty(), "{:?}", versions(&s));
        assert_eq!(wait_json(&s)["releases"], json!([]));

        // beta's is still to report, to a wait that covers beta.
        let s = f.wait(&["beta"]);
        assert_eq!(s.outcome, QueueWaitOutcome::ReleaseReady);
        assert_eq!(versions(&s), [("beta".into(), "2.0.0".into())]);
    }

    #[test]
    fn the_text_names_the_start_of_the_release_when_the_repo_has_a_release_workflow() {
        let f = Fixture::new();
        let checkout = tempfile::tempdir().unwrap();
        let workflows = checkout.path().join(".conductor/workflows");
        std::fs::create_dir_all(&workflows).unwrap();
        std::fs::write(
            workflows.join("release.wf"),
            "workflow release {\n  meta {\n    trigger = \"manual\"\n  }\n}\n",
        )
        .unwrap();
        f.conn
            .execute(
                "UPDATE repos SET local_path = ?1 WHERE id = 'r1'",
                [checkout.path().to_str().unwrap()],
            )
            .unwrap();
        ready_release(&f, ("r1", "alpha"), "0.30.0", &["1"], &["alpha#2"], false);
        let s = f.wait(&[]);
        assert_eq!(s.outcome, QueueWaitOutcome::ReleaseReady);
        assert_eq!(
            s.releases[0].start.as_deref(),
            Some(
                "conductor worktree create alpha chore-release-0.30.0 --from release/0.30.0, \
                 then conductor workflow run release alpha chore-release-0.30.0"
            )
        );
        let text = format_queue_wait(&s);
        assert!(
            text.contains(
                "alpha 0.30.0 is ready to release: all its issues are closed. 1 ticket waits for \
                 it. Start the release: conductor worktree create alpha chore-release-0.30.0 \
                 --from release/0.30.0, then conductor workflow run release alpha \
                 chore-release-0.30.0\n"
            ),
            "{text}"
        );
        assert!(
            !wait_json(&s)["releases"][0]
                .as_object()
                .unwrap()
                .contains_key("start"),
            "an entry has the shape of `queue status --json`"
        );
    }

    #[test]
    fn progress_counts_the_items_left() {
        let one = QueueWaitProgress {
            remaining: 1,
            waited_secs: 125,
        };
        assert_eq!(
            format_queue_wait_progress(&one),
            "1 queue item left to run (waited 2m)"
        );
    }

    /// Give `spec` a running ticket run `run` whose script step says that it waits for a person
    /// with `message` since `since` (#4616).
    fn script_waits(f: &Fixture, spec: &str, run: &str, message: &str, since: &str) {
        working(f, spec, run, "script", 1);
        set_script_wait(f, run, message, since);
    }

    /// The script step of `run` waits for a person with `message` since `since`: a new wait when
    /// either is new.
    fn set_script_wait(f: &Fixture, run: &str, message: &str, since: &str) {
        let wait = json!({"kind": "person", "message": message, "since_at": since});
        f.conn
            .execute(
                "UPDATE workflow_run_steps SET script_wait = ?1 WHERE id = ?2",
                [wait.to_string(), format!("{run}-step")],
            )
            .unwrap();
    }

    const ALLOW: &str = "Allow access in the dialog on this Mac";

    #[test]
    fn a_script_that_waits_for_a_person_ends_the_wait_with_script_waiting() {
        let f = Fixture::new();
        script_waits(&f, "alpha#1", "run1", ALLOW, "2026-01-01T00:00:00Z");
        let s = f.wait(&[]);
        assert_eq!(s.outcome, QueueWaitOutcome::ScriptWaiting);
        assert_eq!(s.outcome.exit_code(), 14);
        assert_eq!(
            causes(&s),
            [("alpha#1".to_string(), QueueWaitCause::ScriptWait)]
        );
        let wait = s.items[0].script_wait.as_ref().expect("its script wait");
        assert_eq!(
            (
                wait.message.as_str(),
                wait.step_id.as_str(),
                wait.run_id.as_str()
            ),
            (ALLOW, "run1-step", "run1")
        );
        let json = wait_json(&s);
        assert_eq!(json["outcome"], "script_waiting");
        assert_eq!(json["items"][0]["script_wait"]["message"], ALLOW);
        assert_eq!(json["items"][0]["script_wait"]["step_name"], "verify");
        let text = format_queue_wait(&s);
        assert!(text.contains("script waits for you: alpha#1"), "{text}");
        assert!(text.contains(ALLOW), "{text}");
        assert!(text.contains("step ID: run1-step"), "{text}");

        // Once the script clears it, the item is at work again.
        f.conn
            .execute("UPDATE workflow_run_steps SET script_wait = NULL", [])
            .unwrap();
        assert_eq!(f.wait(&[]).outcome, QueueWaitOutcome::Timeout);
    }

    #[test]
    fn a_gate_and_a_failed_item_go_before_a_script_wait() {
        let f = Fixture::new();
        script_waits(&f, "alpha#1", "run1", ALLOW, "2026-01-01T00:00:00Z");
        f.gate("alpha#2", "run2", "human_approval", false);
        let s = f.wait(&[]);
        assert_eq!(s.outcome, QueueWaitOutcome::GateWaiting);
        assert!(causes(&s).contains(&("alpha#1".to_string(), QueueWaitCause::ScriptWait)));

        f.set(QueueState::Merged, &["alpha#2"]);
        f.park("alpha#3", ParkedFrom::Run, None);
        let s = f.wait(&[]);
        assert_eq!(s.outcome, QueueWaitOutcome::Parked);
        assert!(causes(&s).contains(&("alpha#1".to_string(), QueueWaitCause::ScriptWait)));

        f.set(QueueState::Merged, &["alpha#3"]);
        assert_eq!(f.wait(&[]).outcome, QueueWaitOutcome::ScriptWaiting);
    }

    #[test]
    fn exit_on_without_script_wait_keeps_waiting_and_counts_the_item_at_work() {
        let f = Fixture::new();
        script_waits(&f, "alpha#1", "run1", ALLOW, "2026-01-01T00:00:00Z");
        let s = wait_for(&f, &NOT_SLOW);
        assert_eq!(s.outcome, QueueWaitOutcome::Timeout);
        assert!(s.items.is_empty(), "{:?}", causes(&s));
        assert_eq!(s.remaining, 4, "the waiting item is left to run");

        let s = wait_for(&f, &[QueueWaitEvent::ScriptWait]);
        assert_eq!(s.outcome, QueueWaitOutcome::ScriptWaiting);
    }

    #[test]
    fn an_ignored_script_wait_doesnt_end_the_wait_but_a_new_one_of_the_item_does() {
        let f = Fixture::new();
        script_waits(&f, "alpha#1", "run1", ALLOW, "2026-01-01T00:00:00Z");
        goes_on_past_the_ignored_item(&f, QueueWaitCause::ScriptWait);

        f.set(QueueState::Merged, &["alpha#2"]);
        let s = wait_ignoring_through(&f, &["alpha#1"], || {
            set_script_wait(&f, "run1", "Touch the key", "2026-01-01T00:05:00Z");
        });
        assert_eq!(s.outcome, QueueWaitOutcome::ScriptWaiting);
        assert_eq!(
            listed(&s),
            [("alpha#1".to_string(), QueueWaitCause::ScriptWait, false)]
        );
        assert_eq!(
            s.items[0].script_wait.as_ref().map(|w| w.message.as_str()),
            Some("Touch the key")
        );
    }

    #[test]
    fn a_wait_with_the_cursor_doesnt_end_for_the_script_wait_it_reported_but_for_a_new_message() {
        let f = Fixture::new();
        script_waits(&f, "alpha#1", "run1", ALLOW, "2026-01-01T00:00:00Z");
        let first = f.wait(&[]);
        assert_eq!(first.outcome, QueueWaitOutcome::ScriptWaiting);

        let s = wait_since(&f, &first.cursor);
        assert_eq!(s.outcome, QueueWaitOutcome::Timeout);
        assert_eq!(
            seen_listed(&s),
            [("alpha#1".to_string(), QueueWaitCause::ScriptWait, true)]
        );

        let (s, polls) = wait_through(&f, since(&first.cursor), || {
            set_script_wait(&f, "run1", "Touch the key", "2026-01-01T00:05:00Z");
        });
        assert!(
            polls > 0,
            "the seen script wait ended the wait: {:?}",
            s.items
        );
        assert_eq!(s.outcome, QueueWaitOutcome::ScriptWaiting);
        assert_eq!(
            seen_listed(&s),
            [("alpha#1".to_string(), QueueWaitCause::ScriptWait, false)]
        );
    }
}
