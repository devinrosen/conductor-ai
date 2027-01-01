//! Whether conductor is idle, and why (#4044).
//!
//! Conductor is **busy** while a workflow run does work, root or child, from the queue or started
//! by hand, or while a queue item starts a run. A run waiting at a gate or for a usage reset does
//! no work, nor does a parent whose child waits. Otherwise it is **idle**, for the first reason
//! that applies: [`IdleReason`].
//!
//! An idle stretch becomes an **idle spell** once it has lasted `[notifications]
//! idle_after_secs`, so the gap between one item ending and the next starting never counts. The
//! pollers that fire hook events (the API server's db-event loop and the TUI's background tick)
//! call [`observe`], which keeps the spell under the `_conductor_meta` key [`SPELL_KEY`]: its
//! `since` is the same for as long as it lasts, in every process and after a restart.
//! `GET /api/idle` and `conductor statusline` read it with [`read_idle`].
//!
//! Everything is read from the database: no network, `gh` or model.

use std::collections::{BTreeMap, HashMap};

use chrono::{DateTime, Duration, Local, Utc};
use rusqlite::{named_params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use crate::config::Config;
use crate::error::{ConductorError, Result};
use crate::needs_you::{needs_you_and_resources_at, NeedsYouEntry};
use crate::queue::runner::runner_status_with;
use crate::queue::{list_done_since, list_live_items, QueueItem, QueueState, RunnerStatus};
use crate::waits::{admission_hold, parse_since, PersonRequestKind, ResourceWait, Subject};

/// The `_conductor_meta` key of the [`SpellRecord`].
pub const SPELL_KEY: &str = "conductor_idle_spell";

/// A record whose `checked_at` is older than this has no poller keeping it: [`read_idle`] with
/// `fallback` reports the live state instead.
const POLLER_GONE_SECS: i64 = 60;

/// A poll that changes nothing but `checked_at` writes the record only once it is this old, so
/// two pollers don't take the write lock every 2 seconds.
const CHECKED_AT_REFRESH_SECS: i64 = 10;

/// How many characters of a failed item's reason the `needs_you` body gives.
const REASON_CHARS: usize = 100;

/// Why conductor is idle: the first that applies, in this order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum IdleReason {
    /// A person request is open: the one that blocks the most queue items is named.
    NeedsYou,
    /// The queue's last item finished since the last busy stretch.
    QueueDone,
    /// Work waits on a usage reset.
    UsageLimit,
    /// Queue items remain, and no live runner serves them.
    RunnerStopped,
    /// Nothing is queued that could run, and nothing is running.
    NothingToDo,
}

impl IdleReason {
    /// The snake_case name, as serialized.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NeedsYou => "needs_you",
            Self::QueueDone => "queue_done",
            Self::UsageLimit => "usage_limit",
            Self::RunnerStopped => "runner_stopped",
            Self::NothingToDo => "nothing_to_do",
        }
    }

    /// The reason in words, for the title and the status line.
    pub fn short(self) -> &'static str {
        match self {
            Self::NeedsYou => "needs you",
            Self::QueueDone => "queue done",
            Self::UsageLimit => "usage limit",
            Self::RunnerStopped => "queue stopped",
            Self::NothingToDo => "nothing to do",
        }
    }

    /// The notification's title.
    pub fn title(self) -> String {
        format!("Idle \u{b7} {}", self.short())
    }
}

/// What conductor is idle for, and the text to tell a person.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IdleState {
    pub reason: IdleReason,
    pub title: String,
    pub body: String,
    /// The request's ticket for `needs_you`, else `[notifications] web_url`; empty when neither.
    pub url: String,
    /// The reason's own details, by the names of the `conductor.idle` hook fields.
    pub details: BTreeMap<String, String>,
}

/// The idle spell, as [`observe`] keeps it under [`SPELL_KEY`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpellRecord {
    /// The first poll that saw idle in the current idle stretch (RFC 3339).
    #[serde(default)]
    pub idle_from: Option<String>,
    /// Set while a spell is open: the `idle_from` it opened with.
    #[serde(default)]
    pub since: Option<String>,
    /// The start of the busy stretch before the current idle one: the items finished since are
    /// the ones `queue_done` counts.
    #[serde(default)]
    pub busy_from: Option<String>,
    /// The last poll that wrote the record.
    #[serde(default)]
    pub checked_at: Option<String>,
}

/// What a poll of [`observe`] did to the spell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpellChange {
    /// No spell opened or closed.
    None,
    /// A spell opened: idle since `since`, for `state`.
    Opened { since: String, state: IdleState },
    /// The spell that began at `since` ended at `ended`: work started.
    Closed { since: String, ended: String },
}

/// Whether conductor is idle now, for `GET /api/idle` and the status line.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct IdleStatus {
    /// `true` in an idle spell. Idle for less than `[notifications] idle_after_secs` is `false`.
    pub idle: bool,
    /// When the spell began (RFC 3339), the same for as long as it lasts. A client that knows
    /// the spell already doesn't tell again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since: Option<String>,
    /// Why conductor is idle now. It can change inside a spell.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "openapi", schema(nullable = false))]
    pub reason: Option<IdleReason>,
    /// The notification's title, as the `conductor.idle` hook event's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// The notification's text, as the `conductor.idle` hook event's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    /// The request's ticket for `needs_you`, else `[notifications] web_url`; empty when neither.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// The reason's own details, by the names of the `conductor.idle` hook fields: for
    /// `needs_you` `request_kind`, `subject`, `ticket_url`, `asks`, `waiting`, `run_id` and
    /// `request` (the key of the request's `needs_you.waiting`); for
    /// `queue_done` `milestone`, `merged` and `failed`; for `usage_limit` `resets_at`; for
    /// `runner_stopped` `stop_reason`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<BTreeMap<String, String>>,
}

impl IdleStatus {
    /// Not idle.
    pub fn not_idle() -> Self {
        Self::default()
    }

    /// In the spell that began at `since`, for `state`.
    pub fn in_spell(since: String, state: IdleState) -> Self {
        Self {
            idle: true,
            since: Some(since),
            reason: Some(state.reason),
            title: Some(state.title),
            body: Some(state.body),
            url: Some(state.url),
            details: Some(state.details),
        }
    }
}

// ---------------------------------------------------------------------------------------
// Busy
// ---------------------------------------------------------------------------------------

/// A run that does work: `running`, not a dry run, with no child that is running (the child does
/// the work), waiting at a gate or held on a usage limit (the parent only waits for it).
const BUSY_RUN_SQL: &str = "SELECT EXISTS (\
     SELECT 1 FROM workflow_runs r \
     WHERE r.status = 'running' AND r.dry_run = 0 \
       AND NOT EXISTS (\
         SELECT 1 FROM workflow_runs c \
         WHERE c.parent_workflow_run_id = r.id \
           AND (c.status IN ('running', 'waiting') OR c.resume_after IS NOT NULL)))";

/// Whether conductor is busy: a run does work, or a live queue item starts one.
pub fn is_busy(conn: &Connection) -> Result<bool> {
    busy_with(conn, &list_live_items(conn)?)
}

