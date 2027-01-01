//! `queue milestone-report`: how long a milestone took, and where the time went (#4250).
//!
//! `runkon-stats` works out when the milestone's runs were running, waiting and working, so runs
//! and waits that overlap count once. This module says which runs those are, and adds what only
//! the queue knows: when each ticket was queued and merged, why nothing ran for a while, and which
//! tickets set the end. The definitions are in docs/queue.md, "How long a milestone took".

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use chrono::{DateTime, Duration, Utc};
use runkon_pool::PoolKey;
use runkon_queue::{AttemptEnd, QueueError, RunnerStore, SqliteQueueStore};
use runkon_stats::{
    interval, run_set_times, HistorySource, Interval, RunSetTimes, StatsError, StatsOptions,
    WaitKind,
};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};

use super::check::CHECK_WORKFLOW;
use super::runkon::item::AGENT_POOL;
use super::store::Stores;
use super::QueueState;
use crate::config::Config;
use crate::error::{ConductorError, Result};
use crate::tickets::TicketSyncer;
use crate::usage::{fmt_duration, parse_time};
use crate::workflow::manager::failure_chain::run_failure_deepest_steps;
use crate::workflow::run_figures::pool_waits_recorded_since;
use crate::workflow::stats_history::{ConductorHistory, MemoHistory};
use crate::workflow::{
    get_steps_for_runs, queue_root_runs, WorkflowRun, WorkflowRunStatus, WorkflowStepStatus,
};

mod causes;

use causes::{ItemWait, Pieces, USAGE_LIMIT};

/// How far a usage hold, a pause or a wait for a release may start after a stretch with nothing
/// running, or end before it, and still cover it, and how long a gap between two of them may be;
/// and how long before the stretch a run may have ended to be its cause. The runner acts only at
/// its polls, so neither is exact.
const TOLERANCE: Duration = Duration::seconds(60);

/// How long a milestone took and where the time went, as `conductor queue milestone-report --json`,
/// `conductor_queue_milestone_report` and `GET /api/queue/milestone-report` return it. An absent value is `null`,
/// never a missing key. Every length is in milliseconds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct QueueReport {
    /// The milestone, whose tickets target `release/<milestone>`.
    pub milestone: String,
    /// The repo's slug.
    pub repo: String,
    /// From the first ticket queued to the last one merged, or to now while none is merged.
    pub wall_ms: i64,
    /// The time with any of the milestone's runs going. Runs that overlap count once.
    pub running_ms: i64,
    /// What the runs waited for, by kind.
    pub waits_ms: ReportWaits,
    /// Which of the milestone's runs had their pool waits recorded.
    pub pool_waits_recorded: PoolWaitsRecorded,
    /// How long the tickets waited for each pool: each ticket's own `pool_waits` added up, and the
    /// longest wait of any of them. Two tickets that wait at once both count, so this can be more
    /// than `waits_ms.pool` and than `wall_ms`. The longest `waited_ms` first, then by name;
    /// `null` unless `pool_waits_recorded` is `all`.
    pub pool_waits: Option<Vec<PoolWaitTimes>>,
    /// `running_ms` less the time in which the runs only waited.
    pub active_ms: i64,
    /// The stretches with nothing running, oldest first.
    pub idle: Vec<IdleStretch>,
    /// The tickets in queue order, then those that left the queue but had a run.
    pub tickets: Vec<TicketTimes>,
    /// The tickets that set the end, first to last: each one blocked the next, which started only
    /// after it had merged. Empty while nothing is merged.
    pub chain: Vec<String>,
}

/// How long the runs waited, by kind. A wait in one run doesn't count while a step of another
/// works. Kinds can overlap, so they needn't add up to `running_ms` less `active_ms`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ReportWaits {
    /// At a gate, for a person.
    pub gate: i64,
    /// For a place in a pool; `null` when it wasn't recorded for all of the runs.
    pub pool: Option<i64>,
    /// For an outside source, such as CI.
    pub external: i64,
    /// For a usage limit to reset.
    pub usage: i64,
    /// From the end of a failed or stopped run until it was resumed.
    pub stopped: i64,
}

