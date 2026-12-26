//! `GET /api/queue/trends`: how finished milestones compare (#4383). For each one, what its merged
//! tickets cost, where each ticket's time went and how long each step took; for each repo, which
//! steps failed on their own in the last 30 days. It only reads, but for the cache of the figures
//! of a finished milestone ([`cache`]).
//!
//! **The parts of a ticket's time** differ from the report's waits ([`super::report`]). The
//! report counts a wait only while nothing else of the milestone works, which says what held the
//! milestone up. Here each ticket is worked out on its own, over its own runs, so two tickets that
//! wait at the same time each count their wait in full. Within a ticket each moment counts once,
//! for the first [`Part`] that applies, in the order of [`Part::ALL`]. Time with no part isn't
//! counted, and neither are a usage-limit wait or the time a failed run lay stopped.
//!
//! The definitions are in docs/queue.md, "How long a milestone took".

use std::collections::{BTreeMap, HashMap, HashSet};

use chrono::{DateTime, Duration, Utc};
use runkon_flow::constants::{
    STEP_ROLE_FOREACH, STEP_ROLE_GATE, STEP_ROLE_LOOP, STEP_ROLE_WORKFLOW,
};
use runkon_flow::dsl::GateKind;
use runkon_flow::types::{RunSummary, WorkflowRunStep};
use runkon_pool::PoolKey;
use runkon_stats::{interval, HistorySource, Interval, StatsError, StatsOptions, WaitKind};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};

use super::cost::run_cost;
use super::report::{self, read_milestone_from, report_of, window, Milestone, PoolWaitsRecorded};
use super::store::{Row, Stores};
use super::QueueState;
use crate::config::Config;
use crate::error::{ConductorError, Result};
use crate::repo::{Repo, RepoManager};
use crate::workflow::manager::failure_chain::MAX_DEPTH;
use crate::workflow::manager::queries::get_workflow_run_unenriched;
use crate::workflow::run_stats::round_cost;
use crate::workflow::{
    failed_root_runs_since, get_last_failed_steps, is_workflow_call_step, WorkflowRun,
    WorkflowRunStep as FlowStep, WorkflowStepStatus,
};

pub(crate) mod cache;
pub mod steps;

pub use steps::Part;

/// The milestones listed for each repo when no `limit` is given.
pub const DEFAULT_LIMIT: usize = 6;
/// The most milestones a request may ask for, for each repo.
pub const MAX_LIMIT: usize = 50;
/// How far back the failures go.
pub const FAILURE_DAYS: i64 = 30;

/// The `step_error` runkon-flow gives a step that a cancel ended (`STEP_ERROR_CANCELLED` in
/// runkon-flow's `constants`, which isn't public). Such a step didn't fail on its own.
pub(crate) const STEP_ERROR_CANCELLED: &str = "cancelled";
/// The `result_text` runkon-flow gives a step that a shutdown of the executor ended
/// (`RESULT_EXECUTOR_SHUTDOWN` in runkon-flow's `constants`, which isn't public).
pub(crate) const RESULT_EXECUTOR_SHUTDOWN: &str = "executor shutdown requested";

/// How finished milestones compare, as `GET /api/queue/trends` returns it. An absent value is
/// `null`, never a missing key. Every length is in milliseconds, every cost in US dollars.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct QueueTrends {
    /// The repo asked for; without one, each registered repo with a finished milestone, by slug.
    pub repos: Vec<RepoTrends>,
}

/// The finished milestones of a repo and its steps that failed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct RepoTrends {
    /// The repo's slug.
    pub repo: String,
    /// Its finished milestones, by their last merge, newest first, at most `limit`.
    pub milestones: Vec<MilestoneTrends>,
    /// The steps that failed on their own in the last 30 days, most failures first.
    pub failures: Vec<StepFailures>,
}

/// A finished milestone: a `release/<milestone>` base with a ticket the queue merged, and no item
/// that is queued, running, merging or parked.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct MilestoneTrends {
    /// The milestone, whose tickets target `release/<milestone>`.
    pub milestone: String,
    /// When its first ticket was queued, or started when that is earlier (RFC 3339).
    pub first_queued_at: String,
    /// When the queue's last merge of its tickets ended (RFC 3339).
    pub last_merged_at: String,
    /// From the first ticket queued to the last one merged, as in the report.
    pub wall_ms: i64,
    /// Which of its runs had their pool waits recorded, as in the report.
    pub pool_waits_recorded: PoolWaitsRecorded,
    /// The tickets that set the end, first to last, as in the report.
    pub chain: Vec<String>,
    /// How many of its tickets the queue merged.
    pub merged_tickets: usize,
    /// The totals over its merged tickets. Totals, not averages.
    pub totals: MilestoneTotals,
    /// Its merged tickets, in queue order.
    pub tickets: Vec<TicketTrends>,
}