fn busy_with(conn: &Connection, live: &[QueueItem]) -> Result<bool> {
    let run_busy: bool = conn.query_row(BUSY_RUN_SQL, [], |r| r.get(0))?;
    if run_busy {
        return Ok(true);
    }
    for item in live {
        if item_starts_a_run(conn, item)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether `item` is running, preparing or merging with its run not started yet: it has no run,
/// or its run is still `pending`. Once the run is there, [`BUSY_RUN_SQL`] decides.
fn item_starts_a_run(conn: &Connection, item: &QueueItem) -> Result<bool> {
    let run_id = match item.state {
        QueueState::Running => item.workflow_run_id.as_deref(),
        QueueState::Preparing => item.prepare_run_id.as_deref(),
        QueueState::Merging => item.merge_run_id.as_deref(),
        _ => return Ok(false),
    };
    let Some(run_id) = run_id else {
        return Ok(true);
    };
    let status: Option<String> = conn
        .query_row(
            "SELECT status FROM workflow_runs WHERE id = :id",
            named_params! { ":id": run_id },
            |r| r.get(0),
        )
        .optional()?;
    Ok(status.as_deref() == Some("pending"))
}

// ---------------------------------------------------------------------------------------
// The reason
// ---------------------------------------------------------------------------------------

/// Why conductor is idle at `now`, the first reason that applies. `busy_from` starts the items
/// `queue_done` counts; with none, `queue_done` doesn't apply. `alive` decides whether the
/// runner's PID is a live process. Call it only when not busy.
pub fn idle_state(
    conn: &Connection,
    config: &Config,
    now: DateTime<Utc>,
    busy_from: Option<&str>,
    alive: &dyn Fn(u32) -> bool,
) -> Result<IdleState> {
    let (mut needs, resources) = needs_you_and_resources_at(conn, config, now, alive)?;
    // A request in an agent's hands isn't the person's, so it isn't why conductor is idle
    // (#4473).
    needs
        .requests
        .retain(|entry| !entry.handling.in_agent_hands);
    let live = list_live_items(conn)?;
    let web_url = config.notifications.web_url.clone().unwrap_or_default();
    let state = |reason: IdleReason, body: String, details: Vec<(&str, String)>| IdleState {
        reason,
        title: reason.title(),
        body,
        url: web_url.clone(),
        details: details
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect(),
    };

    if let Some(blocking) = most_blocking(&needs.requests, &live) {
        return Ok(needs_you_state(blocking, &live));
    }

    if let Some(done) = queue_done(conn, &live, busy_from)? {
        let mut body = match &done.milestone {
            Some(m) => format!("{m}: {} merged", done.merged),
            None => format!("{} merged", done.merged),
        };
        if done.failed > 0 {
            body.push_str(&format!(", {} failed", done.failed));
        }
        body.push('.');
        let mut details = vec![
            ("merged", done.merged.to_string()),
            ("failed", done.failed.to_string()),
        ];
        if let Some(m) = done.milestone {
            details.push(("milestone", m));
        }
        return Ok(state(IdleReason::QueueDone, body, details));
    }

    let runner = runner_status_with(conn, now, alive)?;
    if let Some(resets_at) = usage_reset(conn, &resources, &runner, &live, now)? {
        let body = format!("Resumes at {}.", local_time(&resets_at));
        return Ok(state(
            IdleReason::UsageLimit,
            body,
            vec![("resets_at", resets_at)],
        ));
    }

    if !live.is_empty() {
        if let Some((stop_reason, body)) = runner_stop(&runner) {
            return Ok(state(
                IdleReason::RunnerStopped,
                body,
                vec![("stop_reason", stop_reason)],
            ));
        }
    }

    let body = match live.len() {
        0 => "The queue is empty and nothing is running.".to_string(),
        1 => "Nothing is running; 1 queued item waits.".to_string(),
        n => format!("Nothing is running; {n} queued items wait."),
    };
    Ok(state(IdleReason::NothingToDo, body, Vec::new()))
}

/// The request that blocks the most queue items, with how many wait on it: the request of the
/// item with the most live items parked on it, else the oldest (the first). `None` with no
/// request.
fn most_blocking<'a>(
    requests: &'a [NeedsYouEntry],
    live: &[QueueItem],
) -> Option<(&'a NeedsYouEntry, usize)> {
    let mut waiting: HashMap<&str, usize> = HashMap::new();
    for on in live.iter().filter_map(|i| i.parked_on.as_deref()) {
        *waiting.entry(on).or_default() += 1;
    }
    let mut best: Option<(&NeedsYouEntry, usize)> = None;
    for entry in requests {
        let n = match &entry.request.subject {
            Subject::QueueItem { id } => waiting.get(id.as_str()).copied().unwrap_or(0),
            _ => 0,
        };
        if best.is_none_or(|(_, most)| n > most) {
            best = Some((entry, n));
        }
    }
    best
}

fn needs_you_state((entry, waiting): (&NeedsYouEntry, usize), live: &[QueueItem]) -> IdleState {
    let request = &entry.request;
    let subject = entry.subject_label();
    let item = match &request.subject {
        Subject::QueueItem { id } => live.iter().find(|i| &i.id == id),
        _ => None,
    };
    // A failed item or run says what failed, in place of the kind's general words.
    let failure = match &request.subject {
        Subject::Run { .. } => entry.about.run_error.as_deref(),
        _ => item.and_then(|i| i.parked_reason.as_deref()),
    };
    let what = failure
        .filter(|_| request.kind == PersonRequestKind::Failed)
        .and_then(short_reason)
        .unwrap_or_else(|| request.kind.asks());
    let mut body = format!(
        "{subject} {}: {}",
        request.kind.label().to_lowercase(),
        sentence(&what)
    );
    match waiting {
        0 => {}
        1 => body.push_str(" 1 more ticket waits on it."),
        n => body.push_str(&format!(" {n} more tickets wait on it.")),
    }
    let url = entry.about.url.clone().unwrap_or_default();
    let details = [
        ("request_kind", request.kind.as_str().to_string()),
        ("subject", subject),
        ("ticket_url", url.clone()),
        ("asks", request.kind.asks()),
        ("waiting", waiting.to_string()),
        ("run_id", entry.about.run_id.clone().unwrap_or_default()),
        // The key of the request's own `needs_you.waiting`, so a client told of both can tell
        // it is the same request (#4045).
        ("request", crate::notify::needs_you::request_key(entry)),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v))
    .collect();
    IdleState {
        reason: IdleReason::NeedsYou,
        title: IdleReason::NeedsYou.title(),
        body,
        url,
        details,
    }
}

/// The first line of `reason`, cut to [`REASON_CHARS`]; `None` when it is blank.
fn short_reason(reason: &str) -> Option<String> {
    let line = reason.lines().map(str::trim).find(|l| !l.is_empty())?;
    if line.chars().count() > REASON_CHARS {
        let cut: String = line.chars().take(REASON_CHARS).collect();
        Some(format!("{}\u{2026}", cut.trim_end()))
    } else {
        Some(line.to_string())
    }
}

/// `s` ending in a full stop, unless it ends in other punctuation already.
fn sentence(s: &str) -> String {
    let s = s.trim_end();
    if s.ends_with(['.', '!', '?', '\u{2026}']) {
        s.to_string()
    } else {
        format!("{s}.")
    }
}

/// What `queue_done` counts.
struct QueueDone {
    milestone: Option<String>,
    merged: usize,
    failed: usize,
}