/// Which of a milestone's runs started after conductor began to record waits for a pool place.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "lowercase")]
pub enum PoolWaitsRecorded {
    /// Every run did.
    All,
    /// Only some did.
    Some,
    /// None did.
    None,
}

/// How long runs waited for one pool, less the time the pool was held for a usage limit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct PoolWaitTimes {
    /// The pool's key, as in `/api/pools`.
    pub pool: String,
    /// How long they waited for it. For a ticket, overlapping waits count once, and not while a
    /// step of the ticket worked; for a milestone, the sum over its tickets.
    pub waited_ms: i64,
    /// The longest single wait of one run.
    pub longest_ms: i64,
}

/// The pool waits of a ticket's runs, the longest `waited_ms` first, then by name. A pool whose
/// waits a working step covered in full took no time, so it has no entry.
fn ticket_pool_waits(set: &RunSetTimes) -> Vec<PoolWaitTimes> {
    let mut waits: Vec<PoolWaitTimes> = set
        .pool_waits
        .iter()
        .filter(|(_, wait)| wait.wait_ms > 0)
        .map(|(pool, wait)| PoolWaitTimes {
            pool: pool.clone(),
            waited_ms: wait.wait_ms,
            longest_ms: wait.longest_ms,
        })
        .collect();
    sort_pool_waits(&mut waits);
    waits
}

/// The pool waits of `tickets` added up: for each pool the sum of `waited_ms` and the longest
/// `longest_ms`, in the order of [`ticket_pool_waits`].
pub(super) fn sum_pool_waits<'a>(
    tickets: impl IntoIterator<Item = &'a [PoolWaitTimes]>,
) -> Vec<PoolWaitTimes> {
    let mut sums: std::collections::BTreeMap<&str, (i64, i64)> = Default::default();
    for wait in tickets.into_iter().flatten() {
        let sum = sums.entry(wait.pool.as_str()).or_default();
        sum.0 += wait.waited_ms;
        sum.1 = sum.1.max(wait.longest_ms);
    }
    let mut waits: Vec<PoolWaitTimes> = sums
        .into_iter()
        .map(|(pool, (waited_ms, longest_ms))| PoolWaitTimes {
            pool: pool.to_string(),
            waited_ms,
            longest_ms,
        })
        .collect();
    sort_pool_waits(&mut waits);
    waits
}

fn sort_pool_waits(waits: &mut [PoolWaitTimes]) {
    waits.sort_by(|a, b| b.waited_ms.cmp(&a.waited_ms).then_with(|| a.pool.cmp(&b.pool)));
}

/// A stretch of time in which none of the milestone's runs was going.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct IdleStretch {
    /// When it began (RFC 3339).
    pub from: String,
    /// When it ended (RFC 3339).
    pub to: String,
    /// Why nothing ran, the first of these that applies: `usage limit`; `paused: <reason>`, or
    /// `paused` for a pause without a reason; `waits for release <version>`, when every ticket of
    /// the milestone that hadn't merged waited for that release to ship;
    /// `after #<ticket> <status> at <step>`; `#<ticket> attempt failed: <why>`;
    /// `#<ticket> attempt expired`; or `unknown`. A stretch that the first three cover together
    /// is split where the cause changes, so each part has its own label.
    pub label: String,
    /// The ticket the label names; `null` when it names none.
    pub item: Option<String>,
}

/// When a ticket of the milestone was queued, started and merged.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct TicketTimes {
    /// The ticket's number in its tracker.
    pub ticket: String,
    /// When it was queued (RFC 3339); `null` for a ticket that left the queue.
    pub queued_at: Option<String>,
    /// When its first run started (RFC 3339); `null` without a run.
    pub started_at: Option<String>,
    /// When the queue's merge of its PR ended (RFC 3339); `null` when it didn't merge it.
    pub merged_at: Option<String>,
    /// The time its runs were going, less the time in which they only waited.
    pub working_ms: i64,
    /// How long its runs, their child runs included, waited for each pool. Overlapping waits
    /// count once, and not while a step of the ticket worked; `longest_ms` is the longest single
    /// wait. The longest `waited_ms` first, then by name; `null` unless its pool waits were
    /// recorded for all of its runs.
    pub pool_waits: Option<Vec<PoolWaitTimes>>,
}