/// The totals over a milestone's merged tickets: the sums of each ticket's figures.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct MilestoneTotals {
    /// What the tickets' runs cost, their child runs included.
    pub cost_usd: f64,
    /// The time of the tickets by part.
    pub parts_ms: TimeParts,
    /// The time of each step, or group of steps, by name: for each ticket the time any of its
    /// rows worked, less its own pool waits, and then the sum over the tickets. Gates aren't
    /// steps here.
    pub steps_ms: BTreeMap<String, i64>,
}

/// A merged ticket of a milestone.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct TicketTrends {
    /// The ticket's number in its tracker.
    pub ticket: String,
    /// Its title; `null` when the ticket is no longer known.
    pub title: Option<String>,
    /// Its URL; `null` when the ticket is no longer known.
    pub url: Option<String>,
    /// What its runs cost, their child runs included.
    pub cost_usd: f64,
    /// Its top-level runs, oldest first: those the report counts for it, so a run that stopped or
    /// was replaced is among them.
    pub run_ids: Vec<String>,
    /// Its time by part.
    pub parts_ms: TimeParts,
}

/// A ticket's time by part. Each moment counts once, for the first of these that applies, in this
/// order. Time with none of them isn't counted, so they can add up to less than the time from
/// the ticket's start to its merge.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct TimeParts {
    /// An agent step works.
    pub agent: i64,
    /// A build, test or lint script of the pipeline works.
    pub tests: i64,
    /// A step waits for GitHub's checks, a gate that no person answers waits, or a recorded
    /// `external` wait.
    pub ci: i64,
    /// A recorded wait for a place in a pool, but for a usage limit.
    pub pool: i64,
    /// A gate waits for a person.
    pub person: i64,
    /// Any other script step works.
    pub other: i64,
}

impl TimeParts {
    fn get_mut(&mut self, part: Part) -> &mut i64 {
        match part {
            Part::Agent => &mut self.agent,
            Part::Tests => &mut self.tests,
            Part::Ci => &mut self.ci,
            Part::Pool => &mut self.pool,
            Part::Person => &mut self.person,
            Part::Other => &mut self.other,
        }
    }

    fn get(&self, part: Part) -> i64 {
        match part {
            Part::Agent => self.agent,
            Part::Tests => self.tests,
            Part::Ci => self.ci,
            Part::Pool => self.pool,
            Part::Person => self.person,
            Part::Other => self.other,
        }
    }

    fn add(&mut self, other: &TimeParts) {
        for part in Part::ALL {
            *self.get_mut(part) += other.get(part);
        }
    }
}

/// A step that failed on its own: the step at the end of a failure chain.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct StepFailures {
    /// The step's name.
    pub step: String,
    /// How many times it failed.
    pub count: usize,
    /// When it last failed: the end of the run (RFC 3339).
    pub last_at: String,
    /// The first line of its last error, without the `Script '…' exited with code N` line;
    /// `null` when none was recorded.
    pub last_error: Option<String>,
    /// Each failure, newest first.
    pub occurrences: Vec<FailureOccurrence>,
}

/// One failure of a step.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct FailureOccurrence {
    /// The top-level run that failed.
    pub run_id: String,
    /// The number of the run's ticket; `null` when it has none.
    pub ticket: Option<String>,
    /// When the run ended (RFC 3339).
    pub at: String,
}

