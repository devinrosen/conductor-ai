//! Block until a queue item needs a person, a step takes longer than usual or nothing is left to
//! run (#3794).
//!
//! One loop ([`wait_for_queue`]) backs both `conductor queue wait` and the
//! `conductor_queue_wait` MCP tool. Each poll classifies one snapshot with [`evaluate`], in
//! this order: a gate waits for a person, an item failed or needs a sign-off (outcome and cause
//! `parked`), nothing is left to run, a step is stalled or slow, the runner is gone. A gate goes
//! before a park because a live run, and the gate's own timeout, wait on it. A delayed step goes
//! before a gone runner, which every call returns and which would hide it.
//!
//! The loop writes one thing: which slow and stalled steps it has reported (#4003), so that the
//! next wait, and any other watcher, doesn't return for them again
//! ([`crate::workflow::step_delay`]). It records a step only when it returns it, so a wait that
//! returns a gate uses up no report. It never calls [`refresh`](super::refresh), which asks `gh`
//! and writes item states.
//!
//! Which items need a person is [`super::needs_person`], the rule `queue status` uses too. (The
//! runner's park and `queue.empty` notifications don't call it: they cover only failed and
//! sign-off items, which always need a person.) A gate counts while it is open, whatever the item's state says: a
//! `merging` item can wait at one, and a `gated` item whose gate was just answered doesn't need
//! a person any more.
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
//! Each item carries `run_status`, the status of its own run (#3951), read the same way as for
//! `queue status`. The outcomes don't use it: only the runner writes item states, so with the
//! runner stopped an item whose run ended still counts as left to run and the wait returns
//! `runner_gone`, whose text then lists the items whose runs ended.

use std::collections::HashSet;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use rusqlite::Connection;
use serde::Serialize;
use serde_json::{json, Value};

use super::after::waiting_after;
use super::item_wait::idle_while_paused;
use super::parking::{park_kind, park_kind_at, ParkKind};
use super::person::NeedsPerson;
use super::readiness::{delayed_steps, item_facts, item_run_lag, GateLookup, ItemFacts};
use super::retry::RetryPlan;
use super::runner::{runner_status_with, SILENT_RUNNER_GRACE};
use super::{
    find_repo, item_left_to_run, list_live_items, ParkedFrom, QueueItem, QueueState,
    QueueStatusAfter, QueueStatusDelay, QueueStatusGate, RunnerStatus, WaitingForSlot,
};
use crate::config::{Config, QueueConfig};
use crate::error::{ConductorError, Result};
use crate::waits::PersonRequest;
use crate::workflow::step_delay::{self, DelayLevel, StepDelay, StepDelays, StepLimits};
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
}

impl QueueWaitEvent {
    pub const ALL: [Self; 6] = [
        Self::Gate,
        Self::Parked,
        Self::Stalled,
        Self::Slow,
        Self::Done,
        Self::RunnerGone,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Gate => "gate",
            Self::Parked => "parked",
            Self::Stalled => "stalled",
            Self::Slow => "slow",
            Self::Done => "done",
            Self::RunnerGone => "runner-gone",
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
    /// A step of its run is past its usual time (#4003): `stalled` or `slow`.
    #[serde(untagged)]
    Delayed(DelayLevel),
}

impl QueueWaitCause {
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