/// A ticket of the milestone, with the times the report is worked out from.
#[derive(Debug, Clone, Default, PartialEq)]
pub(super) struct Ticket {
    pub(super) id: String,
    pub(super) source_id: String,
    pub(super) queued: Option<DateTime<Utc>>,
    pub(super) started: Option<DateTime<Utc>>,
    pub(super) merged: Option<DateTime<Utc>>,
    /// Its top-level runs.
    pub(super) runs: Vec<String>,
    /// When each of its top-level runs started.
    pub(super) run_starts: Vec<DateTime<Utc>>,
}

/// A top-level run that ended `failed`, `cancelled` or `stopped`.
#[derive(Debug, Clone, PartialEq)]
struct BrokenRun {
    id: String,
    ticket: String,
    status: WorkflowRunStatus,
    ended: DateTime<Utc>,
}

/// A failed or expired start of one of the items.
#[derive(Debug, Clone, PartialEq)]
struct EndedAttempt {
    ticket: String,
    ended: DateTime<Utc>,
    /// Why it failed; `None` when it expired.
    why: Option<String>,
}

/// What the queue and its runs say about a milestone.
#[derive(Debug, Default)]
pub(super) struct Milestone {
    pub(super) tickets: Vec<Ticket>,
    broken: Vec<BrokenRun>,
    attempts: Vec<EndedAttempt>,
    run_starts: Vec<DateTime<Utc>>,
    /// What each item of the milestone waited for before it could start (#4700).
    waits: Vec<ItemWait>,
    /// The top-level runs counted for the tickets, oldest first: their ID, status and end.
    pub(super) root_runs: Vec<(String, String, Option<String>)>,
}

impl Milestone {
    /// The ticket `id`, added at the end when it is new.
    fn ticket(&mut self, id: &str, source_id: &str) -> &mut Ticket {
        let at = match self.tickets.iter().position(|t| t.id == id) {
            Some(at) => at,
            None => {
                self.tickets.push(Ticket {
                    id: id.to_string(),
                    source_id: source_id.to_string(),
                    ..Default::default()
                });
                self.tickets.len() - 1
            }
        };
        &mut self.tickets[at]
    }
}

/// The report of `milestone` in the repo `repo_slug` as of `now`; `None` when the queue has no
/// item and no run for its release branch. Reads only the database.
pub fn milestone_report(
    conn: &Connection,
    config: &Config,
    repo_slug: &str,
    milestone: &str,
    now: DateTime<Utc>,
) -> Result<Option<QueueReport>> {
    let milestone = crate::github::normalize_milestone(Some(milestone))
        .ok_or_else(|| ConductorError::InvalidInput("the milestone is empty".to_string()))?;
    let repo = super::find_repo(conn, config, repo_slug)?;
    let stores = Stores::on(conn)?;
    let found = read_milestone(conn, &stores, &repo.id, &super::release_branch(milestone))?;
    let history = history(&stores)?;
    report_of(conn, &history, &repo, milestone, &found, now)
}

