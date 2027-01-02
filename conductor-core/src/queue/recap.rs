//! `queue recap`: what happened since a time (#4004). What merged and what it cost, what waits
//! for a person now, what agents did, the other events the database keeps, and the cost and run
//! time of the window.
//!
//! It reads only stored rows: no `gh`, no git. `conductor queue recap --json`,
//! `conductor_queue_recap` and `GET /api/queue/recap` all return [`QueueRecap`]. Which events are
//! shown, and which have no stored source, is in docs/queue.md, "What happened since".

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Duration, Utc};
use runkon_flow::types::RunSummary;
use runkon_pool::PoolKey;
use runkon_queue::{AttemptEnd, RunnerStore};
use runkon_stats::{interval, run_set_times_of, HistorySource, Interval, StatsOptions};
use rusqlite::{named_params, Connection};
use serde::Serialize;

use super::actor::{
    actions_between, answerer_with_key, recorded_since, Actor, QueueActionKind, RecordedKey,
    StoredAction,
};
use super::cost::run_costs;
use super::readiness::{items_facts, GateLookup, ItemFacts};
use super::report::history;
use super::runkon::item::AGENT_POOL;
use super::store::{Row, Stores};
use super::wait::QueueWaitCause;
use super::{find_repo, park_kind_at, ParkKind, QueueItem, QueueState};
use crate::config::Config;
use crate::db::query_collect;
use crate::error::{ConductorError, Result};
use crate::usage::parse_time;
use crate::usage::rate::{cost_between, load_repo_run_costs};

/// The window when `--since` isn't given.
pub const DEFAULT_SINCE: &str = "12h";

/// The forms `--since` takes, for the refusal of another one.
const SINCE_FORMS: &str =
    "give a duration in m, h or d (such as 8h) or an RFC 3339 time (such as 2026-12-24T22:00:00Z)";

/// What happened in the queue from `since` to `until`, as `conductor queue recap --json`,
/// `conductor_queue_recap` and `GET /api/queue/recap` return it. An absent value is `null`, never
/// a missing key. Times are RFC 3339, costs US dollars and lengths milliseconds.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct QueueRecap {
    /// The start of the window.
    pub since: String,
    /// Its end: when the recap was made.
    pub until: String,
    /// The repo's slug, when the recap is of one repo; `null` for every repo.
    pub repo: Option<String>,
    /// The items whose merge ended in the window, oldest first.
    pub merged: Vec<RecapMerge>,
    /// The items that need a person now, by the rule `queue wait` uses for a gate or a parked
    /// item, oldest request first. Not windowed: it is what waits at `until`.
    pub waiting: Vec<RecapWaiting>,
    /// What agents did in the window, oldest first: gate answers, `queue approve`, retries,
    /// fixing marks and rechecks.
    pub agent_actions: Vec<RecapAction>,
    /// Gate answers in the window from before conductor recorded who answered (migration 116),
    /// oldest first. Who answered isn't known: the login a row has doesn't say whether an agent
    /// used it.
    pub not_recorded: Vec<RecapAction>,
    /// The other events the database keeps, oldest first.
    pub events: Vec<RecapEvent>,
    pub totals: RecapTotals,
}

/// An item that merged in the window, with what its runs cost (their child runs included).
#[derive(Debug, Clone, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct RecapMerge {
    pub item_id: String,
    pub repo: String,
    /// The ticket's number in its tracker.
    pub ticket: String,
    pub title: String,
    pub pr_number: Option<i64>,
    /// When the queue's merge run ended; the item's last change when it has no merge run.
    pub merged_at: String,
    /// The ticket run's cost; `null` without one.
    pub ticket_run_cost_usd: Option<f64>,
    /// The `prepare-merge` run's cost; `null` without one.
    pub prepare_run_cost_usd: Option<f64>,
    /// The merge run's cost; `null` without one.
    pub merge_run_cost_usd: Option<f64>,
    /// The three together.
    pub cost_usd: f64,
}

/// What a waiting item needs a person for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum WaitingKind {
    /// A gate of its runs waits for an answer.
    Gate,
    /// It failed.
    Failed,
    /// Its PR needs a sign-off (`queue approve`).
    SignOff,
    /// Its run found the ticket already fixed.
    AlreadyFixed,
    /// Its check found the ticket not ready.
    NotReady,
}

/// An item that needs a person now.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct RecapWaiting {
    pub item_id: String,
    pub repo: String,
    pub ticket: String,
    pub title: String,
    pub kind: WaitingKind,
    /// One line saying what the person is asked to do.
    pub reason: String,
    /// The gate's step name, or why the item is parked; `null` when there is neither.
    pub detail: Option<String>,
    /// When the wait began.
    pub since: String,
}