#[cfg(test)]
thread_local! {
    /// How many milestones were worked out on this thread: each time their steps were read.
    pub(crate) static COMPUTED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The trends of the repo `repo` (a slug), or of every registered repo with a finished milestone,
/// as of `now`: at most `limit` milestones for each, newest last merge first. Reads the database,
/// and writes only the figures of a milestone it had to work out ([`cache`]).
pub fn queue_trends(
    conn: &Connection,
    config: &Config,
    repo: Option<&str>,
    limit: usize,
    now: DateTime<Utc>,
) -> Result<QueueTrends> {
    if !(1..=MAX_LIMIT).contains(&limit) {
        return Err(ConductorError::InvalidInput(format!(
            "limit must be from 1 to {MAX_LIMIT}, not {limit}"
        )));
    }
    let named = repo
        .map(|slug| super::find_repo(conn, config, slug))
        .transpose()?;
    let stores = Stores::on(conn)?;
    let rows = stores.rows(conn)?;
    let groups = finished_groups(&rows);
    let repos: Vec<Repo> = match named.clone() {
        Some(repo) => vec![repo],
        None => RepoManager::new(conn, config)
            .list()?
            .into_iter()
            .filter(|r| groups.keys().any(|(id, _)| *id == r.id))
            .collect(),
    };

    let mut out = Vec::new();
    for repo in repos {
        // Order by the last merge from one query over the merge runs, so that only the milestones
        // listed are read in full.
        let mut found = Vec::new();
        for ((_, base), group) in groups.iter().filter(|((id, _), _)| *id == repo.id) {
            // The item says it merged, but its merge run may be gone.
            let Some(last) = merge_ends(conn, &group.merge_runs)?.into_iter().max() else {
                continue;
            };
            found.push((last, base.as_str(), group));
        }
        found.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(b.1)));
        found.truncate(limit);
        let milestones = found
            .into_iter()
            .map(|(_, base, group)| {
                let milestone = read_milestone_from(conn, &rows, &repo.id, base)?;
                milestone_trends(conn, &stores, &repo, base, group, &milestone, now)
            })
            .collect::<Result<Vec<_>>>()?;
        if named.is_none() && milestones.is_empty() {
            continue;
        }
        out.push(RepoTrends {
            failures: failures(conn, &repo.id, now)?,
            repo: repo.slug,
            milestones,
        });
    }
    Ok(QueueTrends { repos: out })
}

/// What the items of a finished milestone say about it.
#[derive(Debug, Default)]
struct Group {
    /// The title and URL of each ticket, by ticket ID.
    tickets: HashMap<String, (String, String)>,
    /// What the cache's fingerprint is made of, for each item: its ID, state, last change and
    /// runs.
    items: Vec<cache::ItemKey>,
    /// The merge runs of its merged items.
    merge_runs: Vec<String>,
}

/// The finished milestones, by repo ID and base: a `release/<milestone>` base with at least one
/// `merged` item, and none that is queued, running, merging or parked.
fn finished_groups(rows: &[Row]) -> BTreeMap<(String, String), Group> {
    let mut groups: BTreeMap<(String, String), (Group, bool, bool)> = BTreeMap::new();
    for row in rows {
        let item = &row.view;
        if milestone_of(&item.base_branch).is_none() {
            continue;
        }
        let key = (item.repo_id.clone(), item.base_branch.clone());
        let (group, merged, unfinished) = groups.entry(key).or_default();
        *merged |= item.state == QueueState::Merged;
        if item.state == QueueState::Merged {
            group.merge_runs.extend(item.merge_run_id.clone());
        }
        *unfinished |= item.state.is_left_to_run() || item.state == QueueState::Parked;
        group.tickets.insert(
            item.ticket_id.clone(),
            (item.ticket_title.clone(), item.ticket_url.clone()),
        );
        group.items.push(cache::ItemKey {
            id: item.id.clone(),
            state: item.state.to_string(),
            updated_at: item.updated_at.clone(),
            runs: item.run_ids(),
        });
    }
    groups
        .into_iter()
        .filter(|(_, (_, merged, unfinished))| *merged && !*unfinished)
        .map(|(key, (group, _, _))| (key, group))
        .collect()
}

/// When each of the completed merge runs `ids` ended.
fn merge_ends(conn: &Connection, ids: &[String]) -> Result<Vec<DateTime<Utc>>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let json =
        serde_json::to_string(ids).map_err(|e| ConductorError::InvalidInput(e.to_string()))?;
    let mut stmt = conn.prepare(
        "SELECT ended_at FROM workflow_runs \
         WHERE id IN (SELECT value FROM json_each(?1)) \
           AND status = 'completed' AND ended_at IS NOT NULL",
    )?;
    let ends = stmt
        .query_map([json], |row| row.get::<_, String>(0))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(ends.iter().filter_map(|at| parse_time(at)).collect())
}