/// The report of `milestone`, whose items and runs `found` has read already, from `history`.
/// The times of each ticket come from runs the times of all of them read already, so a
/// [`MemoHistory`] answers them without reading again.
pub(super) fn report_of(
    conn: &Connection,
    history: &dyn HistorySource,
    repo: &crate::repo::Repo,
    milestone: &str,
    found: &Milestone,
    now: DateTime<Utc>,
) -> Result<Option<QueueReport>> {
    if found.tickets.is_empty() {
        return Ok(None);
    }

    let opts = StatsOptions::default();
    let times = |runs: &[String]| run_set_times(history, runs, &opts, now);
    let all_runs: Vec<String> = found.tickets.iter().flat_map(|t| t.runs.clone()).collect();
    let window = window(&found.tickets, now);
    // The holds of the whole window first: the memo answers the times below from them.
    let window_holds = match window {
        Some(window) => Some(history.usage_holds(&PoolKey::new(AGENT_POOL), window)?),
        None => None,
    };
    let set = times(&all_runs)?;

    let idle = match window {
        Some(window) => {
            let stretches = interval::subtract(&[window], &set.running);
            let holds: Pieces = window_holds
                .unwrap_or_default()
                .into_iter()
                .map(|hold| (hold, USAGE_LIMIT.to_string()))
                .collect();
            let spans = super::pause_log::pause_spans(conn, window.end)?;
            let pauses = causes::pause_pieces(&spans, &repo.slug, &found.tickets, window);
            let releases = causes::release_waits(&found.waits, &found.tickets, window);
            label_stretches(conn, &stretches, [&holds, &pauses, &releases], found)?
        }
        None => Vec::new(),
    };
    let since = pool_waits_recorded_since(conn)?;
    let tickets = found
        .tickets
        .iter()
        .map(|t| {
            let own = times(&t.runs)?;
            let recorded = pool_waits_recorded(since, &t.run_starts) == PoolWaitsRecorded::All;
            Ok(TicketTimes {
                ticket: t.source_id.clone(),
                queued_at: t.queued.map(|at| at.to_rfc3339()),
                started_at: t.started.map(|at| at.to_rfc3339()),
                merged_at: t.merged.map(|at| at.to_rfc3339()),
                working_ms: own.working_ms,
                pool_waits: recorded.then(|| ticket_pool_waits(&own)),
            })
        })
        .collect::<Result<Vec<_>>>()?;
    let ids: Vec<String> = found.tickets.iter().map(|t| t.id.clone()).collect();
    let blocks = TicketSyncer::new(conn).get_blocks_edges_within_set(&ids)?;

    let recorded = pool_waits_recorded(since, &found.run_starts);
    let pool_waits = (recorded == PoolWaitsRecorded::All).then(|| {
        sum_pool_waits(
            tickets
                .iter()
                .filter_map(|t| t.pool_waits.as_deref()),
        )
    });
    let waited = |kind: WaitKind| set.wait_ms.get(&kind).copied().unwrap_or(0);
    Ok(Some(QueueReport {
        milestone: milestone.to_string(),
        repo: repo.slug.clone(),
        wall_ms: window.map_or(0, |w| w.duration().num_milliseconds()),
        running_ms: set.running_ms,
        waits_ms: ReportWaits {
            gate: waited(WaitKind::PersonGate),
            pool: (recorded == PoolWaitsRecorded::All).then(|| waited(WaitKind::Pool)),
            external: waited(WaitKind::External),
            usage: waited(WaitKind::UsageHold),
            stopped: waited(WaitKind::Stopped),
        },
        pool_waits_recorded: recorded,
        pool_waits,
        active_ms: set.working_ms,
        idle,
        tickets,
        chain: chain(&found.tickets, &blocks),
    }))
}

/// What to say when [`milestone_report`] has no report.
pub fn nothing_to_report(repo_slug: &str, milestone: &str) -> String {
    format!(
        "the queue has no item and no run for {} in {repo_slug}",
        super::release_branch(milestone.trim())
    )
}

/// The tickets of the milestone with base `base`, and what their runs and starts ended as.
pub(super) fn read_milestone(
    conn: &Connection,
    stores: &Stores<'_>,
    repo_id: &str,
    base: &str,
) -> Result<Milestone> {
    read_milestone_from(conn, &stores.rows(conn)?, repo_id, base)
}