/// The queue's last items finished since `busy_from`, and none is left that could still run.
fn queue_done(
    conn: &Connection,
    live: &[QueueItem],
    busy_from: Option<&str>,
) -> Result<Option<QueueDone>> {
    let Some(from) = busy_from.and_then(parse_since) else {
        return Ok(None);
    };
    if live
        .iter()
        .any(|i| !matches!(i.state, QueueState::Parked | QueueState::Failed))
    {
        return Ok(None);
    }
    // The done items come from SQL, bounded by `from`; parked and failed ones are still live.
    let mut ended = list_done_since(conn, from)?;
    ended.extend(
        live.iter()
            .filter(|i| {
                matches!(i.state, QueueState::Failed | QueueState::Parked)
                    && parse_since(&i.updated_at).is_some_and(|t| t >= from)
            })
            .cloned(),
    );
    if !ended.iter().any(|i| i.state.is_finished()) {
        return Ok(None);
    }
    let merged = ended
        .iter()
        .filter(|i| matches!(i.state, QueueState::Merged | QueueState::Closed))
        .count();
    let failed = ended
        .iter()
        .filter(|i| {
            matches!(
                i.state,
                QueueState::Failed | QueueState::Parked | QueueState::Cancelled
            )
        })
        .count();
    let mut versions = ended.iter().map(|i| i.base_branch.strip_prefix("release/"));
    let first = versions.next().flatten();
    let milestone = first
        .filter(|v| versions.all(|o| o == Some(*v)))
        .map(str::to_string);
    Ok(Some(QueueDone {
        milestone,
        merged,
        failed,
    }))
}

/// The earliest usage reset work waits on: a resource wait on usage, a run held on a usage limit,
/// or the live runner's admission hold while items are queued.
fn usage_reset(
    conn: &Connection,
    resources: &[ResourceWait],
    runner: &RunnerStatus,
    live: &[QueueItem],
    now: DateTime<Utc>,
) -> Result<Option<String>> {
    let mut resets: Vec<String> = resources
        .iter()
        .filter_map(|r| match r {
            ResourceWait::Usage { resets_at } => Some(resets_at.clone()),
            _ => None,
        })
        .collect();
    let mut stmt = conn.prepare_cached(
        "SELECT resume_after FROM workflow_runs \
         WHERE status = 'failed' AND resume_after IS NOT NULL AND dry_run = 0",
    )?;
    for row in stmt.query_map([], |r| r.get::<_, String>(0))? {
        resets.push(row?);
    }
    if runner.running && !live.is_empty() {
        if let Some(ResourceWait::Usage { resets_at }) =
            admission_hold(runner.admission_hold_until.as_deref(), now)
        {
            resets.push(resets_at);
        }
    }
    Ok(resets
        .into_iter()
        .min_by_key(|s| parse_since(s).unwrap_or(DateTime::<Utc>::MAX_UTC)))
}

/// Why the runner doesn't serve the queue, and the body that says so; `None` while it does.
fn runner_stop(runner: &RunnerStatus) -> Option<(String, String)> {
    if runner.queue_stopped_at.is_some() {
        let reason = "stopped with `conductor queue stop`".to_string();
        let body = format!("The runner exited: {reason}.");
        return Some((reason, body));
    }
    if !runner.running {
        return Some(match runner.last_error.as_deref().and_then(short_reason) {
            Some(error) => {
                let body = format!("The runner exited: {}", sentence(&error));
                (error, body)
            }
            None => (
                "the runner exited".to_string(),
                "The runner exited.".to_string(),
            ),
        });
    }
    if let Some(pause) = &runner.pause {
        return Some(match pause.reason.as_deref().and_then(short_reason) {
            Some(note) => (
                format!("paused: {note}"),
                format!("The queue is paused: {}", sentence(&note)),
            ),
            None => ("paused".to_string(), "The queue is paused.".to_string()),
        });
    }
    None
}

/// `rfc3339` in local time, `7:20 PM`; as given when it doesn't parse.
pub fn local_time(rfc3339: &str) -> String {
    match parse_since(rfc3339) {
        Some(t) => t.with_timezone(&Local).format("%-I:%M %p").to_string(),
        None => rfc3339.to_string(),
    }
}

// ---------------------------------------------------------------------------------------
// The spell
// ---------------------------------------------------------------------------------------

/// The stored spell; one that can't be read counts as none.
pub fn read_spell(conn: &Connection) -> Result<SpellRecord> {
    let stored: Option<String> = conn
        .query_row(
            "SELECT value FROM _conductor_meta WHERE key = :key",
            named_params! { ":key": SPELL_KEY },
            |r| r.get(0),
        )
        .optional()?;
    let Some(json) = stored else {
        return Ok(SpellRecord::default());
    };
    Ok(serde_json::from_str(&json).unwrap_or_else(|e| {
        tracing::warn!("stored idle spell unreadable, treating as none: {e}");
        SpellRecord::default()
    }))
}

fn write_spell(conn: &Connection, record: &SpellRecord) -> Result<()> {
    let json = serde_json::to_string(record)
        .map_err(|e| ConductorError::Workflow(format!("storing the idle spell: {e}")))?;
    conn.execute(
        "INSERT OR REPLACE INTO _conductor_meta (key, value) VALUES (:key, :value)",
        named_params! { ":key": SPELL_KEY, ":value": json },
    )?;
    Ok(())
}

/// Run `f` in a `BEGIN IMMEDIATE` transaction, so two processes can't both open the same spell;
/// in a savepoint when `conn` is in a transaction already.
fn immediate<T>(conn: &Connection, f: impl FnOnce() -> Result<T>) -> Result<T> {
    if !conn.is_autocommit() {
        return crate::db::with_savepoint(conn, "idle_spell", f);
    }
    conn.execute_batch("BEGIN IMMEDIATE")?;
    match f() {
        Ok(v) => {
            conn.execute_batch("COMMIT")?;
            Ok(v)
        }
        Err(e) => {
            if let Err(rb) = conn.execute_batch("ROLLBACK") {
                tracing::warn!("rolling back the idle spell failed: {rb}");
            }
            Err(e)
        }
    }
}

/// Advance the spell at `now`, and say whether it opened or closed. The pollers call it.
pub fn observe(conn: &Connection, config: &Config, now: DateTime<Utc>) -> Result<SpellChange> {
    observe_with(conn, config, now, &crate::process_utils::pid_is_alive)
}