/// The milestone of the base `base`: what follows `release/`, when anything does.
fn milestone_of(base: &str) -> Option<&str> {
    crate::github::normalize_milestone(base.strip_prefix("release/"))
}

/// The figures of a finished milestone: from the cache when its fingerprint is the same, else
/// worked out and kept.
#[allow(clippy::too_many_arguments)]
fn milestone_trends(
    conn: &Connection,
    stores: &Stores<'_>,
    repo: &Repo,
    base: &str,
    group: &Group,
    found: &Milestone,
    now: DateTime<Utc>,
) -> Result<MilestoneTrends> {
    let milestone = milestone_of(base).unwrap_or(base);
    let fingerprint = cache::fingerprint(&group.items, &found.root_runs);
    if let Some(kept) = cache::read(conn, &repo.id, milestone, &fingerprint)? {
        return Ok(kept);
    }
    let figures = compute(conn, stores, repo, milestone, group, found, now)?;
    if let Err(e) = cache::write(conn, &repo.id, milestone, &fingerprint, &figures, now) {
        tracing::warn!(
            repo = %repo.slug,
            milestone,
            "the trends of the milestone weren't kept, so they are worked out again next time: {e}"
        );
    }
    Ok(figures)
}

/// Work out the figures of a finished milestone.
#[allow(clippy::too_many_arguments)]
fn compute(
    conn: &Connection,
    stores: &Stores<'_>,
    repo: &Repo,
    milestone: &str,
    group: &Group,
    found: &Milestone,
    now: DateTime<Utc>,
) -> Result<MilestoneTrends> {
    #[cfg(test)]
    COMPUTED.with(|c| c.set(c.get() + 1));

    let report = report_of(conn, stores, repo, milestone, found, now)?.ok_or_else(|| {
        ConductorError::InvalidInput(report::nothing_to_report(&repo.slug, milestone))
    })?;
    let history = report::history(stores)?;

    let mut totals = MilestoneTotals {
        cost_usd: 0.0,
        parts_ms: TimeParts::default(),
        steps_ms: BTreeMap::new(),
    };
    let mut tickets = Vec::new();
    for ticket in found.tickets.iter().filter(|t| t.merged.is_some()) {
        let times = ticket_times(&history, &ticket.runs, now)?;
        let mut cost = 0.0;
        for run in &ticket.runs {
            cost += run_cost(conn, run)?;
        }
        let cost = round_cost(cost);
        totals.cost_usd += cost;
        totals.parts_ms.add(&times.parts);
        for (step, ms) in times.steps {
            *totals.steps_ms.entry(step).or_default() += ms;
        }
        let known = group.tickets.get(&ticket.id);
        tickets.push(TicketTrends {
            ticket: ticket.source_id.clone(),
            title: known.map(|(title, _)| title.clone()),
            url: known.map(|(_, url)| url.clone()),
            cost_usd: cost,
            run_ids: ticket.runs.clone(),
            parts_ms: times.parts,
        });
    }
    totals.cost_usd = round_cost(totals.cost_usd);

    let span = window(&found.tickets, now);
    let last = found.tickets.iter().filter_map(|t| t.merged).max();
    Ok(MilestoneTrends {
        milestone: milestone.to_string(),
        first_queued_at: span.map(|s| s.start.to_rfc3339()).unwrap_or_default(),
        last_merged_at: last.map(|at| at.to_rfc3339()).unwrap_or_default(),
        wall_ms: report.wall_ms,
        pool_waits_recorded: report.pool_waits_recorded,
        chain: report.chain,
        merged_tickets: tickets.len(),
        totals,
        tickets,
    })
}

/// A ticket's time by part, and the time of each of its steps.
#[derive(Debug, Default)]
struct TicketTimes {
    parts: TimeParts,
    steps: BTreeMap<String, i64>,
}