/// [`read_milestone`] over `rows`, which the caller has read from the queue.
pub(super) fn read_milestone_from(
    conn: &Connection,
    rows: &[super::store::Row],
    repo_id: &str,
    base: &str,
) -> Result<Milestone> {
    let mut found = Milestone::default();
    let mut item_runs: HashMap<String, (String, String)> = HashMap::new();
    let mut merge_runs: HashSet<String> = HashSet::new();
    for row in rows {
        let item = row.view.clone();
        if item.repo_id != repo_id || item.base_branch != base {
            continue;
        }
        let ticket = found.ticket(&item.ticket_id, &item.ticket_source_id);
        ticket.queued = earliest(ticket.queued, Some(row.item.created_at));
        found.waits.extend(ItemWait::of(
            &item.ticket_id,
            row.item.created_at,
            item.after_release.as_ref(),
            item.state,
        ));
        let key = (item.ticket_id.clone(), item.ticket_source_id.clone());
        for run in item.run_ids() {
            item_runs.insert(run, key.clone());
        }
        if item.state == QueueState::Merged {
            merge_runs.extend(item.merge_run_id);
        }
        for attempt in row.item.attempts.iter().cloned() {
            found.attempts.push(EndedAttempt {
                ticket: item.ticket_source_id.clone(),
                ended: attempt.ended,
                why: match attempt.end {
                    AttemptEnd::Failed { why } => Some(why),
                    AttemptEnd::Expired => None,
                },
            });
        }
    }

    let run_ids: Vec<String> = item_runs.keys().cloned().collect();
    let ticket_ids: Vec<String> = found.tickets.iter().map(|t| t.id.clone()).collect();
    let roots = queue_root_runs(conn, repo_id, base, &run_ids, &ticket_ids, CHECK_WORKFLOW)?;
    for run in roots {
        // The item that records a run says whose it is.
        let Some((ticket_id, source_id)) = item_runs.remove(&run.id).or(run.ticket) else {
            continue;
        };
        let started = WorkflowRun::parse_stored_time(&run.started_at);
        let ended = run
            .ended_at
            .as_deref()
            .and_then(WorkflowRun::parse_stored_time);
        let ticket = found.ticket(&ticket_id, &source_id);
        ticket.started = earliest(ticket.started, started);
        if merge_runs.contains(&run.id) && run.status == WorkflowRunStatus::Completed {
            ticket.merged = ticket.merged.max(ended);
        }
        ticket.runs.push(run.id.clone());
        ticket.run_starts.extend(started);
        found
            .root_runs
            .push((run.id.clone(), run.status.to_string(), run.ended_at.clone()));
        found.run_starts.extend(started);
        let broken = matches!(
            run.status,
            WorkflowRunStatus::Failed | WorkflowRunStatus::Cancelled | WorkflowRunStatus::Stopped
        );
        if let (true, Some(ended)) = (broken, ended) {
            found.broken.push(BrokenRun {
                id: run.id,
                ticket: source_id,
                status: run.status,
                ended,
            });
        }
    }
    Ok(found)
}

fn earliest(a: Option<DateTime<Utc>>, b: Option<DateTime<Utc>>) -> Option<DateTime<Utc>> {
    a.into_iter().chain(b).min()
}

/// The run history on the connection of `stores`, which it must not outlive. It keeps what it
/// reads, so one answer that reads the same runs more than once reads them once.
pub(super) fn history(stores: &Stores<'_>) -> Result<MemoHistory> {
    // The store the stores opened already, so the history opens none of its own.
    let runner = Arc::clone(&stores.queue);
    let holds = move |pool: &PoolKey, span: Interval| {
        usage_holds(&runner, pool, span).map_err(|e| StatsError::Source(e.to_string()))
    };
    Ok(MemoHistory::new(ConductorHistory::new(
        stores.shared(),
        Arc::new(holds),
    )))
}

/// When the runner held `pool` for a usage limit within `span`.
fn usage_holds(
    runner: &SqliteQueueStore,
    pool: &PoolKey,
    span: Interval,
) -> std::result::Result<Vec<Interval>, QueueError> {
    let entries = runner.hold_log(pool, span.start, span.end)?;
    Ok(entries
        .iter()
        .map(|e| Interval::new(e.since, e.ended_at.unwrap_or(span.end)))
        .collect())
}