/// Who took a listed action.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum RecapActor {
    Agent,
    /// From before conductor recorded who acted.
    NotRecorded,
}

/// An action in the window.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct RecapAction {
    pub at: String,
    pub kind: QueueActionKind,
    pub actor: RecapActor,
    /// The repo's slug; `null` when it isn't known.
    pub repo: Option<String>,
    /// The ticket of the queue item; `null` for a gate of a run that isn't an item's.
    pub ticket: Option<String>,
    pub item_id: Option<String>,
    /// For a gate answer: the run that holds the gate, and the gate's step name.
    pub run_id: Option<String>,
    pub step_name: Option<String>,
    /// What the action was within its kind: a retry's action, an approval's outcome
    /// (`sign_off`, `start_anyway`, `pass_over`) or a recheck's result.
    pub detail: Option<String>,
    /// The gate's feedback or the fixing note; `null` when none was given.
    pub note: Option<String>,
    /// The server key the action was taken with (#4536), as it was named then. Left out for an
    /// action without one, so such a row reads as before.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "openapi", schema(nullable = false))]
    pub key: Option<RecordedKey>,
}

/// What kind of event a [`RecapEvent`] is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum RecapEventKind {
    /// An item was added to the queue.
    Added,
    /// The queue runner started. Only its latest start is stored.
    RunnerStarted,
    /// The runner held the agent pool for a usage limit.
    UsageHold,
    /// A start of an item failed, and the item has since gone on: it is no longer parked.
    FailureFixed,
}

/// One of the other events.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct RecapEvent {
    pub at: String,
    pub kind: RecapEventKind,
    pub repo: Option<String>,
    pub ticket: Option<String>,
    /// A usage hold's reason and end, or a failure's reason.
    pub detail: Option<String>,
}

/// The window's totals.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct RecapTotals {
    /// The cost agent runs recorded in the window, each spread over its run time, as the usage
    /// rate counts it. Of the repo's agent runs with `--repo`.
    pub cost_usd: f64,
    /// The time any of the queue items' runs was going within the window; runs that overlap
    /// count once.
    pub run_ms: i64,
    /// How many items merged in the window.
    pub merged: usize,
}

/// The start of the window `value` gives at `now`: a duration back (`30m`, `8h`, `2d`), or an
/// RFC 3339 time. [`DEFAULT_SINCE`] when `value` is `None` or blank. A time after `now`, or a
/// value that can't be read, is refused.
pub fn parse_recap_since(value: Option<&str>, now: DateTime<Utc>) -> Result<DateTime<Utc>> {
    let value = value
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .unwrap_or(DEFAULT_SINCE);
    let refused =
        |why: &str| ConductorError::InvalidInput(format!("--since `{value}` {why}: {SINCE_FORMS}"));
    if let Some(at) = parse_time(value) {
        if at > now {
            return Err(refused("is in the future"));
        }
        return Ok(at);
    }
    let secs = match value.strip_suffix('d') {
        Some(days) => days
            .parse::<i64>()
            .ok()
            .and_then(|d| d.checked_mul(24 * 3600)),
        None if value.ends_with('m') || value.ends_with('h') => {
            crate::workflow::helpers::parse_gate_timeout_secs(value)
        }
        None => None,
    };
    match secs {
        Some(secs) if secs > 0 => Duration::try_seconds(secs)
            .and_then(|back| now.checked_sub_signed(back))
            .ok_or_else(|| refused("reaches too far back")),
        Some(_) => Err(refused("is not a length")),
        None => Err(refused("can't be read")),
    }
}

/// What happened from `since` to `now`, of the repo `repo_slug` when one is given, else of every
/// repo. Reads only the database.
pub fn queue_recap(
    conn: &Connection,
    config: &Config,
    since: DateTime<Utc>,
    repo_slug: Option<&str>,
    now: DateTime<Utc>,
) -> Result<QueueRecap> {
    let reading = Reading {
        merged: merged_items,
        roots: crate::waits::root_run_ids,
        waiting: waiting_items,
    };
    recap_with(conn, config, since, repo_slug, now, reading)
}

/// The items of the rows whose merge ended in the window (the times the function takes), oldest
/// first.
type ReadMerged =
    fn(&Connection, &[Row], &dyn Fn(DateTime<Utc>) -> bool) -> Result<Vec<RecapMerge>>;