/// [`observe`], with `alive` deciding whether the runner's PID is a live process.
///
/// - Busy: the idle stretch ends. An open spell closes, and the busy stretch begins now.
/// - Idle: the stretch begins now, unless it began already. Once it has lasted
///   `[notifications] idle_after_secs` the spell opens, with `since` the stretch's start.
/// - A reason that changes inside a spell changes nothing.
pub fn observe_with(
    conn: &Connection,
    config: &Config,
    now: DateTime<Utc>,
    alive: &dyn Fn(u32) -> bool,
) -> Result<SpellChange> {
    let busy = is_busy(conn)?;
    let idle_after = Duration::seconds(
        i64::try_from(config.notifications.idle_after_secs).unwrap_or(i64::MAX / 1000),
    );
    let now_s = now.to_rfc3339();
    // The reason is read before the write lock is taken, and only when the spell may open.
    let seen = read_spell(conn)?;
    let mut state = match busy || seen.since.is_some() {
        false if opens(&seen, now, idle_after) => Some(idle_state(
            conn,
            config,
            now,
            seen.busy_from.as_deref(),
            alive,
        )?),
        _ => None,
    };
    // Read-only first: the write lock is taken only when the record changes or its refresh is due.
    if advance(&seen, busy, now, idle_after).1.is_none() {
        return Ok(SpellChange::None);
    }
    let change = immediate(conn, || {
        // Re-checked inside the transaction: another process may have moved the record.
        let before = read_spell(conn)?;
        match advance(&before, busy, now, idle_after) {
            (record, Some(change)) => {
                write_spell(conn, &record)?;
                Ok(change)
            }
            _ => Ok(Change::None),
        }
    })?;
    Ok(match change {
        Change::None => SpellChange::None,
        Change::Closed(since) => SpellChange::Closed {
            since,
            ended: now_s,
        },
        Change::Opened(since, busy_from) => {
            // Another process changed the record since it was read: read the reason again.
            if busy_from != seen.busy_from {
                state = None;
            }
            let state = match state {
                Some(state) => state,
                None => idle_state(conn, config, now, busy_from.as_deref(), alive)?,
            };
            SpellChange::Opened { since, state }
        }
    })
}

/// The record after a poll at `now`, and what it changed. `None` when nothing changed and no
/// `checked_at` refresh is due, so nothing needs writing.
fn advance(
    before: &SpellRecord,
    busy: bool,
    now: DateTime<Utc>,
    idle_after: Duration,
) -> (SpellRecord, Option<Change>) {
    let now_s = now.to_rfc3339();
    let mut record = before.clone();
    let mut change = Change::None;
    if busy {
        record.idle_from = None;
        if let Some(since) = record.since.take() {
            record.busy_from = Some(now_s.clone());
            change = Change::Closed(since);
        }
        if record.busy_from.is_none() {
            record.busy_from = Some(now_s.clone());
        }
    } else {
        if idle_start(&record, now).is_none() {
            record.idle_from = Some(now_s.clone());
        }
        if record.since.is_none() && opens(&record, now, idle_after) {
            let since = record.idle_from.clone().unwrap_or_else(|| now_s.clone());
            record.since = Some(since.clone());
            change = Change::Opened(since, record.busy_from.clone());
        }
    }
    let checked = before.checked_at.as_deref().and_then(parse_since);
    let refresh =
        checked.is_none_or(|t| t > now || now - t >= Duration::seconds(CHECKED_AT_REFRESH_SECS));
    if record != *before || refresh {
        record.checked_at = Some(now_s);
        (record, Some(change))
    } else {
        (record, None)
    }
}

/// What the transaction of [`observe_with`] decided.
enum Change {
    None,
    /// Opened with `since`, the busy stretch before it starting at `busy_from`.
    Opened(String, Option<String>),
    Closed(String),
}

/// When the idle stretch of `record` began, unless it can't be read or is after `now`.
fn idle_start(record: &SpellRecord, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    record
        .idle_from
        .as_deref()
        .and_then(parse_since)
        .filter(|t| *t <= now)
}

/// Whether an idle poll at `now` opens the spell of `record`: its stretch, or one that begins
/// now, has lasted `idle_after`.
fn opens(record: &SpellRecord, now: DateTime<Utc>, idle_after: Duration) -> bool {
    now - idle_start(record, now).unwrap_or(now) >= idle_after
}

/// Whether conductor is in an idle spell at `now`. Reads only.
///
/// The spell is the stored one, while the live check still finds conductor idle. With
/// `fallback`, a record that no poller keeps (its `checked_at` missing or a minute old) gives the
/// live state instead, without the `idle_after_secs` window: the status line may run with no
/// server or TUI. `GET /api/idle` passes `false`, as its server polls.
pub fn read_idle(
    conn: &Connection,
    config: &Config,
    now: DateTime<Utc>,
    fallback: bool,
) -> Result<IdleStatus> {
    read_idle_with(
        conn,
        config,
        now,
        fallback,
        &crate::process_utils::pid_is_alive,
    )
}

/// [`read_idle`], with `alive` deciding whether the runner's PID is a live process.
pub fn read_idle_with(
    conn: &Connection,
    config: &Config,
    now: DateTime<Utc>,
    fallback: bool,
    alive: &dyn Fn(u32) -> bool,
) -> Result<IdleStatus> {
    let record = read_spell(conn)?;
    let kept = record
        .checked_at
        .as_deref()
        .and_then(parse_since)
        .is_some_and(|t| now - t < Duration::seconds(POLLER_GONE_SECS));
    let since = if fallback && !kept {
        record
            .since
            .clone()
            .or(record.idle_from.clone())
            .unwrap_or_else(|| now.to_rfc3339())
    } else {
        match record.since.clone() {
            Some(since) => since,
            None => return Ok(IdleStatus::not_idle()),
        }
    };
    if is_busy(conn)? {
        return Ok(IdleStatus::not_idle());
    }
    let state = idle_state(conn, config, now, record.busy_from.as_deref(), alive)?;
    Ok(IdleStatus::in_spell(since, state))
}

/// Each reason's state, built by [`idle_state`] from a database set up for it.
#[cfg(test)]
pub(crate) mod tests_support {
    use super::*;
    use crate::queue::{self, ParkedFrom};
    use crate::test_helpers::{setup_db, t0};
    use crate::waits::test_support::run;