/// Which of the runs that started at `starts` had their pool waits recorded, when conductor
/// records them since `since`.
fn pool_waits_recorded(
    since: Option<DateTime<Utc>>,
    starts: &[DateTime<Utc>],
) -> PoolWaitsRecorded {
    let recorded = starts
        .iter()
        .filter(|start| since.is_some_and(|since| **start >= since))
        .count();
    if recorded == starts.len() {
        PoolWaitsRecorded::All
    } else if recorded == 0 {
        PoolWaitsRecorded::None
    } else {
        PoolWaitsRecorded::Some
    }
}

/// From the first ticket queued, or started when that is earlier, to the last one merged, or to
/// `now` while none is. `None` when no ticket has a start.
pub(super) fn window(tickets: &[Ticket], now: DateTime<Utc>) -> Option<Interval> {
    let start = tickets
        .iter()
        .flat_map(|t| [t.queued, t.started])
        .flatten()
        .min()?;
    let end = tickets.iter().filter_map(|t| t.merged).max();
    Some(Interval::new(start, end.unwrap_or(now)))
}

/// Why nothing ran during a stretch.
#[derive(Debug, Clone, Copy, PartialEq)]
enum IdleCause<'a> {
    UsageLimit,
    Run(&'a BrokenRun),
    Attempt(&'a EndedAttempt),
    Unknown,
}

/// The first of these that applies to `stretch`: a usage hold covers it, a run broke right before
/// it, or a start of an item failed or expired during it.
fn idle_cause<'a>(
    stretch: Interval,
    holds: &[Interval],
    broken: &'a [BrokenRun],
    attempts: &'a [EndedAttempt],
) -> IdleCause<'a> {
    if covers(holds, stretch) {
        return IdleCause::UsageLimit;
    }
    let run = broken
        .iter()
        .filter(|run| run.ended <= stretch.start && run.ended >= stretch.start - TOLERANCE)
        .max_by(|a, b| (a.ended, &a.id).cmp(&(b.ended, &b.id)));
    if let Some(run) = run {
        return IdleCause::Run(run);
    }
    attempts
        .iter()
        .filter(|attempt| attempt.ended >= stretch.start && attempt.ended <= stretch.end)
        .max_by_key(|attempt| attempt.ended)
        .map_or(IdleCause::Unknown, IdleCause::Attempt)
}

/// Whether `holds` cover `stretch`, but for at most [`TOLERANCE`] at each end.
fn covers(holds: &[Interval], stretch: Interval) -> bool {
    !interval::clip(holds, stretch).is_empty()
        && interval::subtract(&[stretch], holds).iter().all(|gap| {
            let at_an_end = gap.start == stretch.start || gap.end == stretch.end;
            at_an_end && gap.duration() <= TOLERANCE
        })
}

/// How a stretch is labelled: split by the causes that cover it together, or whole.
enum Labelled<'a> {
    Split(Pieces),
    Whole(Interval, IdleCause<'a>),
}