/// The time of the runs `roots` and their descendants, by part and by step.
fn ticket_times(
    history: &dyn HistorySource,
    roots: &[String],
    now: DateTime<Utc>,
) -> Result<TicketTimes> {
    let runs = run_tree(history, roots)?;
    let ids: Vec<String> = runs.iter().map(|r| r.id.clone()).collect();
    let steps = history.steps_of(&ids)?;
    let waits = history.waits(&ids)?;
    let ends: HashMap<&str, DateTime<Utc>> = runs
        .iter()
        .map(|r| (r.id.as_str(), run_end(r, now)))
        .collect();
    let end_of = |run_id: &str| ends.get(run_id).copied().unwrap_or(now);
    let span_of = |wait: &runkon_stats::WaitRecord| {
        Interval::new(
            wait.started_at,
            wait.ended_at.unwrap_or_else(|| end_of(&wait.run_id)),
        )
    };

    let mut raw: BTreeMap<Part, Vec<Interval>> = BTreeMap::new();
    // The pool waits of each run, with the row each belongs to (none for the run's own place).
    let mut pool_waits: HashMap<&str, Vec<(Option<&str>, Interval)>> = HashMap::new();
    let mut usage: Vec<Interval> = Vec::new();
    let mut hulls: BTreeMap<&str, Interval> = BTreeMap::new();
    for wait in &waits {
        let span = span_of(wait);
        if span.is_empty() {
            continue;
        }
        match wait.kind {
            WaitKind::Pool => {
                raw.entry(Part::Pool).or_default().push(span);
                pool_waits
                    .entry(wait.run_id.as_str())
                    .or_default()
                    .push((wait.step_id.as_deref(), span));
                hulls
                    .entry(wait.detail.as_str())
                    .and_modify(|h| {
                        *h = Interval::new(h.start.min(span.start), h.end.max(span.end));
                    })
                    .or_insert(span);
            }
            WaitKind::External => raw.entry(Part::Ci).or_default().push(span),
            WaitKind::PersonGate => raw.entry(Part::Person).or_default().push(span),
            WaitKind::UsageHold => usage.push(span),
            _ => {}
        }
    }
    // The part of a pool wait while the pool was held for a usage limit is no part.
    if history.records_usage_holds() {
        for (pool, hull) in &hulls {
            let holds = history.usage_holds(&PoolKey::new(pool.to_string()), *hull)?;
            for wait in waits
                .iter()
                .filter(|w| w.kind == WaitKind::Pool && w.detail == *pool)
            {
                usage.extend(interval::clip(&holds, span_of(wait)));
            }
        }
    }
    if let Some(pool) = raw.get_mut(&Part::Pool) {
        *pool = interval::subtract(pool, &usage);
    }

    let mut by_step: BTreeMap<String, Vec<Interval>> = BTreeMap::new();
    for run in &runs {
        let end = end_of(&run.id);
        let own_waits = pool_waits.get(run.id.as_str());
        for row in steps.get(&run.id).into_iter().flatten() {
            if row.status == WorkflowStepStatus::Skipped {
                continue;
            }
            let Some(span) = row_span(row, end) else {
                continue;
            };
            if is_gate(row) {
                let person = row
                    .gate_type
                    .as_deref()
                    .is_none_or(|t| GateKind::parse(t).waits_on_person());
                let part = if person { Part::Person } else { Part::Ci };
                raw.entry(part).or_default().push(span);
                continue;
            }
            if is_container(row) {
                continue;
            }
            // A step's time in its own pool wait, or in its run's wait for a place, is `pool`.
            let own: Vec<Interval> = own_waits
                .into_iter()
                .flatten()
                .filter(|(step, _)| step.is_none_or(|id| id == row.id))
                .map(|(_, span)| *span)
                .collect();
            let worked = interval::subtract(&[span], &own);
            raw.entry(steps::class(&row.step_name, &row.role))
                .or_default()
                .extend(worked.iter().copied());
            by_step
                .entry(steps::group(&row.step_name).to_string())
                .or_default()
                .extend(worked);
        }
    }

    let mut parts = TimeParts::default();
    let mut counted: Vec<Interval> = Vec::new();
    for part in Part::ALL {
        let spans = interval::union(raw.remove(&part).unwrap_or_default());
        *parts.get_mut(part) = millis(interval::total(&interval::subtract(&spans, &counted)));
        counted = interval::union(counted.into_iter().chain(spans));
    }
    let steps = by_step
        .into_iter()
        .map(|(step, spans)| (step, millis(interval::total(&spans))))
        .collect();
    Ok(TicketTimes { parts, steps })
}