    /// The run to look at or act on: the one with the gate or the delayed step (a child's,
    /// maybe), the merge run of an item that is merging or was parked by its merge, the
    /// `prepare-merge` run of one that is preparing, gated during prepare or parked by its
    /// preparation (#4217), else the ticket run.
    pub fn run_id(&self) -> Option<&str> {
        if let Some(gate) = &self.waiting_gate {
            return Some(&gate.run_id);
        }
        if let Some(delay) = &self.delayed_step {
            return Some(&delay.run_id);
        }
        let item = &self.item;
        if let Some(own) = item.own_run_id() {
            return Some(own);
        }
        if item.parked_from == Some(ParkedFrom::Merge) {
            item.merge_run_id
                .as_deref()
                .or(item.prepare_run_id.as_deref())
        } else {
            item.workflow_run_id.as_deref()
        }
    }
}

#[derive(Debug, Clone)]
pub struct QueueWaitSummary {
    pub outcome: QueueWaitOutcome,
    pub waited_secs: u64,
    /// The repos the wait was limited to. Empty means every repo.
    pub repos: Vec<String>,
    /// How many items are left to run in those repos. The items the queue pause holds don't
    /// count (#4040).
    pub remaining: usize,
    pub runner: RunnerStatus,
    /// The items behind the outcome, in queue order: every gated, failed and sign-off one, the ones
    /// with a delayed step (the stalled before the slow), or the stranded ones when the runner is
    /// gone. With nothing left to run, the items parked
    /// behind another repo's item and the ones the queue pause holds. Empty after a timeout.
    pub items: Vec<QueueWaitItem>,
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
    remaining: usize,
    /// The items with steps past their limit, each with those steps, the worst first. They go
    /// before `outcome` when one of them can still be reported ([`claim_delays`]). Empty when a
    /// person is needed or nothing is left to run, which go first.
    delayed: Vec<(QueueWaitItem, Vec<StepDelay>)>,
}

/// How long the machine has been awake ([`crate::process_utils::awake_for`]).
type AwakeFor<'a> = &'a dyn Fn() -> Option<Duration>;

/// Classify the queue's `items`, over the ones of `scope` (repo ids; `None` is every repo).
/// Only the events of `exit_on` give an outcome or a delayed step (#4174). An item that needs a
/// person for an event left out is dropped, and a delayed step of a level left out isn't kept,
/// so it isn't claimed and its report stays for a watcher that asks for it.
fn evaluate(
    conn: &Connection,
    mut items: Vec<QueueItem>,
    scope: Option<&HashSet<String>>,
    runner: &RunnerStatus,
    delays: &mut StepDelays<'_>,
    awake: AwakeFor<'_>,
    exit_on: &[QueueWaitEvent],
) -> Result<Evaluation> {
    let on = |event: QueueWaitEvent| exit_on.contains(&event);
    if let Some(ids) = scope {
        items.retain(|i| ids.contains(&i.repo_id));
    }
    let now = Utc::now();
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
    // An item being fixed is left to run, but not for the runner (#3877). A settling one is
    // left to run for the runner, which checks it again (#4220), and so is one whose merge the
    // runner retries (#4265).
    let remaining = items
        .iter()
        .filter(|i| item_left_to_run(i, now) && !held(i))
        .count();
    let for_runner = items
        .iter()
        .filter(|i| (i.state.is_left_to_run() || owed_by_runner(i, now)) && !held(i))
        .count();

    let mut need_person = Vec::new();
    let mut others = Vec::new();
    for item in items {
        let ItemFacts {
            waiting_gate,
            waiting_for_slot,
            retry,
            person_request: request,
            run_status,
        } = item_facts(conn, &item, GateLookup::Strict, now)?;
        let Some(cause) = QueueWaitCause::of(request.as_ref(), waiting_gate.is_some(), &item, now)
        else {
            continue;
        };
        let cause = if cause == QueueWaitCause::LeftToRun && held(&item) {
            QueueWaitCause::Paused
        } else {
            cause
        };
        let list = match cause {
            QueueWaitCause::Gate if !on(QueueWaitEvent::Gate) => continue,
            QueueWaitCause::Parked | QueueWaitCause::NotReady if !on(QueueWaitEvent::Parked) => {
                continue
            }
            QueueWaitCause::Gate | QueueWaitCause::Parked | QueueWaitCause::NotReady => {
                &mut need_person
            }
            // `QueueWaitCause::of` gives neither of the last two: see `claim_delays`.
            QueueWaitCause::Dependency
            | QueueWaitCause::LeftToRun
            | QueueWaitCause::Paused
            | QueueWaitCause::Delayed(_) => &mut others,
        };
        let waiting_after = waiting_after(conn, &item);
        list.push(QueueWaitItem {
            item,
            cause,
            waiting_gate,
            retry,
            waiting_after,
            run_status,
            waiting_for_slot,
            delayed_step: None,
        });
    }

    let mut delayed = Vec::new();
    if need_person.is_empty() && remaining > 0 {
        let awake = awake();
        for w in &others {
            if w.cause != QueueWaitCause::LeftToRun {
                continue;
            }
            let mut steps = delayed_steps(conn, &w.item, delays, now, awake);
            steps.retain(|step| on(QueueWaitEvent::of_delay(step.level)));
            if !steps.is_empty() {
                delayed.push((w.clone(), steps));
            }
        }
    }

    let (outcome, items) = if !need_person.is_empty() {
        let gated = need_person.iter().any(|i| i.cause == QueueWaitCause::Gate);
        let outcome = if gated {
            QueueWaitOutcome::GateWaiting
        } else {
            QueueWaitOutcome::Parked
        };
        (Some(outcome), need_person)
    } else if remaining == 0 {
        if on(QueueWaitEvent::Done) {
            // Only dependency parks and items held by the queue pause can be in `others` here.
            (Some(QueueWaitOutcome::NothingToRun), others)
        } else {
            (None, Vec::new())
        }
    } else if !runner.running && for_runner > 0 && on(QueueWaitEvent::RunnerGone) {
        others.retain(|i| i.cause == QueueWaitCause::LeftToRun);
        (Some(QueueWaitOutcome::RunnerGone), others)
    } else {
        (None, Vec::new())
    };
    Ok(Evaluation {
        outcome,
        items,
        remaining,
        delayed,
    })
}

/// Claim one report for each item of `delayed`: its worst step that has something new to report
/// ([`step_delay::claim`]). Returns the items with a claimed step, the stalled before the slow. A
/// failed claim is logged and reports nothing.
fn claim_delays(
    conn: &Connection,
    config: &QueueConfig,
    delayed: Vec<(QueueWaitItem, Vec<StepDelay>)>,
) -> Vec<QueueWaitItem> {
    let now = Utc::now();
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
        reported.push(item);
    }
    reported.sort_by_key(|item| item.cause != QueueWaitCause::Delayed(DelayLevel::Stalled));
    reported
}