/// The stretches with their labels, oldest first. `layers` are the usage holds, the pauses and
/// the waits for a release, in that order ([`causes::layered`]); a stretch that they cover
/// together is split where the cause changes, and any other is labelled by [`idle_cause`].
fn label_stretches(
    conn: &Connection,
    stretches: &[Interval],
    layers: [&Pieces; 3],
    found: &Milestone,
) -> Result<Vec<IdleStretch>> {
    let holds: Vec<Interval> = layers[0].iter().map(|(hold, _)| *hold).collect();
    let layers = layers.map(Vec::as_slice);
    let labelled: Vec<Labelled<'_>> = stretches
        .iter()
        .map(|stretch| {
            let pieces = causes::layered(*stretch, &layers);
            match causes::split(*stretch, &pieces) {
                Some(parts) => Labelled::Split(parts),
                None => Labelled::Whole(
                    *stretch,
                    idle_cause(*stretch, &holds, &found.broken, &found.attempts),
                ),
            }
        })
        .collect();
    let mut broken: Vec<&BrokenRun> = Vec::new();
    for labelled in &labelled {
        if let Labelled::Whole(_, IdleCause::Run(run)) = labelled {
            if !broken.iter().any(|seen| seen.id == run.id) {
                broken.push(run);
            }
        }
    }
    let steps = broken_steps(conn, &broken)?;
    let stretch = |span: Interval, label: String, item: Option<String>| IdleStretch {
        from: span.start.to_rfc3339(),
        to: span.end.to_rfc3339(),
        label,
        item,
    };
    let mut idle = Vec::with_capacity(labelled.len());
    for labelled in labelled {
        let (span, cause) = match labelled {
            Labelled::Split(parts) => {
                idle.extend(
                    parts
                        .into_iter()
                        .map(|(part, label)| stretch(part, label, None)),
                );
                continue;
            }
            Labelled::Whole(span, cause) => (span, cause),
        };
        let (label, item) = match cause {
            IdleCause::UsageLimit => (USAGE_LIMIT.to_string(), None),
            IdleCause::Run(run) => {
                let step = steps
                    .get(&run.id)
                    .map(|step| format!(" at {step}"))
                    .unwrap_or_default();
                let label = format!("after #{} {}{step}", run.ticket, run.status);
                (label, Some(run.ticket.clone()))
            }
            IdleCause::Attempt(attempt) => {
                let ended = match &attempt.why {
                    Some(why) => {
                        let why: Vec<&str> = why.split_whitespace().collect();
                        format!("failed: {}", why.join(" "))
                    }
                    None => "expired".to_string(),
                };
                let label = format!("#{} attempt {ended}", attempt.ticket);
                (label, Some(attempt.ticket.clone()))
            }
            IdleCause::Unknown => ("unknown".to_string(), None),
        };
        idle.push(stretch(span, label, item));
    }
    Ok(idle)
}

/// The step at which each of `runs` broke, by run ID: the deepest failed or stopped one, or, for
/// a cancelled run without one, the step that started last. A run with neither has none. One
/// query for each level of the failure chains, and one for the steps of the cancelled runs.
fn broken_steps(conn: &Connection, runs: &[&BrokenRun]) -> Result<HashMap<String, String>> {
    if runs.is_empty() {
        return Ok(HashMap::new());
    }
    let ids: Vec<String> = runs.iter().map(|run| run.id.clone()).collect();
    let mut found = run_failure_deepest_steps(conn, &ids)?;
    let cancelled: Vec<&str> = runs
        .iter()
        .filter(|run| run.status == WorkflowRunStatus::Cancelled && !found.contains_key(&run.id))
        .map(|run| run.id.as_str())
        .collect();
    if cancelled.is_empty() {
        return Ok(found);
    }
    let mut steps = get_steps_for_runs(conn, &cancelled)?;
    for id in cancelled {
        let last = steps
            .remove(id)
            .unwrap_or_default()
            .into_iter()
            .filter(|step| step.status != WorkflowStepStatus::Skipped)
            .filter_map(|step| {
                let started = WorkflowRun::parse_stored_time(step.started_at.as_deref()?)?;
                Some((started, step.position, step.step_name))
            })
            .max()
            .map(|(_, _, name)| name);
        if let Some(name) = last {
            found.insert(id.to_string(), name);
        }
    }
    Ok(found)
}

/// The tickets that set the end, first to last, as source IDs. From the ticket merged last, each
/// step back goes to the one of its blockers that merged last before it started. `blocks` has
/// `(blocker, blocked)` ticket IDs.
pub(super) fn chain(tickets: &[Ticket], blocks: &[(String, String)]) -> Vec<String> {
    let mut chain: Vec<&Ticket> = Vec::new();
    let mut next = tickets
        .iter()
        .filter(|t| t.merged.is_some())
        .max_by_key(|t| t.merged);
    while let Some(ticket) = next {
        chain.push(ticket);
        next = tickets
            .iter()
            .filter(|t| {
                blocks
                    .iter()
                    .any(|(from, to)| *from == t.id && *to == ticket.id)
            })
            .filter(|t| !chain.iter().any(|seen| seen.id == t.id))
            .filter(|t| t.merged.is_some() && ticket.started.is_some())
            .filter(|t| t.merged <= ticket.started)
            .max_by_key(|t| t.merged);
    }
    chain.iter().rev().map(|t| t.source_id.clone()).collect()
}