/// The root run of each run ID, by run ID.
type ReadRoots = fn(&Connection, &[String]) -> Result<HashMap<String, String>>;

/// The open items of the rows that need a person at the time given, oldest request first.
type ReadWaiting = fn(&Connection, &[Row], DateTime<Utc>) -> Result<Vec<RecapWaiting>>;

/// How [`recap_with`] reads the merged items, the roots of the gate answers' runs and the items
/// that wait for a person.
struct Reading {
    merged: ReadMerged,
    roots: ReadRoots,
    waiting: ReadWaiting,
}

/// [`queue_recap`], with the merged items and the gate answers' roots read as `reading` says.
fn recap_with(
    conn: &Connection,
    config: &Config,
    since: DateTime<Utc>,
    repo_slug: Option<&str>,
    now: DateTime<Utc>,
    reading: Reading,
) -> Result<QueueRecap> {
    let repo = repo_slug
        .map(str::trim)
        .filter(|slug| !slug.is_empty())
        .map(|slug| find_repo(conn, config, slug))
        .transpose()?;
    let repo_id = repo.as_ref().map(|r| r.id.as_str());
    let window = Interval::new(since, now);
    let in_window = |at: DateTime<Utc>| at >= since && at <= now;
    let slugs = repo_slugs(conn)?;

    let stores = Stores::on(conn)?;
    let rows: Vec<Row> = stores
        .rows(conn)?
        .into_iter()
        .filter(|row| repo_id.is_none_or(|id| row.view.repo_id == id))
        .collect();

    let merged = (reading.merged)(conn, &rows, &in_window)?;
    let waiting = (reading.waiting)(conn, &rows, now)?;
    let (agent_actions, recorded) = agent_actions(conn, since, now, repo_id, &slugs)?;
    let not_recorded = not_recorded(
        conn,
        since,
        now,
        repo_id,
        &rows,
        &recorded,
        &slugs,
        reading.roots,
    )?;
    let events = events(&stores, &rows, window, in_window)?;

    let run_ms = run_time(&history(&stores)?, &rows, window, now)?;
    let costs = load_repo_run_costs(conn, since, repo_id)?;
    let totals = RecapTotals {
        cost_usd: round_cents(cost_between(&costs, since, now)),
        run_ms,
        merged: merged.len(),
    };
    Ok(QueueRecap {
        since: since.to_rfc3339(),
        until: now.to_rfc3339(),
        repo: repo.map(|r| r.slug),
        merged,
        waiting,
        agent_actions,
        not_recorded,
        events,
        totals,
    })
}

/// A cost to a hundredth of a cent, so that sums of floats compare.
fn round_cents(usd: f64) -> f64 {
    (usd * 10_000.0).round() / 10_000.0
}

/// The slug of each repo, by its ID.
fn repo_slugs(conn: &Connection) -> Result<HashMap<String, String>> {
    let pairs: Vec<(String, String)> =
        query_collect(conn, "SELECT id, slug FROM repos", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })?;
    Ok(pairs.into_iter().collect())
}

/// The items of `rows` whose merge ended in the window, oldest first. The ends of the merge runs
/// are read with one query, and the costs of the window's items' runs with another.
fn merged_items(
    conn: &Connection,
    rows: &[Row],
    in_window: &dyn Fn(DateTime<Utc>) -> bool,
) -> Result<Vec<RecapMerge>> {
    let items: Vec<&QueueItem> = rows
        .iter()
        .map(|row| &row.view)
        .filter(|item| item.state == QueueState::Merged)
        .collect();
    let merge_runs: Vec<String> = items
        .iter()
        .filter_map(|item| item.merge_run_id.clone())
        .collect();
    let ends = merge_run_ends(conn, &merge_runs)?;
    let mut kept: Vec<(DateTime<Utc>, &QueueItem)> = Vec::new();
    for item in items {
        let Some(at) = merged_at(item, &ends) else {
            continue; // logged by `merged_at`
        };
        if in_window(at) {
            kept.push((at, item));
        }
    }
    let runs: Vec<String> = kept
        .iter()
        .flat_map(|(_, item)| {
            [
                item.workflow_run_id.clone(),
                item.prepare_run_id.clone(),
                item.merge_run_id.clone(),
            ]
        })
        .flatten()
        .collect();
    let costs = run_costs(conn, &runs)?;
    let mut merged: Vec<(DateTime<Utc>, RecapMerge)> = kept
        .into_iter()
        .map(|(at, item)| {
            let cost = |run: &Option<String>| {
                run.as_deref()
                    .map(|id| costs.get(id).copied().unwrap_or(0.0))
            };
            let costs = [
                cost(&item.workflow_run_id),
                cost(&item.prepare_run_id),
                cost(&item.merge_run_id),
            ];
            (at, recap_merge(item, at, costs))
        })
        .collect();
    merged.sort_by(|a, b| (a.0, &a.1.item_id).cmp(&(b.0, &b.1.item_id)));
    Ok(merged.into_iter().map(|(_, m)| m).collect())
}