/// Block until an item of `opts.repos` needs a person, none of them is left to run, a step of one
/// is slow or stalled and wasn't reported yet, the runner is gone while some are left, or
/// `opts.timeout` passes. Calls `on_progress` every
/// `opts.progress_interval`.
///
/// Only the events of `opts.exit_on` end the wait (#4174); the timeout always does. A wait that
/// leaves out `slow` or `stalled` doesn't use up the report of such a step, and one that leaves
/// out `done` with no timeout goes on after the queue empties.
///
/// Returns `RepoNotFound` for an unknown slug, and an error when an item's gate can't be read:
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
        on_progress,
    )
}

/// [`wait_for_queue`], with `alive` deciding whether the runner's PID is a live process, and
/// `awake` saying how long the machine has been awake.
fn wait_with(
    conn: &Connection,
    config: &Config,
    opts: &QueueWaitOptions,
    alive: &dyn Fn(u32) -> bool,
    awake: AwakeFor<'_>,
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
        let items = list_live_items(conn)?;
        let runner = runner_status_with(conn, Utc::now(), alive)?;
        let evaluation = evaluate(
            conn,
            items,
            scope.as_ref(),
            &runner,
            &mut delays,
            awake,
            &opts.exit_on,
        )?;
        let reported = claim_delays(conn, &config.queue, evaluation.delayed);
        let silent = !runner.running && runner.pid.is_some_and(alive);
        let held = if silent {
            silent_since.get_or_insert_with(Instant::now).elapsed() < opts.silent_grace
        } else {
            silent_since = None;
            false
        };
        let timed_out = opts.timeout.is_some_and(|t| started.elapsed() >= t);
        let (outcome, items) = match evaluation.outcome {
            _ if !reported.is_empty() => {
                let level = reported[0].delayed_step.as_ref().map(|d| d.level);
                (level.map(QueueWaitOutcome::Delayed), reported)
            }
            Some(outcome) if !held || outcome != QueueWaitOutcome::RunnerGone => {
                (Some(outcome), evaluation.items)
            }
            _ => (timed_out.then_some(QueueWaitOutcome::Timeout), Vec::new()),
        };
        if let Some(outcome) = outcome {
            return Ok(QueueWaitSummary {
                outcome,
                waited_secs: started.elapsed().as_secs(),
                repos,
                remaining: evaluation.remaining,
                runner,
                items,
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
            json!({
                "id": i.id,
                "repo": i.repo_slug,
                "ticket": i.ticket_source_id,
                "title": i.ticket_title,
                "url": i.ticket_url,
                "state": i.state,
                "cause": w.cause,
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
                "waiting_gate": w.waiting_gate.as_ref().map(QueueStatusGate::from),
                "retry": w.retry,
                "waiting_after": w.waiting_after,
                "being_fixed": i.being_fixed_now(),
                "check": i.check,
            })
        })
        .collect();
    json!({
        "outcome": s.outcome,
        "waited_secs": s.waited_secs,
        "repos": s.repos,
        "remaining": s.remaining,
        "runner": s.runner,
        "items": items,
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
    for w in &s.items {
        let label = w.item.label();
        let reason = w.item.parked_reason.as_deref().unwrap_or("no reason given");
        let run = w
            .run_id()
            .map(|id| format!("  run: {id}\n"))
            .unwrap_or_default();
        match (w.cause, &w.waiting_gate) {
            (QueueWaitCause::Gate, Some(g)) => {
                out.push_str(&format!(
                    "gate: {label} ({}) waits at {} [{}]\n",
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
            (QueueWaitCause::Paused, _) => {
                out.push_str(&format!(
                    "held by the queue pause: {label} ({})\n",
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
            (QueueWaitCause::NotReady, _) => {
                out.push_str(&format!("not ready: {label}: {reason}\n"));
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
                        "sign-off: {label}: {reason}\n{run}  next: conductor queue approve {label}\n"
                    ));
                    continue;
                }
                let shown = match park_kind(&w.item) {
                    Some(ParkKind::AlreadyFixed) => "already fixed",
                    _ => "failed",
                };
                out.push_str(&format!("{shown}: {label}: {reason}\n{run}"));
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

#[cfg(test)]
mod tests {
    use crate::queue::list_items;
    use crate::test_helpers::queue_fixture::check;
    use runkon_pool::PoolKey;

    use super::*;
    use crate::queue::check::{upsert_verdict, StoredVerdict};
    use crate::queue::runkon::item::AGENT_POOL;
    use crate::queue::{
        add_items, edit_item, inherit_wait, park_item, remove_item, resolve_item, seed_runner_at,
        set_merge_run, set_run, set_state, stop_seeded_runner, suspend_for_place, CheckState,
        ItemCheck, ItemHold, SignOff, Verdict, DEFAULT_WORKFLOW,
    };
    use crate::test_helpers::{
        create_test_conn, insert_test_repo, insert_test_wf_run, insert_test_wf_step, make_ticket,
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
            let at = Utc::now() - chrono::Duration::seconds(age_secs);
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
            wait_with(&self.conn, &self.config, opts, &alive, &awake, on_progress)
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
            remove_item(&f.conn, &item.id).unwrap();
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

            let entries = crate::queue::snapshot(&f.conn, &f.config).unwrap();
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
        let needs = crate::queue::needs_person(&item, gate.as_ref());
        let request = person_request_of(f, spec);
        if request.as_ref().is_none_or(|r| r.claim.is_none()) {
            assert_eq!(request.is_some(), needs, "{spec}: {request:?}");
        }
        assert_eq!(
            request.as_ref().is_some_and(PersonRequest::needs_person),
            needs,
            "{spec}: {request:?}"
        );
        needs
    }

    /// The person request of the item in a snapshot; `None` when it isn't listed (finished).
    fn person_request_of(f: &Fixture, spec: &str) -> Option<PersonRequest> {
        crate::queue::snapshot(&f.conn, &f.config)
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
        crate::queue::mark_fixing(&f.conn, "alpha#1", "fixing it", None, Utc::now()).unwrap();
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
        let until = (Utc::now() + chrono::Duration::seconds(90)).to_rfc3339();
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
        let until = (Utc::now() + chrono::Duration::seconds(90)).to_rfc3339();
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
        let entries = crate::queue::snapshot(&f.conn, &f.config).unwrap();
        let open = entries
            .iter()
            .find(|e| e.item.label() == "alpha#1")
            .unwrap();
        assert!(open.needs_person());
        assert_eq!(open.needs_person_reason(), Some(NeedsPerson::Gate));
        assert_eq!(open.shown_state(), "gated");

        answer(&f, "run1");
        suspend_for_place(&f.conn, "run1", &PoolKey::new(AGENT_POOL), "implement");
        let entries = crate::queue::snapshot(&f.conn, &f.config).unwrap();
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
            },
            Utc::now(),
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
        crate::queue::resume_queue(&f.conn, Utc::now()).unwrap();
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
        assert!(
            text.lines()
                .any(|l| l == "already fixed: alpha#1: the reason"),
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
        assert!(text.contains("sign-off: alpha#1: the reason\n"), "{text}");
        assert!(text.contains("conductor queue approve alpha#1"), "{text}");
        assert!(text.contains("failed: alpha#2: the reason\n"), "{text}");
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
        let started = Utc::now() - chrono::Duration::minutes(minutes);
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
        let entries = crate::queue::snapshot(&f.conn, &f.config).unwrap();
        let json = crate::queue::status_json(&entries, &RunnerStatus::default());
        let levels: Vec<_> = json["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["delayed_step"]["level"].as_str())
            .collect();
        assert_eq!(levels, [None, Some("slow"), None, None]);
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
                "UPDATE step_delay_reports SET \
                 stalled_reported_at = datetime('now', '-31 minutes')",
                [],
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
            &(Utc::now() - chrono::Duration::minutes(600)).to_rfc3339(),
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
        crate::queue::snapshot(&f.conn, &f.config)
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

        crate::queue::mark_fixing(&f.conn, "alpha#1", "fixing it", None, Utc::now()).unwrap();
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
            checked_at: Utc::now().to_rfc3339(),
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
}