fn length(ms: i64) -> String {
    fmt_duration(ms / 1000)
}

/// `at` in local time, for a person; as it is when it can't be read.
fn local(at: &str) -> String {
    parse_time(at)
        .map(|t| {
            t.with_timezone(&chrono::Local)
                .format("%Y-%m-%d %H:%M")
                .to_string()
        })
        .unwrap_or_else(|| at.to_string())
}

/// The report as text: a one-line summary, then the waits, the stretches with nothing running,
/// the tickets and the chain that set the end. Times are local.
pub fn format_report(report: &QueueReport) -> String {
    let end = if report.tickets.iter().any(|t| t.merged_at.is_some()) {
        "from the first ticket queued to the last merge"
    } else {
        "since the first ticket was queued, nothing merged yet"
    };
    let idle_ms: i64 = report
        .idle
        .iter()
        .filter_map(|s| Some((parse_time(&s.to)? - parse_time(&s.from)?).num_milliseconds()))
        .sum();
    let mut lines = vec![format!(
        "{} {}: {} {end}; runs going {}, {} of it working; nothing running {}",
        report.repo,
        report.milestone,
        length(report.wall_ms),
        length(report.running_ms),
        length(report.active_ms),
        length(idle_ms),
    )];

    let waits = &report.waits_ms;
    let pool = match (waits.pool, report.pool_waits_recorded) {
        (Some(ms), _) => length(ms),
        (None, PoolWaitsRecorded::Some) => "not recorded for some runs".to_string(),
        (None, _) => "not recorded".to_string(),
    };
    lines.push(String::new());
    lines.push("Waits (they can overlap):".to_string());
    for (what, waited) in [
        ("person at a gate", length(waits.gate)),
        ("pool place", pool),
        ("outside source", length(waits.external)),
        ("usage limit", length(waits.usage)),
        ("stopped until resumed", length(waits.stopped)),
    ] {
        lines.push(format!("  {what:<22} {waited}"));
    }
    if let Some(pools) = report.pool_waits.as_ref().filter(|p| !p.is_empty()) {
        lines.push(String::new());
        lines.push("Pools (each ticket's own waits, added up):".to_string());
        for wait in pools {
            lines.push(format!(
                "  {:<22} {}, longest {}",
                wait.pool,
                length(wait.waited_ms),
                length(wait.longest_ms)
            ));
        }
    }

    if !report.idle.is_empty() {
        lines.push(String::new());
        lines.push("Nothing running:".to_string());
        for s in &report.idle {
            lines.push(format!(
                "  {} to {}  {}",
                local(&s.from),
                local(&s.to),
                s.label
            ));
        }
    }

    lines.push(String::new());
    lines.push(format!(
        "{:<10} {:<17} {:<17} {:<17} {}",
        "TICKET", "QUEUED", "STARTED", "MERGED", "WORKING"
    ));
    for t in &report.tickets {
        let ticket = format!("#{}", t.ticket);
        let time = |at: &Option<String>| at.as_deref().map_or_else(|| "-".to_string(), local);
        lines.push(format!(
            "{ticket:<10} {:<17} {:<17} {:<17} {}",
            time(&t.queued_at),
            time(&t.started_at),
            time(&t.merged_at),
            length(t.working_ms)
        ));
    }

    if !report.chain.is_empty() {
        let chain: Vec<String> = report.chain.iter().map(|t| format!("#{t}")).collect();
        lines.push(String::new());
        lines.push(format!("Set the end: {}", chain.join(" -> ")));
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod cause_tests;