/// The recap entry of the merged `item`, merged at `at`, from the costs of its ticket, prepare
/// and merge runs (`None` for a run it doesn't have).
fn recap_merge(item: &QueueItem, at: DateTime<Utc>, costs: [Option<f64>; 3]) -> RecapMerge {
    let [ticket_run, prepare_run, merge_run] = costs;
    let total = crate::workflow::run_stats::round_cost(costs.into_iter().flatten().sum());
    RecapMerge {
        item_id: item.id.clone(),
        repo: item.repo_slug.clone(),
        ticket: item.ticket_source_id.clone(),
        title: item.ticket_title.clone(),
        pr_number: item.pr_number,
        merged_at: at.to_rfc3339(),
        ticket_run_cost_usd: ticket_run.map(round_cents),
        prepare_run_cost_usd: prepare_run.map(round_cents),
        merge_run_cost_usd: merge_run.map(round_cents),
        cost_usd: round_cents(total),
    }
}

/// The status and end of each of the runs `ids` that exists, by run ID, with one query.
fn merge_run_ends(
    conn: &Connection,
    ids: &[String],
) -> Result<HashMap<String, (String, Option<String>)>> {
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let rows: Vec<(String, String, Option<String>)> = query_collect(
        conn,
        "SELECT id, status, ended_at FROM workflow_runs \
         WHERE id IN (SELECT value FROM json_each(:ids))",
        named_params! { ":ids": serde_json::json!(ids).to_string() },
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    Ok(rows
        .into_iter()
        .map(|(id, status, ended)| (id, (status, ended)))
        .collect())
}

/// When the merged `item` merged: the end of its merge run, from `ends`, when that completed, as
/// `queue milestone-report` has it; else the item's last change.
fn merged_at(
    item: &QueueItem,
    ends: &HashMap<String, (String, Option<String>)>,
) -> Option<DateTime<Utc>> {
    let completed = item
        .merge_run_id
        .as_deref()
        .and_then(|run_id| ends.get(run_id))
        .filter(|(status, _)| status == "completed");
    if let Some(at) = completed.and_then(|(_, ended)| ended.as_deref().and_then(parse_time)) {
        return Some(at);
    }
    parse_time_or_warn(&item.updated_at, "the merge time of queue item", &item.id)
}

/// `value` as a time. One that can't be read is logged with what it was and `id`, since the entry
/// it belongs to is left out of the recap.
fn parse_time_or_warn(value: &str, what: &str, id: &str) -> Option<DateTime<Utc>> {
    let parsed = parse_time(value);
    if parsed.is_none() {
        tracing::warn!(
            id,
            value,
            "queue recap: {what} can't be read as a time; it is left out"
        );
    }
    parsed
}

/// The open items of `rows` that need a person at `now`, oldest request first. The rule is the
/// one `queue wait` uses for its gate and parked events: an item whose run is paused, one being
/// fixed and a cost or usage outcome aren't listed.
///
/// The facts of all the items, and which of their runs are paused, are read once, in a fixed
/// number of queries however many items there are (#4562).
fn waiting_items(conn: &Connection, rows: &[Row], now: DateTime<Utc>) -> Result<Vec<RecapWaiting>> {
    let items: Vec<&QueueItem> = rows
        .iter()
        .map(|row| &row.view)
        .filter(|item| !item.state.is_finished())
        .collect();
    let (mut facts, runs) =
        items_facts(conn, &items, GateLookup::Lenient, GateLookup::Strict, now)?;
    let mut waiting: Vec<RecapWaiting> = items
        .into_iter()
        .filter(|item| !runs.is_paused(item))
        .filter_map(|item| {
            let item_facts = facts.remove(&item.id).unwrap_or_default();
            recap_waiting(item, item_facts, now)
        })
        .collect();
    sort_waiting(&mut waiting);
    Ok(waiting)
}

/// What the open, unpaused `item` waits for a person for at `now`, given its `facts`; `None`
/// when it doesn't wait for one.
fn recap_waiting(item: &QueueItem, facts: ItemFacts, now: DateTime<Utc>) -> Option<RecapWaiting> {
    let ItemFacts {
        waiting_gate,
        person_request,
        ..
    } = facts;
    let cause = QueueWaitCause::of(person_request.as_ref(), waiting_gate.is_some(), item, now);
    let kind = match cause {
        Some(QueueWaitCause::Gate) => WaitingKind::Gate,
        Some(QueueWaitCause::NotReady) => WaitingKind::NotReady,
        Some(QueueWaitCause::Parked) => match park_kind_at(item, now) {
            Some(ParkKind::SignOff) => WaitingKind::SignOff,
            Some(ParkKind::AlreadyFixed) => WaitingKind::AlreadyFixed,
            _ => WaitingKind::Failed,
        },
        _ => return None,
    };
    let request = person_request?;
    let detail = match (&waiting_gate, kind) {
        (Some(gate), WaitingKind::Gate) => Some(gate.step_name.clone()),
        _ => item.parked_reason.clone(),
    };
    Some(RecapWaiting {
        item_id: item.id.clone(),
        repo: item.repo_slug.clone(),
        ticket: item.ticket_source_id.clone(),
        title: item.ticket_title.clone(),
        kind,
        reason: request.asks.clone(),
        detail,
        since: request.since.clone(),
    })
}

/// `waiting` in the recap's order: oldest request first.
fn sort_waiting(waiting: &mut [RecapWaiting]) {
    waiting.sort_by_key(|w| (parse_time(&w.since), w.item_id.clone()));
}

/// `stored` as a listed action of `actor`.
fn listed(stored: StoredAction, actor: RecapActor, slugs: &HashMap<String, String>) -> RecapAction {
    RecapAction {
        at: stored.at,
        kind: stored.kind,
        actor,
        repo: stored.repo_id.and_then(|id| slugs.get(&id).cloned()),
        ticket: stored.ticket,
        item_id: stored.item_id,
        run_id: stored.run_id,
        step_name: stored.step_name,
        detail: stored.detail,
        note: stored.note,
        key: stored.key,
    }
}

/// The agents' actions in the window, oldest first, and the gate answers of the window that were
/// recorded at all, by their run and step: a person's too.
#[allow(clippy::type_complexity)]
fn agent_actions(
    conn: &Connection,
    since: DateTime<Utc>,
    now: DateTime<Utc>,
    repo_id: Option<&str>,
    slugs: &HashMap<String, String>,
) -> Result<(Vec<RecapAction>, Vec<(String, String)>)> {
    let stored = actions_between(conn, since, now, repo_id)?;
    let recorded = stored
        .iter()
        .filter_map(|a| Some((a.run_id.clone()?, a.step_id.clone()?)))
        .collect();
    let agents = stored
        .into_iter()
        .filter(|a| a.actor == Actor::Agent)
        .map(|a| listed(a, RecapActor::Agent, slugs))
        .collect();
    Ok((agents, recorded))
}

/// The gate answers in the window from before `queue_actions` was made, oldest first. One made
/// since without a row was the runner's or a workflow's own, and isn't listed. The roots of the
/// answers' runs come from `roots`, called once.
#[allow(clippy::too_many_arguments)]
fn not_recorded(
    conn: &Connection,
    since: DateTime<Utc>,
    now: DateTime<Utc>,
    repo_id: Option<&str>,
    rows: &[Row],
    recorded: &[(String, String)],
    slugs: &HashMap<String, String>,
    roots: ReadRoots,
) -> Result<Vec<RecapAction>> {
    let Some(made) = recorded_since(conn)? else {
        return Ok(Vec::new());
    };
    let to = now.min(made);
    if to < since {
        return Ok(Vec::new());
    }
    // Coarse bounds on the date only, so that the index is used whatever the stored form of the
    // time; the exact window is applied to the parsed times.
    let day = |at: DateTime<Utc>| at.format("%Y-%m-%d").to_string();
    let answers: Vec<GateRow> = query_collect(
        conn,
        "SELECT s.id, s.workflow_run_id, s.step_name, s.gate_approved_at, s.gate_feedback, \
                s.status, r.repo_id \
         FROM workflow_run_steps s JOIN workflow_runs r ON r.id = s.workflow_run_id \
         WHERE s.gate_approved_at IS NOT NULL \
           AND s.gate_approved_at >= :from AND s.gate_approved_at < :to",
        named_params! {
            ":from": day(since - Duration::days(1)),
            ":to": day(to + Duration::days(2)),
        },
        |r| {
            Ok(GateRow {
                step_id: r.get(0)?,
                run_id: r.get(1)?,
                step_name: r.get(2)?,
                at: r.get(3)?,
                feedback: r.get(4)?,
                status: r.get(5)?,
                repo_id: r.get(6)?,
            })
        },
    )?;
    let mut items: HashMap<String, &QueueItem> = HashMap::new();
    for row in rows {
        for run in row.view.run_ids() {
            items.insert(run, &row.view);
        }
    }
    let mut kept: Vec<(DateTime<Utc>, GateRow)> = Vec::new();
    for answer in answers {
        let Some(at) = parse_time_or_warn(
            &answer.at,
            "the time of the answer to gate",
            &answer.step_id,
        ) else {
            continue;
        };
        let is_recorded = recorded
            .iter()
            .any(|(run, step)| *run == answer.run_id && *step == answer.step_id);
        if at < since || at > to || is_recorded {
            continue;
        }
        kept.push((at, answer));
    }
    if kept.is_empty() {
        return Ok(Vec::new());
    }
    let mut seen = HashSet::new();
    let runs: Vec<String> = kept
        .iter()
        .map(|(_, answer)| answer.run_id.clone())
        .filter(|id| seen.insert(id.clone()))
        .collect();
    let roots = roots(conn, &runs)?;
    let mut listed_answers = Vec::new();
    for (at, answer) in kept {
        let root = roots
            .get(&answer.run_id)
            .cloned()
            .unwrap_or_else(|| answer.run_id.clone());
        let item = items.get(&root).copied();
        // The item's repo, or else the run's.
        let answer_repo = item
            .map(|i| Some(i.repo_id.as_str()))
            .unwrap_or(answer.repo_id.as_deref());
        if repo_id.is_some_and(|id| answer_repo != Some(id)) {
            continue;
        }
        let kind = if answer.status == "failed" {
            QueueActionKind::GateReject
        } else {
            QueueActionKind::GateApprove
        };
        listed_answers.push((
            at,
            RecapAction {
                at: at.to_rfc3339(),
                kind,
                actor: RecapActor::NotRecorded,
                repo: item.map(|i| i.repo_slug.clone()).or_else(|| {
                    answer
                        .repo_id
                        .as_ref()
                        .and_then(|id| slugs.get(id).cloned())
                }),
                ticket: item.map(|i| i.ticket_source_id.clone()),
                item_id: item.map(|i| i.id.clone()),
                run_id: Some(answer.run_id),
                step_name: Some(answer.step_name),
                detail: None,
                note: answer.feedback.filter(|f| !f.trim().is_empty()),
                key: None,
            },
        ));
    }
    listed_answers.sort_by(|a, b| (a.0, &a.1.run_id).cmp(&(b.0, &b.1.run_id)));
    Ok(listed_answers.into_iter().map(|(_, a)| a).collect())
}

/// A gate answer as `workflow_run_steps` has it.
struct GateRow {
    step_id: String,
    run_id: String,
    step_name: String,
    at: String,
    feedback: Option<String>,
    status: String,
    repo_id: Option<String>,
}

/// The other events of the window that the database keeps, oldest first.
fn events(
    stores: &Stores<'_>,
    rows: &[Row],
    window: Interval,
    in_window: impl Fn(DateTime<Utc>) -> bool,
) -> Result<Vec<RecapEvent>> {
    let mut events: Vec<(DateTime<Utc>, RecapEvent)> = Vec::new();
    let mut push = |at: DateTime<Utc>, kind, item: Option<&QueueItem>, detail: Option<String>| {
        events.push((
            at,
            RecapEvent {
                at: at.to_rfc3339(),
                kind,
                repo: item.map(|i| i.repo_slug.clone()),
                ticket: item.map(|i| i.ticket_source_id.clone()),
                detail,
            },
        ));
    };
    for row in rows {
        let item = &row.view;
        if in_window(row.item.created_at) {
            push(row.item.created_at, RecapEventKind::Added, Some(item), None);
        }
        // Gone on since: no longer parked, or finished.
        if item.state == QueueState::Parked {
            continue;
        }
        for attempt in &row.item.attempts {
            if let AttemptEnd::Failed { why } = &attempt.end {
                if in_window(attempt.ended) {
                    let why = why.split_whitespace().collect::<Vec<_>>().join(" ");
                    push(
                        attempt.ended,
                        RecapEventKind::FailureFixed,
                        Some(item),
                        Some(why),
                    );
                }
            }
        }
    }
    if let Some(runner) = stores.queue.runner()? {
        if in_window(runner.started_at) {
            push(runner.started_at, RecapEventKind::RunnerStarted, None, None);
        }
    }
    let holds = stores
        .queue
        .hold_log(&PoolKey::new(AGENT_POOL), window.start, window.end)?;
    for hold in holds {
        if !in_window(hold.since) {
            continue;
        }
        let until = match hold.ended_at {
            Some(ended) => format!("until {}", ended.to_rfc3339()),
            None => "still held".to_string(),
        };
        let detail = format!("{}, {until}", hold.reason.trim());
        push(hold.since, RecapEventKind::UsageHold, None, Some(detail));
    }
    events.sort_by_key(|e| e.0);
    Ok(events.into_iter().map(|(_, e)| e).collect())
}

/// The time any of the runs of the items of `rows` was going within `window`. Runs that overlap
/// count once.
///
/// Only the runs going at some time in the window are read: started before its end, and ended
/// after its start or not ended. A run whose times can't be read is kept, so `run_set_times_of`
/// handles it as it would without the filter. The summaries of the kept runs, read once from
/// `history`, go to `run_set_times_of` in parts of its limit of roots, so they aren't read again,
/// and the parts' running spans are joined before they are cut to the window, so a queue with a
/// long history, or a window with more runs than the limit, works.
fn run_time(
    history: &dyn HistorySource,
    rows: &[Row],
    window: Interval,
    now: DateTime<Utc>,
) -> Result<i64> {
    let mut seen = HashSet::new();
    let runs: Vec<String> = rows
        .iter()
        .flat_map(|row| row.view.run_ids())
        .filter(|id| seen.insert(id.clone()))
        .collect();
    if runs.is_empty() {
        return Ok(0);
    }
    let mut summaries = history.runs(&runs)?;
    let in_window: Vec<RunSummary> = runs
        .iter()
        // A run that no longer exists has no summary, and no time.
        .filter_map(|id| summaries.remove(id))
        .filter(|run| {
            let Some(started) = parse_time(&run.started_at) else {
                return true;
            };
            let ended = run.ended_at.as_deref().and_then(parse_time);
            started < window.end && ended.is_none_or(|ended| ended > window.start)
        })
        .collect();
    if in_window.is_empty() {
        return Ok(0);
    }
    let opts = StatsOptions::default();
    let mut running: Vec<Interval> = Vec::new();
    for part in in_window.chunks(opts.max_set_roots) {
        running.extend(run_set_times_of(history, part.to_vec(), &opts, now)?.running);
    }
    Ok(interval::clip(&interval::union(running), window)
        .iter()
        .map(|span| span.duration().num_milliseconds())
        .sum())
}

/// The recap as text: the window, then each section that has something, then the totals. Times
/// are local.
pub fn format_recap(recap: &QueueRecap) -> String {
    let scope = recap
        .repo
        .as_deref()
        .map(|repo| format!(" in {repo}"))
        .unwrap_or_default();
    let mut lines = vec![format!(
        "Since {}{scope}: {} merged, ${:.2} spent, runs going {}",
        local(&recap.since),
        recap.totals.merged,
        recap.totals.cost_usd,
        crate::usage::fmt_duration(recap.totals.run_ms / 1000),
    )];
    let mut section = |title: &str, body: Vec<String>| {
        lines.push(String::new());
        if body.is_empty() {
            lines.push(format!("{title}: none"));
        } else {
            lines.push(format!("{title}:"));
            lines.extend(body.into_iter().map(|line| format!("  {line}")));
        }
    };
    section(
        "Merged",
        recap
            .merged
            .iter()
            .map(|m| {
                let pr = m.pr_number.map(|n| format!(" PR #{n}")).unwrap_or_default();
                format!(
                    "{}#{}{pr} {}  {}  ${:.2}",
                    m.repo,
                    m.ticket,
                    m.title,
                    local(&m.merged_at),
                    m.cost_usd
                )
            })
            .collect(),
    );
    section(
        "Waiting for you",
        recap
            .waiting
            .iter()
            .map(|w| {
                let detail = w
                    .detail
                    .as_deref()
                    .map(|d| format!(" ({d})"))
                    .unwrap_or_default();
                format!(
                    "{}#{} {}: {}{detail}  since {}",
                    w.repo,
                    w.ticket,
                    waiting_word(w.kind),
                    w.reason,
                    local(&w.since)
                )
            })
            .collect(),
    );
    section(
        "Agent actions",
        recap.agent_actions.iter().map(action_line).collect(),
    );
    if !recap.not_recorded.is_empty() {
        section(
            "Gate answers, who answered not recorded",
            recap.not_recorded.iter().map(action_line).collect(),
        );
    }
    section(
        "Other events",
        recap
            .events
            .iter()
            .map(|e| {
                let what = match (&e.repo, &e.ticket) {
                    (Some(repo), Some(ticket)) => format!(" {repo}#{ticket}"),
                    _ => String::new(),
                };
                let detail = e
                    .detail
                    .as_deref()
                    .map(|d| format!(": {d}"))
                    .unwrap_or_default();
                format!("{}  {}{what}{detail}", local(&e.at), event_word(e.kind))
            })
            .collect(),
    );
    lines.join("\n")
}

fn action_line(a: &RecapAction) -> String {
    let actor = match a.actor {
        RecapActor::Agent => "agent",
        RecapActor::NotRecorded => "not recorded",
    };
    let actor = answerer_with_key(actor, a.key.as_ref().map(|key| key.name.as_str()));
    let target = match (&a.repo, &a.ticket, &a.run_id) {
        (Some(repo), Some(ticket), _) => format!("{repo}#{ticket}"),
        (_, _, Some(run)) => format!("run {run}"),
        _ => "-".to_string(),
    };
    let step = a
        .step_name
        .as_deref()
        .map(|s| format!(" gate {s}"))
        .unwrap_or_default();
    let detail = a
        .detail
        .as_deref()
        .map(|d| format!(" ({d})"))
        .unwrap_or_default();
    let note = a
        .note
        .as_deref()
        .map(|n| format!(": {n}"))
        .unwrap_or_default();
    format!(
        "{}  {actor}: {} {target}{step}{detail}{note}",
        local(&a.at),
        action_word(a.kind)
    )
}

fn action_word(kind: QueueActionKind) -> &'static str {
    match kind {
        QueueActionKind::GateApprove => "approved",
        QueueActionKind::GateReject => "rejected",
        QueueActionKind::Approve => "queue approve",
        QueueActionKind::Retry => "retried",
        QueueActionKind::Fixing => "marked as being fixed",
        QueueActionKind::FixingClear => "cleared the fixing mark of",
        QueueActionKind::Recheck => "rechecked",
        QueueActionKind::BranchSuitesRun => "ran the device suites on the base branch of",
        QueueActionKind::BranchSuitesAccept => "accepted the failed device suites of",
        QueueActionKind::Add => "added",
        QueueActionKind::Move => "moved",
        QueueActionKind::Remove => "removed",
        QueueActionKind::Pause => "paused the queue",
        QueueActionKind::Resume => "resumed the queue",
        QueueActionKind::RunnerStop => "stopped the runner",
        QueueActionKind::RunnerCancelStop => "called off the runner's stop",
        QueueActionKind::RunnerDropHolds => "dropped the runner's holds",
        QueueActionKind::Hold => "held",
        QueueActionKind::HoldClear => "released the hold of",
        QueueActionKind::WatchMode => "set the watch mode",
        QueueActionKind::PoolCapacity => "set the size of a pool",
        QueueActionKind::PoolCapacityReset => "reset the size of a pool",
        QueueActionKind::PoolAssign => "assigned a pool",
        QueueActionKind::PoolUnassign => "removed a pool assignment",
        QueueActionKind::TicketSync => "synced the tickets",
        QueueActionKind::RunCancel => "cancelled",
        QueueActionKind::RunPause => "paused",
        QueueActionKind::RunResume => "resumed",
        QueueActionKind::RunDismiss => "dismissed",
        QueueActionKind::AgentAnswer => "answered an agent's question",
        QueueActionKind::PushDeviceAdd => "registered a device for push notices",
        QueueActionKind::PushDeviceRemove => "removed a device from push notices",
        QueueActionKind::RepoAdd => "added a repo",
        QueueActionKind::RepoRemove => "removed a repo",
        QueueActionKind::WorktreeDelete => "deleted a worktree",
    }
}

fn waiting_word(kind: WaitingKind) -> &'static str {
    match kind {
        WaitingKind::Gate => "gate",
        WaitingKind::Failed => "failed",
        WaitingKind::SignOff => "sign-off",
        WaitingKind::AlreadyFixed => "already fixed",
        WaitingKind::NotReady => "not ready",
    }
}

fn event_word(kind: RecapEventKind) -> &'static str {
    match kind {
        RecapEventKind::Added => "added",
        RecapEventKind::RunnerStarted => "queue runner started",
        RecapEventKind::UsageHold => "usage hold",
        RecapEventKind::FailureFixed => "a failed start, since gone on",
    }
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

#[cfg(any(test, feature = "test-helpers"))]
mod before;
#[cfg(any(test, feature = "test-helpers"))]
pub use before::queue_recap_before;

#[cfg(test)]
mod tests;