    /// One state of each reason, in the order of [`IdleReason`].
    pub(crate) fn every_reason() -> Vec<IdleState> {
        let at = |conn: &Connection, busy_from: Option<&str>| {
            idle_state(conn, &Config::default(), t0(), busy_from, &|_| false).unwrap()
        };
        let mut states = Vec::new();

        let conn = setup_db();
        let id = queue::insert_item(&conn, "r1", "1");
        queue::park_item(&conn, &id, "boom", ParkedFrom::Run, None, None, None).unwrap();
        states.push(at(&conn, None));

        let conn = setup_db();
        let id = queue::insert_item(&conn, "r1", "1");
        queue::edit_item_at(&conn, &id, t0(), |i| i.state = QueueState::Merged).unwrap();
        let from = (t0() - Duration::hours(1)).to_rfc3339();
        states.push(at(&conn, Some(&from)));

        let conn = setup_db();
        run(&conn, "limited", "my-flow", "failed", None);
        conn.execute(
            "UPDATE workflow_runs SET resume_after = '2026-01-01T05:00:00Z' WHERE id = 'limited'",
            [],
        )
        .unwrap();
        states.push(at(&conn, None));

        let conn = setup_db();
        queue::insert_item(&conn, "r1", "1");
        states.push(at(&conn, None));

        states.push(at(&setup_db(), None));

        let reasons: Vec<IdleReason> = states.iter().map(|s| s.reason).collect();
        assert_eq!(
            reasons,
            [
                IdleReason::NeedsYou,
                IdleReason::QueueDone,
                IdleReason::UsageLimit,
                IdleReason::RunnerStopped,
                IdleReason::NothingToDo,
            ]
        );
        states
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::queue::{self, ParkedFrom, PauseRequest};
    use crate::test_helpers::{make_ticket, setup_db, t0};
    use crate::tickets::TicketSyncer;
    use crate::waits::test_support::{gate, run};

    const RUNNER_PID: u32 = 4242;

    fn alive(pid: u32) -> bool {
        pid == RUNNER_PID
    }

    fn config(idle_after_secs: u64) -> Config {
        let mut config = Config::default();
        config.notifications.idle_after_secs = idle_after_secs;
        config
    }

    fn secs(n: i64) -> DateTime<Utc> {
        t0() + Duration::seconds(n)
    }

    /// Queue ticket `n` of repo `r1` onto `base`; returns the item's id.
    fn item_on(conn: &Connection, n: &str, base: &str) -> String {
        let syncer = TicketSyncer::new(conn);
        syncer
            .upsert_tickets("r1", &[make_ticket(n, &format!("ticket {n}"))])
            .unwrap();
        let t = syncer.get_by_source_id("r1", n).unwrap();
        conn.execute(
            "UPDATE tickets SET url = ?2 WHERE id = ?1",
            [&t.id, &format!("https://github.com/o/r/issues/{n}")],
        )
        .unwrap();
        let repo = queue::find_repo(conn, &Config::default(), "test-repo").unwrap();
        queue::add_items(conn, &repo, &[t], base, "ticket-to-pr").unwrap();
        queue::resolve_item(conn, &format!("test-repo#{n}"))
            .unwrap()
            .id
    }

    fn item(conn: &Connection, n: &str) -> String {
        item_on(conn, n, "main")
    }

    fn set_state_at(conn: &Connection, id: &str, state: QueueState, at: DateTime<Utc>) {
        queue::edit_item_at(conn, id, at, |item| item.state = state).unwrap();
    }

    fn park(conn: &Connection, id: &str, reason: &str) {
        queue::park_item(conn, id, reason, ParkedFrom::Run, None, None, None).unwrap();
    }

    fn park_on(conn: &Connection, id: &str, on: &str) {
        let reason = "waits on a failed item";
        queue::park_item(
            conn,
            id,
            reason,
            ParkedFrom::Dependency,
            Some(on),
            None,
            None,
        )
        .unwrap();
    }

    /// A live runner that heartbeated at [`t0`].
    fn runner(conn: &Connection) {
        queue::seed_runner(conn, RUNNER_PID, "test", Duration::hours(1));
    }

    fn busy(conn: &Connection) -> bool {
        is_busy(conn).unwrap()
    }

    fn state(conn: &Connection, busy_from: Option<&str>) -> IdleState {
        assert!(!busy(conn), "the fixture is busy");
        idle_state(conn, &Config::default(), t0(), busy_from, &alive).unwrap()
    }

    fn reason(conn: &Connection, busy_from: Option<&str>) -> IdleReason {
        state(conn, busy_from).reason
    }

    fn observe_at(conn: &Connection, config: &Config, now: DateTime<Utc>) -> SpellChange {
        observe_with(conn, config, now, &alive).unwrap()
    }

    // --- busy ---

    #[test]
    fn a_running_root_or_child_run_is_busy() {
        let conn = setup_db();
        assert!(!busy(&conn), "an empty database is idle");
        run(&conn, "root", "ticket-to-pr", "running", None);
        assert!(busy(&conn), "a running root run");

        let conn = setup_db();
        run(&conn, "root", "ticket-to-pr", "running", None);
        run(&conn, "child", "iterate-pr", "running", Some("root"));
        assert!(busy(&conn), "a running child run");
    }

    #[test]
    fn a_run_started_by_hand_is_busy_with_no_queue_item() {
        let conn = setup_db();
        run(&conn, "by-hand", "my-flow", "running", None);
        assert!(queue::list_items(&conn).unwrap().is_empty());
        assert!(busy(&conn));
    }

    #[test]
    fn a_run_at_a_gate_or_held_on_a_usage_limit_is_not_busy() {
        let conn = setup_db();
        run(&conn, "gated", "my-flow", "waiting", None);
        gate(&conn, "g", "gated", "human_approval", "waiting");
        run(&conn, "limited", "my-flow", "failed", None);
        conn.execute(
            "UPDATE workflow_runs SET resume_after = '2026-01-01T05:00:00Z' WHERE id = 'limited'",
            [],
        )
        .unwrap();
        run(&conn, "done", "my-flow", "completed", None);
        assert!(!busy(&conn));
    }

    #[test]
    fn a_running_parent_whose_child_waits_is_not_busy() {
        let conn = setup_db();
        run(&conn, "root", "ticket-to-pr", "running", None);
        run(&conn, "mid", "iterate-pr", "running", Some("root"));
        run(&conn, "leaf", "review-pr", "waiting", Some("mid"));
        assert!(!busy(&conn), "a gate two levels down");

        let conn = setup_db();
        run(&conn, "root", "ticket-to-pr", "running", None);
        run(&conn, "held", "iterate-pr", "failed", Some("root"));
        conn.execute(
            "UPDATE workflow_runs SET resume_after = '2026-01-01T05:00:00Z' WHERE id = 'held'",
            [],
        )
        .unwrap();
        assert!(!busy(&conn), "a child held on a usage limit");

        // Work beside the waiting child counts.
        run(&conn, "beside", "review-pr", "running", Some("root"));
        assert!(busy(&conn));
    }

    #[test]
    fn a_dry_run_is_not_busy() {
        let conn = setup_db();
        run(&conn, "smoke", "ticket-to-pr", "running", None);
        conn.execute(
            "UPDATE workflow_runs SET dry_run = 1 WHERE id = 'smoke'",
            [],
        )
        .unwrap();
        assert!(!busy(&conn));
    }

    #[test]
    fn a_queue_item_starting_its_run_is_busy() {
        for state in [
            QueueState::Running,
            QueueState::Preparing,
            QueueState::Merging,
        ] {
            let conn = setup_db();
            let id = item(&conn, "1");
            set_state_at(&conn, &id, state, t0());
            assert!(busy(&conn), "{state} with no run yet");
        }

        // Once its run is there, the run decides.
        let conn = setup_db();
        let id = item(&conn, "1");
        run(&conn, "r", "ticket-to-pr", "pending", None);
        queue::edit_item(&conn, &id, |i| {
            i.state = QueueState::Running;
            i.workflow_run_id = Some("r".into());
        })
        .unwrap();
        assert!(busy(&conn), "its run is pending");
        conn.execute(
            "UPDATE workflow_runs SET status = 'waiting' WHERE id = 'r'",
            [],
        )
        .unwrap();
        assert!(!busy(&conn), "its run waits");
        conn.execute(
            "UPDATE workflow_runs SET status = 'running' WHERE id = 'r'",
            [],
        )
        .unwrap();
        assert!(busy(&conn), "its run runs");
    }

    // --- each reason ---

    #[test]
    fn needs_you_names_the_request_with_its_text() {
        let conn = setup_db();
        let failed = item(&conn, "8");
        park(
            &conn,
            &failed,
            "failed at verify: clippy found 2 warnings\nmore",
        );
        let got = state(&conn, None);
        assert_eq!(got.reason, IdleReason::NeedsYou);
        assert_eq!(got.title, "Idle \u{b7} needs you");
        assert_eq!(
            got.body,
            "test-repo#8 failed: failed at verify: clippy found 2 warnings."
        );
        assert_eq!(got.url, "https://github.com/o/r/issues/8");
        assert_eq!(got.details["request_kind"], "failed");
        assert_eq!(got.details["subject"], "test-repo#8");
        assert_eq!(got.details["waiting"], "0");
        assert_eq!(got.details["ticket_url"], "https://github.com/o/r/issues/8");
    }

    /// A run that failed outside the queue (#4637) names its error, as an item does.
    #[test]
    fn needs_you_names_a_failed_runs_error() {
        let conn = setup_db();
        crate::test_helpers::insert_test_wf_run(
            &conn,
            "r1",
            "release",
            "failed",
            Some("release not ready"),
        );
        let ended = t0().to_rfc3339();
        crate::test_helpers::set_test_wf_run_times(&conn, "r1", &ended, Some(&ended));
        let got = state(&conn, None);
        assert_eq!(got.reason, IdleReason::NeedsYou);
        assert_eq!(got.body, "r1 failed: release not ready.");
        assert_eq!(got.details["run_id"], "r1");
    }

    /// The key of the request's own `needs_you.waiting`, so Apple push can tell the idle alert
    /// and the request's alert are about one request (#4045).
    #[test]
    fn needs_you_names_the_key_of_its_request() {
        let conn = setup_db();
        let failed = item(&conn, "8");
        park(&conn, &failed, "failed at verify");
        let got = state(&conn, None);
        assert_eq!(got.details["request"], format!("item|{failed}|failed"));
    }

    #[test]
    fn a_request_in_an_agents_hands_isnt_the_reason() {
        let conn = setup_db();
        let failed = item(&conn, "8");
        park(&conn, &failed, "failed at verify");
        // An agent may retry it in `night`, and an agent's wait watches it.
        let checkout = tempfile::tempdir().unwrap();
        crate::test_helpers::let_agents_act(&conn, "r1", checkout.path());
        assert_eq!(
            reason(&conn, None),
            IdleReason::NeedsYou,
            "nobody watches it"
        );
        crate::queue::watch::watchers::start(
            &conn,
            crate::queue::Actor::Agent,
            RUNNER_PID,
            &[],
            &[],
            t0(),
        )
        .unwrap();
        let needs =
            crate::needs_you::needs_you_at(&conn, &Config::default(), t0(), &alive).unwrap();
        assert!(needs.requests[0].handling.in_agent_hands, "{needs:?}");
        assert_ne!(reason(&conn, None), IdleReason::NeedsYou);
    }

    #[test]
    fn needs_you_for_a_gate_says_what_it_asks() {
        let conn = setup_db();
        run(&conn, "g1", "my-flow", "waiting", None);
        gate(&conn, "g1-gate", "g1", "human_approval", "waiting");
        let got = state(&conn, None);
        assert_eq!(got.reason, IdleReason::NeedsYou);
        assert_eq!(got.body, "g1 gate: Answer the gate the run waits at.");
        assert_eq!(got.details["run_id"], "g1");
    }

    #[test]
    fn needs_you_names_the_request_that_blocks_the_most_items() {
        let conn = setup_db();
        // The oldest request blocks one item; a newer one blocks three.
        let old = item(&conn, "1");
        let new = item(&conn, "2");
        queue::park_item(&conn, &old, "boom", ParkedFrom::Run, None, None, None).unwrap();
        queue::park_item(&conn, &new, "bang", ParkedFrom::Run, None, None, None).unwrap();
        let on_old = item(&conn, "3");
        park_on(&conn, &on_old, &old);
        for n in ["4", "5", "6"] {
            let id = item(&conn, n);
            park_on(&conn, &id, &new);
        }
        let got = state(&conn, None);
        assert_eq!(got.details["subject"], "test-repo#2");
        assert_eq!(got.details["waiting"], "3");
        assert_eq!(
            got.body,
            "test-repo#2 failed: bang. 3 more tickets wait on it."
        );
    }

    #[test]
    fn needs_you_with_no_items_waiting_names_the_oldest_request() {
        let conn = setup_db();
        let first = item(&conn, "1");
        let second = item(&conn, "2");
        park(&conn, &first, "first");
        park(&conn, &second, "second");
        let needs = crate::needs_you::needs_you(&conn, &Config::default()).unwrap();
        let oldest = needs.requests[0].subject_label();
        assert_eq!(state(&conn, None).details["subject"], oldest);
        assert_eq!(state(&conn, None).details["waiting"], "0");
    }

    #[test]
    fn a_title_is_the_short_reason_after_the_idle_prefix() {
        for r in [
            IdleReason::NeedsYou,
            IdleReason::QueueDone,
            IdleReason::UsageLimit,
            IdleReason::RunnerStopped,
            IdleReason::NothingToDo,
        ] {
            assert_eq!(r.title(), format!("Idle \u{b7} {}", r.short()));
        }
    }

    #[test]
    fn an_unreadable_stored_spell_counts_as_none() {
        let conn = crate::test_helpers::create_test_conn();
        conn.execute(
            "INSERT OR REPLACE INTO _conductor_meta (key, value) VALUES (?1, '{not json')",
            [SPELL_KEY],
        )
        .unwrap();
        assert_eq!(read_spell(&conn).unwrap(), SpellRecord::default());
    }

    #[test]
    fn a_poll_that_changes_nothing_writes_nothing() {
        let conn = crate::test_helpers::create_test_conn();
        let config = Config::default();
        let t = t0();
        observe_with(&conn, &config, t, &|_| false).unwrap();
        let stored = read_spell(&conn).unwrap();
        // A write would rewrite `checked_at`; one second later no refresh is due.
        let later = t + Duration::seconds(1);
        let change = observe_with(&conn, &config, later, &|_| false).unwrap();
        assert!(matches!(change, SpellChange::None));
        assert_eq!(read_spell(&conn).unwrap(), stored);
    }

    #[test]
    fn queue_done_counts_the_items_finished_since_the_busy_stretch() {
        let conn = setup_db();
        let busy_from = secs(-600);
        let before = item_on(&conn, "1", "release/1.4.0");
        set_state_at(&conn, &before, QueueState::Merged, secs(-3600));
        for n in ["2", "3", "4"] {
            let id = item_on(&conn, n, "release/1.4.0");
            set_state_at(&conn, &id, QueueState::Merged, secs(-60));
        }
        let from = busy_from.to_rfc3339();
        let got = state(&conn, Some(&from));
        assert_eq!(got.reason, IdleReason::QueueDone);
        assert_eq!(got.title, "Idle \u{b7} queue done");
        assert_eq!(got.body, "1.4.0: 3 merged.");
        assert_eq!(got.details["milestone"], "1.4.0");
        assert_eq!(got.details["merged"], "3");
        assert_eq!(got.details["failed"], "0");

        // A parked item counts as failed. (It is a person request too, which comes first in
        // the reason, so count it through `queue_done` itself.)
        let parked = item_on(&conn, "5", "release/1.4.0");
        park(&conn, &parked, "boom");
        let live = list_live_items(&conn).unwrap();
        let done = queue_done(&conn, &live, Some(&from)).unwrap().unwrap();
        assert_eq!((done.merged, done.failed), (3, 1));

        // Nothing finished since the busy stretch began: not done.
        let later = secs(-10).to_rfc3339();
        assert_ne!(reason(&conn, Some(&later)), IdleReason::QueueDone);
        // With no busy stretch known, nothing says the queue just finished.
        assert_ne!(reason(&conn, None), IdleReason::QueueDone);
    }

    #[test]
    fn queue_done_without_a_milestone_says_only_the_counts() {
        let conn = setup_db();
        let a = item_on(&conn, "1", "main");
        let b = item_on(&conn, "2", "release/1.4.0");
        set_state_at(&conn, &a, QueueState::Merged, secs(-60));
        set_state_at(&conn, &b, QueueState::Merged, secs(-60));
        let from = secs(-600).to_rfc3339();
        let got = state(&conn, Some(&from));
        assert_eq!(got.body, "2 merged.");
        assert!(!got.details.contains_key("milestone"));
    }

    #[test]
    fn usage_limit_gives_the_reset_of_a_held_run_or_the_runners_hold() {
        let conn = setup_db();
        run(&conn, "limited", "my-flow", "failed", None);
        conn.execute(
            "UPDATE workflow_runs SET resume_after = '2026-01-01T05:00:00Z' WHERE id = 'limited'",
            [],
        )
        .unwrap();
        let got = state(&conn, None);
        assert_eq!(got.reason, IdleReason::UsageLimit);
        assert_eq!(got.title, "Idle \u{b7} usage limit");
        assert_eq!(got.details["resets_at"], "2026-01-01T05:00:00Z");
        assert_eq!(
            got.body,
            format!("Resumes at {}.", local_time("2026-01-01T05:00:00Z"))
        );

        // The live runner holds the queued items.
        let conn = setup_db();
        item(&conn, "1");
        runner(&conn);
        let until = t0() + Duration::minutes(30);
        queue::seed_usage_hold(&conn, until, "the window is full");
        let got = state(&conn, None);
        assert_eq!(got.reason, IdleReason::UsageLimit);
        assert_eq!(got.details["resets_at"], until.to_rfc3339());
    }

    #[test]
    fn runner_stopped_says_why() {
        // No runner.
        let conn = setup_db();
        item(&conn, "1");
        let got = state(&conn, None);
        assert_eq!(got.reason, IdleReason::RunnerStopped);
        assert_eq!(got.title, "Idle \u{b7} queue stopped");
        assert_eq!(got.body, "The runner exited.");

        // Its last error.
        queue::seed_runner_error(&conn, "the base branch is gone");
        let got = state(&conn, None);
        assert_eq!(got.body, "The runner exited: the base branch is gone.");
        assert_eq!(got.details["stop_reason"], "the base branch is gone");

        // Stopped on purpose.
        queue::runner::request_stop_at(&conn, t0()).unwrap();
        let got = state(&conn, None);
        assert_eq!(
            got.body,
            "The runner exited: stopped with `conductor queue stop`."
        );

        // A live runner, but the queue is paused.
        let conn = setup_db();
        item(&conn, "1");
        runner(&conn);
        let request = PauseRequest {
            reason: Some("lunch".into()),
            ..PauseRequest::default()
        };
        queue::pause_queue(&conn, &request, t0()).unwrap();
        let got = state(&conn, None);
        assert_eq!(got.reason, IdleReason::RunnerStopped);
        assert_eq!(got.body, "The queue is paused: lunch.");
    }

    #[test]
    fn nothing_to_do_with_an_empty_queue_or_items_that_wait() {
        let conn = setup_db();
        let got = state(&conn, None);
        assert_eq!(got.reason, IdleReason::NothingToDo);
        assert_eq!(got.title, "Idle \u{b7} nothing to do");
        assert_eq!(got.body, "The queue is empty and nothing is running.");
        assert!(got.details.is_empty());
        assert_eq!(got.url, "");

        // Items wait with a live runner, for something that isn't a person or a usage reset.
        item(&conn, "1");
        runner(&conn);
        let got = state(&conn, None);
        assert_eq!(got.reason, IdleReason::NothingToDo);
        assert_eq!(got.body, "Nothing is running; 1 queued item waits.");
    }

    #[test]
    fn the_url_is_the_web_url_when_there_is_no_ticket() {
        let conn = setup_db();
        let mut config = Config::default();
        config.notifications.web_url = Some("https://conductor.example".into());
        let got = idle_state(&conn, &config, t0(), None, &alive).unwrap();
        assert_eq!(got.url, "https://conductor.example");
    }

    // --- the order ---

    #[test]
    fn needs_you_comes_before_queue_done() {
        let conn = setup_db();
        let merged = item(&conn, "1");
        set_state_at(&conn, &merged, QueueState::Merged, secs(-60));
        let failed = item(&conn, "2");
        park(&conn, &failed, "boom");
        let from = secs(-600).to_rfc3339();
        assert_eq!(reason(&conn, Some(&from)), IdleReason::NeedsYou);
    }

    #[test]
    fn queue_done_comes_before_usage_limit() {
        let conn = setup_db();
        let merged = item(&conn, "1");
        set_state_at(&conn, &merged, QueueState::Merged, secs(-60));
        run(&conn, "limited", "my-flow", "failed", None);
        conn.execute(
            "UPDATE workflow_runs SET resume_after = '2026-01-01T05:00:00Z' WHERE id = 'limited'",
            [],
        )
        .unwrap();
        let from = secs(-600).to_rfc3339();
        assert_eq!(reason(&conn, Some(&from)), IdleReason::QueueDone);
        assert_eq!(reason(&conn, None), IdleReason::UsageLimit);
    }

    #[test]
    fn usage_limit_comes_before_runner_stopped() {
        let conn = setup_db();
        item(&conn, "1");
        assert_eq!(reason(&conn, None), IdleReason::RunnerStopped);
        run(&conn, "limited", "my-flow", "failed", None);
        conn.execute(
            "UPDATE workflow_runs SET resume_after = '2026-01-01T05:00:00Z' WHERE id = 'limited'",
            [],
        )
        .unwrap();
        assert_eq!(reason(&conn, None), IdleReason::UsageLimit);
    }

    #[test]
    fn runner_stopped_comes_before_nothing_to_do() {
        let conn = setup_db();
        item(&conn, "1");
        runner(&conn);
        assert_eq!(reason(&conn, None), IdleReason::NothingToDo);
        queue::stop_seeded_runner(&conn);
        assert_eq!(reason(&conn, None), IdleReason::RunnerStopped);
    }

    // --- the spell ---

    #[test]
    fn a_spell_opens_only_after_idle_after() {
        let conn = setup_db();
        let config = config(180);
        assert_eq!(observe_at(&conn, &config, secs(0)), SpellChange::None);
        assert_eq!(observe_at(&conn, &config, secs(179)), SpellChange::None);
        assert_eq!(
            read_idle_with(&conn, &config, secs(179), false, &alive).unwrap(),
            IdleStatus::not_idle(),
            "idle for less than idle_after is not idle"
        );
        let SpellChange::Opened { since, state } = observe_at(&conn, &config, secs(180)) else {
            panic!("the spell opens at idle_after");
        };
        assert_eq!(since, secs(0).to_rfc3339());
        assert_eq!(state.reason, IdleReason::NothingToDo);
        assert_eq!(read_spell(&conn).unwrap().since, Some(since));
    }

    #[test]
    fn a_busy_moment_inside_the_window_starts_it_over() {
        let conn = setup_db();
        let config = config(180);
        observe_at(&conn, &config, secs(0));
        run(&conn, "r", "my-flow", "running", None);
        assert_eq!(observe_at(&conn, &config, secs(100)), SpellChange::None);
        conn.execute(
            "UPDATE workflow_runs SET status = 'completed' WHERE id = 'r'",
            [],
        )
        .unwrap();
        assert_eq!(observe_at(&conn, &config, secs(110)), SpellChange::None);
        assert_eq!(
            observe_at(&conn, &config, secs(180)),
            SpellChange::None,
            "the window began again at 110"
        );
        let SpellChange::Opened { since, .. } = observe_at(&conn, &config, secs(290)) else {
            panic!("opens 180 s after the busy moment");
        };
        assert_eq!(since, secs(110).to_rfc3339());
    }

    #[test]
    fn since_stays_through_the_spell_and_a_reason_change() {
        let conn = setup_db();
        let config = config(0);
        let SpellChange::Opened { since, state } = observe_at(&conn, &config, secs(0)) else {
            panic!("idle_after 0 opens at once");
        };
        assert_eq!(state.reason, IdleReason::NothingToDo);
        let failed = item(&conn, "1");
        park(&conn, &failed, "boom");
        for n in [5, 60, 600] {
            assert_eq!(observe_at(&conn, &config, secs(n)), SpellChange::None);
            let status = read_idle_with(&conn, &config, secs(n), false, &alive).unwrap();
            assert_eq!(status.since.as_deref(), Some(since.as_str()));
        }
        let status = read_idle_with(&conn, &config, secs(600), false, &alive).unwrap();
        assert_eq!(status.reason, Some(IdleReason::NeedsYou));
    }

    #[test]
    fn a_spell_closes_once_when_work_starts() {
        let conn = setup_db();
        let config = config(0);
        let SpellChange::Opened { since, .. } = observe_at(&conn, &config, secs(0)) else {
            panic!("opens");
        };
        run(&conn, "r", "my-flow", "running", None);
        assert_eq!(
            observe_at(&conn, &config, secs(30)),
            SpellChange::Closed {
                since,
                ended: secs(30).to_rfc3339()
            }
        );
        assert_eq!(observe_at(&conn, &config, secs(32)), SpellChange::None);
        let record = read_spell(&conn).unwrap();
        assert_eq!(record.since, None);
        assert_eq!(record.busy_from, Some(secs(30).to_rfc3339()));
        assert_eq!(
            read_idle_with(&conn, &config, secs(32), false, &alive).unwrap(),
            IdleStatus::not_idle()
        );
    }

    #[test]
    fn the_spell_outlives_a_new_connection() {
        let (db, first) = crate::test_helpers::TestDb::open();
        let config = config(0);
        let since = {
            let conn = first;
            match observe_at(&conn, &config, secs(0)) {
                SpellChange::Opened { since, .. } => since,
                other => panic!("{other:?}"),
            }
        };
        // Another process, or the server after a restart.
        let conn = crate::db::open_database(db.path()).unwrap();
        assert_eq!(observe_at(&conn, &config, secs(60)), SpellChange::None);
        let status = read_idle_with(&conn, &config, secs(60), false, &alive).unwrap();
        assert_eq!(status.since, Some(since));
    }

    #[test]
    fn queue_done_counts_from_the_busy_stretch_before_the_spell() {
        let conn = setup_db();
        let config = config(0);
        let id = item(&conn, "1");
        set_state_at(&conn, &id, QueueState::Running, secs(0));
        observe_at(&conn, &config, secs(0));
        assert_eq!(
            read_spell(&conn).unwrap().busy_from,
            Some(secs(0).to_rfc3339())
        );
        set_state_at(&conn, &id, QueueState::Merged, secs(50));
        let SpellChange::Opened { state, .. } = observe_at(&conn, &config, secs(60)) else {
            panic!("opens");
        };
        assert_eq!(state.reason, IdleReason::QueueDone);
        assert_eq!(state.body, "1 merged.");
    }

    #[test]
    fn a_poll_that_changes_nothing_writes_only_every_ten_seconds() {
        let conn = setup_db();
        let config = config(180);
        observe_at(&conn, &config, secs(0));
        observe_at(&conn, &config, secs(5));
        assert_eq!(
            read_spell(&conn).unwrap().checked_at,
            Some(secs(0).to_rfc3339())
        );
        observe_at(&conn, &config, secs(10));
        assert_eq!(
            read_spell(&conn).unwrap().checked_at,
            Some(secs(10).to_rfc3339())
        );
    }

    #[test]
    fn with_no_poller_the_fallback_gives_the_live_state() {
        let conn = setup_db();
        let config = config(180);
        let failed = item(&conn, "1");
        park(&conn, &failed, "boom");
        // Nothing ever polled.
        assert_eq!(
            read_idle_with(&conn, &config, secs(0), false, &alive).unwrap(),
            IdleStatus::not_idle()
        );
        let got = read_idle_with(&conn, &config, secs(0), true, &alive).unwrap();
        assert!(got.idle);
        assert_eq!(got.reason, Some(IdleReason::NeedsYou));

        // A poller keeps the record: its window holds.
        observe_at(&conn, &config, secs(0));
        assert_eq!(
            read_idle_with(&conn, &config, secs(30), true, &alive).unwrap(),
            IdleStatus::not_idle()
        );
        // The poller went away a minute ago.
        let got = read_idle_with(&conn, &config, secs(61), true, &alive).unwrap();
        assert!(got.idle);
        assert_eq!(got.since, Some(secs(0).to_rfc3339()));

        // Busy is never idle.
        run(&conn, "r", "my-flow", "running", None);
        assert_eq!(
            read_idle_with(&conn, &config, secs(61), true, &alive).unwrap(),
            IdleStatus::not_idle()
        );
    }

    #[test]
    fn an_idle_status_serializes_only_its_keys() {
        assert_eq!(
            serde_json::to_value(IdleStatus::not_idle()).unwrap(),
            serde_json::json!({"idle": false})
        );
        let conn = setup_db();
        let state = state(&conn, None);
        let v = serde_json::to_value(IdleStatus::in_spell(T0_SINCE.into(), state)).unwrap();
        assert_eq!(v["idle"], true);
        assert_eq!(v["since"], T0_SINCE);
        assert_eq!(v["reason"], "nothing_to_do");
        assert_eq!(v["title"], "Idle \u{b7} nothing to do");
        assert_eq!(v["details"], serde_json::json!({}));
    }

    const T0_SINCE: &str = "2026-01-01T00:00:00+00:00";

    #[test]
    fn the_spell_is_one_key_of_conductor_meta() {
        let conn = setup_db();
        observe_at(&conn, &config(0), secs(0));
        let stored: String = conn
            .query_row(
                "SELECT value FROM _conductor_meta WHERE key = 'conductor_idle_spell'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let record: SpellRecord = serde_json::from_str(&stored).unwrap();
        assert_eq!(record.since, Some(secs(0).to_rfc3339()));
        // One that can't be read counts as none.
        conn.execute(
            "UPDATE _conductor_meta SET value = 'garbage' WHERE key = 'conductor_idle_spell'",
            [],
        )
        .unwrap();
        assert_eq!(read_spell(&conn).unwrap(), SpellRecord::default());
    }

    #[test]
    fn short_reason_takes_the_first_line_and_cuts_it() {
        assert_eq!(short_reason("\n  boom \nmore").as_deref(), Some("boom"));
        assert_eq!(short_reason("  \n "), None);
        let long = "x".repeat(300);
        assert_eq!(
            short_reason(&long).unwrap().chars().count(),
            REASON_CHARS + 1
        );
    }
}