/// The runs `roots` and their descendants, read one level at a time, with the bounds of
/// [`StatsOptions`]: more runs than `max_set_runs` is refused, as the report does, never cut short.
fn run_tree(history: &dyn HistorySource, roots: &[String]) -> Result<Vec<RunSummary>> {
    let opts = StatsOptions::default();
    let mut found = history.runs(roots)?;
    let mut seen: HashSet<String> = HashSet::new();
    let mut runs: Vec<RunSummary> = roots
        .iter()
        .filter(|id| seen.insert((*id).clone()))
        .filter_map(|id| found.remove(id))
        .collect();
    let too_many = |runs: usize| -> ConductorError {
        StatsError::TooManyRuns {
            roots: roots.len(),
            runs,
            limit: opts.max_set_runs,
        }
        .into()
    };
    if runs.len() > opts.max_set_runs {
        return Err(too_many(runs.len()));
    }
    let mut level: Vec<String> = runs.iter().map(|r| r.id.clone()).collect();
    let mut depth = 0;
    while !level.is_empty() && depth < opts.max_depth {
        let mut children = history.children_of(&level)?;
        let mut next = Vec::new();
        for parent in &level {
            for child in children.remove(parent).unwrap_or_default() {
                if !seen.insert(child.id.clone()) {
                    continue;
                }
                next.push(child.id.clone());
                runs.push(child);
                if runs.len() > opts.max_set_runs {
                    return Err(too_many(runs.len()));
                }
            }
        }
        level = next;
        depth += 1;
    }
    Ok(runs)
}

/// Whether a row is a gate: it has a gate type, or the gate role.
fn is_gate(row: &WorkflowRunStep) -> bool {
    row.gate_type.is_some() || row.role == STEP_ROLE_GATE
}

/// Whether a row only holds other rows or runs: a `call workflow`, `foreach` or loop step. Their
/// children count, and they don't.
fn is_container(row: &WorkflowRunStep) -> bool {
    [STEP_ROLE_WORKFLOW, STEP_ROLE_FOREACH, STEP_ROLE_LOOP].contains(&row.role.as_str())
}

fn parse_time(at: &str) -> Option<DateTime<Utc>> {
    WorkflowRun::parse_stored_time(at)
}

/// When a run ended, or `now` while it lasts.
fn run_end(run: &RunSummary, now: DateTime<Utc>) -> DateTime<Utc> {
    run.ended_at.as_deref().and_then(parse_time).unwrap_or(now)
}

/// A row's span: its start until it ended, or until `end` (its run's end) while open. `None` for a
/// row that never started.
fn row_span(row: &WorkflowRunStep, end: DateTime<Utc>) -> Option<Interval> {
    let start = parse_time(row.started_at.as_deref()?)?;
    let row_end = row.ended_at.as_deref().and_then(parse_time).unwrap_or(end);
    Some(Interval::new(start, row_end))
}

fn millis(d: Duration) -> i64 {
    d.num_milliseconds().max(0)
}

/// The steps of the repo `repo_id` that failed on their own in the [`FAILURE_DAYS`] before `now`:
/// for each failed top-level run, the step at the end of its failure chain. Dry runs are left out,
/// and so are a step that a cancel or a shutdown ended and a run with no failed step. Most
/// failures first, then the newest.
fn failures(conn: &Connection, repo_id: &str, now: DateTime<Utc>) -> Result<Vec<StepFailures>> {
    let since = (now - Duration::days(FAILURE_DAYS)).to_rfc3339();
    let mut by_step: Vec<StepFailures> = Vec::new();
    let runs = failed_root_runs_since(conn, repo_id, &since)?;
    let ids: Vec<String> = runs.iter().map(|r| r.id.clone()).collect();
    let mut leaves = failure_leaves(conn, &ids)?;
    for run in runs {
        let Some(row) = leaves.remove(&run.id) else {
            continue;
        };
        if row.status != WorkflowStepStatus::Failed || ended_from_outside(&row) {
            continue;
        }
        let at = parse_time(&run.ended_at).map_or(run.ended_at.clone(), |at| at.to_rfc3339());
        let occurrence = FailureOccurrence {
            run_id: run.id,
            ticket: run.ticket,
            at: at.clone(),
        };
        // The runs come newest first, so the first of a step is its last failure.
        match by_step.iter_mut().find(|f| f.step == row.step_name) {
            Some(failures) => {
                failures.count += 1;
                failures.occurrences.push(occurrence);
            }
            None => by_step.push(StepFailures {
                step: row.step_name.clone(),
                count: 1,
                last_at: at,
                last_error: error_line(row.step_error.as_deref(), row.result_text.as_deref()),
                occurrences: vec![occurrence],
            }),
        }
    }
    by_step.sort_by(|a, b| {
        b.count
            .cmp(&a.count)
            .then_with(|| b.last_at.cmp(&a.last_at))
            .then_with(|| a.step.cmp(&b.step))
    });
    Ok(by_step)
}

/// The step at the end of the failure chain of each of the runs `roots`, by run ID: the last failed
/// step of the run, then of the child run of a failed `call workflow` step, and so on. One query
/// for each level of the chains, not for each run. A run whose chain ends in a run that ended
/// without a failed step, with an error of its own, has none.
fn failure_leaves(conn: &Connection, roots: &[String]) -> Result<HashMap<String, FlowStep>> {
    struct Walk {
        at: String,
        seen: HashSet<String>,
        leaf: Option<FlowStep>,
    }
    let mut walks: BTreeMap<&str, Walk> = roots
        .iter()
        .map(|id| {
            let walk = Walk {
                at: id.clone(),
                seen: HashSet::new(),
                leaf: None,
            };
            (id.as_str(), walk)
        })
        .collect();
    let mut done: HashMap<String, FlowStep> = HashMap::new();
    let mut open: Vec<&str> = walks.keys().copied().collect();
    for _ in 0..MAX_DEPTH {
        if open.is_empty() {
            break;
        }
        let at: Vec<String> = open.iter().map(|id| walks[id].at.clone()).collect();
        let steps = get_last_failed_steps(conn, &at)?;
        let mut next = Vec::new();
        for root in open {
            let Some(walk) = walks.get_mut(root) else {
                continue;
            };
            if !walk.seen.insert(walk.at.clone()) {
                continue;
            }
            match steps.get(&walk.at) {
                Some(step) => {
                    walk.leaf = Some(step.clone());
                    let child = Some(step).filter(|s| is_workflow_call_step(s));
                    if let Some(child) = child.and_then(|s| s.child_run_id.clone()) {
                        walk.at = child;
                        next.push(root);
                    }
                }
                None => {
                    // A run that ended without a failed step has no link of its own unless it
                    // recorded an error: the step above it is the end then.
                    let run = get_workflow_run_unenriched(conn, &walk.at)?;
                    let says_why = run.is_some_and(|r| {
                        [r.error.as_deref(), r.result_summary.as_deref()]
                            .into_iter()
                            .flatten()
                            .any(|t| !t.trim().is_empty())
                    });
                    if says_why {
                        walk.leaf = None;
                    }
                }
            }
        }
        open = next;
    }
    for (root, walk) in walks {
        if let Some(leaf) = walk.leaf {
            done.insert(root.to_string(), leaf);
        }
    }
    Ok(done)
}

/// Whether a cancel or a shutdown of the executor ended the row, rather than its own failure.
fn ended_from_outside(row: &WorkflowRunStep) -> bool {
    [row.step_error.as_deref(), row.result_text.as_deref()]
        .into_iter()
        .flatten()
        .map(str::trim)
        .any(|text| text == STEP_ERROR_CANCELLED || text == RESULT_EXECUTOR_SHUTDOWN)
}

/// The first line of a row's error (`step_error`, else `result_text`), but for a first line
/// `Script '…' exited with code N`, which only says that a script failed. That line itself when
/// nothing follows it; `None` when no error was recorded.
fn error_line(step_error: Option<&str>, result_text: Option<&str>) -> Option<String> {
    let text = [step_error, result_text]
        .into_iter()
        .flatten()
        .find(|text| !text.trim().is_empty())?;
    let mut lines = text.lines().map(str::trim).filter(|l| !l.is_empty());
    let first = lines.next()?;
    if is_script_exit(first) {
        return Some(lines.next().unwrap_or(first).to_string());
    }
    Some(first.to_string())
}

/// Whether `line` is runkon-flow's `Script '<name>' exited with code <n>`.
fn is_script_exit(line: &str) -> bool {
    let Some(rest) = line.strip_prefix("Script '") else {
        return false;
    };
    let Some((_, code)) = rest.rsplit_once("' exited with code ") else {
        return false;
    };
    let code = code.strip_prefix('-').unwrap_or(code);
    !code.is_empty() && code.bytes().all(|b| b.is_ascii_digit())
}

#[cfg(test)]
mod tests;
