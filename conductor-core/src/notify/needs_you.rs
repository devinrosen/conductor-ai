//! `needs_you.waiting` and `needs_you.done` (#4473): tell a person only of what no agent is
//! handling, once per request, and once more when it is gone.
//!
//! The TUI and the API server's pollers call [`NeedsYouNotifier::poll`]. Each poll reads every
//! request [`crate::needs_you`] lists, with whether it is in an agent's hands
//! ([`crate::queue::watch::hands`]), and the watch mode's `notify`:
//!
//! - `unhandled`: a request that isn't in an agent's hands fires `needs_you.waiting`;
//! - `all`: every request does, at once;
//! - `none`: none does. When such a mode ends, one `needs_you.waiting` with `kind` `summary` and a
//!   `count` says how many requests wait, and none fires when nothing waits.
//!
//! A request whose claim lasts (a `queue fixing` mark) needs no person yet, so it waits.
//!
//! A run that failed outside the queue (#4637) fires neither event and isn't in a summary's count:
//! `workflow_run.failed` tells of it.
//!
//! `needs_you_notices` (migration 119) holds each request told of. Its row is claimed by one
//! process only, so a request fires once with several conductor processes and after a restart. A
//! request told of that is no longer listed fires `needs_you.done` once, from the process that
//! marks its row; one never told of has no row, so it never fires `needs_you.done`. All SQL on the
//! table is here.

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

use chrono::{DateTime, Duration, SecondsFormat, Utc};
use runkon_notify::{DedupStore, Event, Severity};
use rusqlite::{named_params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use crate::config::Config;
use crate::db::query_collect;
use crate::error::{ConductorError, Result};
use crate::needs_you::{try_needs_you_in_mode, NeedsYouEntry};
use crate::queue::watch::{current_mode, NotifyMode, WatchModeStatus, OFF};
use crate::waits::{PersonRequestKind, Subject};

use super::{
    catalog, notification_sink_configured, try_claim_notification, NotifyHooks, NotifyHooksExt as _,
};

/// `notification_log.event_type` for hook delivery of `needs_you.waiting`.
pub const NEEDS_YOU_WAITING_EVENT_TYPE: &str = "needs_you_waiting";
/// `notification_log.event_type` for hook delivery of `needs_you.done`.
pub const NEEDS_YOU_DONE_EVENT_TYPE: &str = "needs_you_done";
/// `notification_log.event_type` of the claim of a mode's end, which one process wins.
const MODE_END_CLAIM_TYPE: &str = "needs_you_mode_end";
/// The `_conductor_meta` key of the last watch mode a poll saw.
const LAST_MODE_KEY: &str = "needs_you_notify_mode";
/// The `kind` of the notice at the end of a mode with `notify = none`.
pub const SUMMARY_KIND: &str = "summary";
/// A request's notice is pruned this long after it was done.
const KEEP_DONE_DAYS: i64 = 7;
/// The shortest time between two polls that read the requests.
const DEFAULT_MIN_INTERVAL_SECS: i64 = 10;

/// What a poll fired, for the caller's log and the tests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NeedsYouFired {
    /// `needs_you.waiting` or `needs_you.done`.
    pub event: &'static str,
    /// The request's key, or `summary|<mode>` for the summary.
    pub key: String,
    pub left_by_agent: bool,
    /// The summary's count.
    pub count: Option<usize>,
}

/// The key of `entry`'s request, the same in every poll and process: its gate's step, the agent
/// run that asks, the run of a script that waits and when its wait started, else the subject and
/// the kind.
pub fn request_key(entry: &NeedsYouEntry) -> String {
    let request = &entry.request;
    if let Some(gate) = &request.gate {
        return format!("gate|{}", gate.step_id);
    }
    // One key for each wait (#4616): the same wait sent again keeps its start, a new message is a
    // new wait with a new start.
    if request.kind == PersonRequestKind::ScriptWait {
        if let Some(Subject::Run { id }) = &request.asker {
            return format!("script_wait|{id}|{}", request.since);
        }
    }
    // A session's permission request has the key of a question (#4802): both name the agent run
    // that asks, so a request told of before it had its own kind isn't told of again.
    if matches!(
        request.kind,
        PersonRequestKind::Question | PersonRequestKind::Permission
    ) {
        let asker = match (&request.asker, &request.subject) {
            (Some(Subject::AgentRun { id }), _) | (_, Subject::AgentRun { id }) => Some(id),
            _ => None,
        };
        if let Some(id) = asker {
            return format!("question|{id}");
        }
    }
    let kind = request.kind.as_str();
    match &request.subject {
        Subject::QueueItem { id } => format!("item|{id}|{kind}"),
        Subject::Run { id } => format!("run|{id}|{kind}"),
        Subject::AgentRun { id } => format!("agent_run|{id}|{kind}"),
        Subject::Branch { repo_id, base } => format!("branch|{repo_id}|{base}|{kind}"),
    }
}

/// A failed queue item that an agent left, for `conductor notify test` (a synthetic event).
pub(crate) fn sample_entry(ticket_url: &str, run_id: &str) -> NeedsYouEntry {
    use crate::needs_you::RequestAbout;
    use crate::queue::watch::{AgentHandling, HandlingReason};
    use crate::waits::PersonRequest;
    NeedsYouEntry {
        request: PersonRequest::new(
            PersonRequestKind::Failed,
            Subject::QueueItem {
                id: "test-item-0000000000000000000".into(),
            },
            None,
            "2026-01-01T00:00:00Z".into(),
            Vec::new(),
            None,
        ),
        about: RequestAbout {
            repo: Some("test-repo".into()),
            ticket: Some("42".into()),
            title: Some("Test ticket".into()),
            url: Some(ticket_url.to_string()),
            workflow: Some("ticket-to-pr".into()),
            run_id: Some(run_id.to_string()),
            pr_number: None,
            run_error: None,
        },
        handling: AgentHandling {
            left_by_agent: true,
            ..AgentHandling::persons(HandlingReason::TimedOut)
        },
    }
}

/// Whether `entry` is a run that failed outside the queue, which `workflow_run.failed` tells of.
fn is_failed_run(entry: &NeedsYouEntry) -> bool {
    entry.request.kind == PersonRequestKind::Failed
        && matches!(entry.request.subject, Subject::Run { .. })
}

fn rfc3339(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Secs, true)
}

/// The fields of `entry`'s `needs_you.waiting`, without `timestamp`.
fn waiting_fields(entry: &NeedsYouEntry, key: &str, web_url: &str) -> BTreeMap<String, String> {
    let request = &entry.request;
    let about = &entry.about;
    let label = entry.subject_label();
    let mut fields = BTreeMap::new();
    let mut put = |k: &str, v: String| {
        fields.insert(k.to_string(), v);
    };
    put("kind", request.kind.as_str().to_string());
    put("label", label.clone());
    put("title", waiting_title(request.kind.label(), &label));
    put("body", waiting_body(entry, &label));
    put(
        "url",
        about.url.clone().unwrap_or_else(|| web_url.to_string()),
    );
    put("left_by_agent", entry.handling.left_by_agent.to_string());
    put("key", key.to_string());
    if let Some(repo) = &about.repo {
        put("repo", repo.clone());
        // The key a repo's trusted hooks match on.
        put("repo_slug", repo.clone());
    }
    if let Some(ticket) = &about.ticket {
        put("ticket", ticket.clone());
    }
    if let Some(run_id) = &about.run_id {
        put("run_id", run_id.clone());
    }
    if let Some(gate) = &request.gate {
        put("gate_step_id", gate.step_id.clone());
    }
    fields
}

fn waiting_title(kind_label: &str, label: &str) -> String {
    format!("Needs you \u{b7} {kind_label}: {label}")
}

fn waiting_body(entry: &NeedsYouEntry, label: &str) -> String {
    let mut body = format!("{label}: {}", entry.request.asks);
    if entry.handling.left_by_agent {
        body.push_str(" An agent left it to you.");
    }
    body
}

/// An event of `kind` with `fields` and the `title`, `body` and `timestamp` fields every
/// `needs_you.*` event has.
fn event(
    kind: &str,
    severity: Severity,
    title: String,
    body: String,
    mut fields: BTreeMap<String, String>,
    now: DateTime<Utc>,
) -> Event {
    fields.insert("title".into(), title.clone());
    fields.insert("body".into(), body.clone());
    fields.insert("timestamp".into(), now.to_rfc3339());
    Event {
        kind: kind.into(),
        title,
        body,
        severity,
        fields: fields.into_iter().collect(),
    }
}

/// The `needs_you.waiting` event of `fields`.
fn waiting_event(fields: &BTreeMap<String, String>, now: DateTime<Utc>) -> Event {
    let text = |name: &str| fields.get(name).cloned().unwrap_or_default();
    event(
        catalog::NEEDS_YOU_WAITING,
        Severity::Warning,
        text("title"),
        text("body"),
        fields.clone(),
        now,
    )
}

/// The `needs_you.waiting` event of `entry`, keyed `key`, at `now`.
pub fn needs_you_waiting_event(
    entry: &NeedsYouEntry,
    key: &str,
    web_url: &str,
    now: DateTime<Utc>,
) -> Event {
    waiting_event(&waiting_fields(entry, key, web_url), now)
}

/// The `needs_you.done` event of a request told of at `waiting_at` with the fields `fields`.
pub fn needs_you_done_event(
    fields: &BTreeMap<String, String>,
    waiting_at: &str,
    now: DateTime<Utc>,
) -> Event {
    let mut fields = fields.clone();
    let label = fields.get("label").cloned().unwrap_or_default();
    fields.insert("waiting_at".into(), waiting_at.to_string());
    event(
        catalog::NEEDS_YOU_DONE,
        Severity::Info,
        format!("Done \u{b7} {label}"),
        format!("{label} needs you no more."),
        fields,
        now,
    )
}

/// The summary at the end of the mode `mode`, with `notify = none`: `count` requests wait.
pub fn needs_you_summary_event(
    mode: &str,
    count: usize,
    web_url: &str,
    now: DateTime<Utc>,
) -> Event {
    let requests = if count == 1 {
        "1 request".to_string()
    } else {
        format!("{count} requests")
    };
    let fields: BTreeMap<String, String> = [
        ("kind", SUMMARY_KIND.to_string()),
        ("label", requests.clone()),
        ("url", web_url.to_string()),
        ("left_by_agent", "false".to_string()),
        ("key", format!("summary|{mode}")),
        ("count", count.to_string()),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v))
    .collect();
    event(
        catalog::NEEDS_YOU_WAITING,
        Severity::Warning,
        format!("Needs you \u{b7} {requests}"),
        format!("The watch mode `{mode}` ended: {requests} wait for you."),
        fields,
        now,
    )
}

// ---------------------------------------------------------------------------------------
// needs_you_notices
// ---------------------------------------------------------------------------------------

/// Claim the notice of the request `key`, told of at `waiting_at`: insert its row, or open again
/// a row that was done (the request came back). `true` for the one process that did.
fn claim_waiting(
    conn: &Connection,
    key: &str,
    kind: &str,
    fields: &BTreeMap<String, String>,
    left_by_agent: bool,
    now: DateTime<Utc>,
) -> Result<bool> {
    conn.execute(
        "DELETE FROM needs_you_notices WHERE done_at < :before",
        named_params! { ":before": rfc3339(now - Duration::days(KEEP_DONE_DAYS)) },
    )?;
    // `key`, `kind` and `left_by_agent` are columns, the one place they are kept: `open_notices`
    // adds them back.
    let stored: BTreeMap<&String, &String> = fields
        .iter()
        .filter(|(name, _)| !matches!(name.as_str(), "key" | "kind" | "left_by_agent"))
        .collect();
    let fields = serde_json::to_string(&stored).map_err(|e| {
        ConductorError::InvalidInput(format!("the fields of the notice of {key}: {e}"))
    })?;
    let changed = conn.execute(
        "INSERT INTO needs_you_notices (key, kind, fields, left_by_agent, waiting_at) \
         VALUES (:key, :kind, :fields, :left, :at) \
         ON CONFLICT(key) DO UPDATE SET kind = excluded.kind, fields = excluded.fields, \
         left_by_agent = excluded.left_by_agent, waiting_at = excluded.waiting_at, done_at = NULL \
         WHERE needs_you_notices.done_at IS NOT NULL",
        named_params! {
            ":key": key,
            ":kind": kind,
            ":fields": fields,
            ":left": left_by_agent,
            ":at": rfc3339(now),
        },
    )?;
    Ok(changed == 1)
}

/// Claim the notice of `entry`'s request `key`. The fields it is told of with and whether an
/// agent left it, for the one process that won the claim.
fn claim_told(
    conn: &Connection,
    key: &str,
    entry: &NeedsYouEntry,
    web_url: &str,
    now: DateTime<Utc>,
) -> Result<Option<(BTreeMap<String, String>, bool)>> {
    let fields = waiting_fields(entry, key, web_url);
    let left = entry.handling.left_by_agent;
    let kind = entry.request.kind.as_str();
    Ok(claim_waiting(conn, key, kind, &fields, left, now)?.then_some((fields, left)))
}

/// A request told of and not yet done: its key, fields and when it was told of. `kind` and
/// `left_by_agent` are the columns' values, which `fields` takes over.
struct OpenNotice {
    key: String,
    left_by_agent: bool,
    fields: BTreeMap<String, String>,
    waiting_at: String,
}

fn open_notices(conn: &Connection) -> Result<Vec<OpenNotice>> {
    query_collect(
        conn,
        "SELECT key, kind, fields, left_by_agent, waiting_at FROM needs_you_notices \
         WHERE done_at IS NULL",
        [],
        |r| {
            let key: String = r.get(0)?;
            let kind: String = r.get(1)?;
            let stored: String = r.get(2)?;
            let left_by_agent: bool = r.get(3)?;
            // A row that can't be read still gets its `needs_you.done`, with what the columns
            // and the key tell.
            let mut fields: BTreeMap<String, String> = serde_json::from_str(&stored)
                .unwrap_or_else(|e| {
                    tracing::warn!("the fields of the notice of {key} can't be read: {e}");
                    BTreeMap::new()
                });
            fields.insert("key".into(), key.clone());
            fields.insert("kind".into(), kind);
            fields.insert("left_by_agent".into(), left_by_agent.to_string());
            Ok(OpenNotice {
                key,
                left_by_agent,
                fields,
                waiting_at: r.get(4)?,
            })
        },
    )
}

/// Mark the notice of `key` done at `now`. `true` for the one process that did.
fn claim_done(conn: &Connection, key: &str, now: DateTime<Utc>) -> Result<bool> {
    let changed = conn.execute(
        "UPDATE needs_you_notices SET done_at = :at WHERE key = :key AND done_at IS NULL",
        named_params! { ":key": key, ":at": rfc3339(now) },
    )?;
    Ok(changed == 1)
}

/// A row of `needs_you_notices`, as Apple push reads it (#4045): the request's key, its kind,
/// the fields it was told of with, and when it was told of and done.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PushNotice {
    pub key: String,
    pub kind: String,
    /// The fields of its `needs_you.waiting`, with `key`, `kind` and `left_by_agent`.
    pub fields: BTreeMap<String, String>,
    pub waiting_at: String,
    pub done_at: Option<String>,
}

fn push_notice_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<PushNotice> {
    let key: String = r.get(0)?;
    let kind: String = r.get(1)?;
    let stored: String = r.get(2)?;
    let left_by_agent: bool = r.get(3)?;
    let mut fields: BTreeMap<String, String> = serde_json::from_str(&stored).unwrap_or_else(|e| {
        tracing::warn!("the fields of the notice of {key} can't be read: {e}");
        BTreeMap::new()
    });
    fields.insert("key".into(), key.clone());
    fields.insert("kind".into(), kind.clone());
    fields.insert("left_by_agent".into(), left_by_agent.to_string());
    Ok(PushNotice {
        key,
        kind,
        fields,
        waiting_at: r.get(4)?,
        done_at: r.get(5)?,
    })
}

/// The requests told of and not done yet, oldest first.
pub fn open_notices_for_push(conn: &Connection) -> Result<Vec<PushNotice>> {
    query_collect(
        conn,
        "SELECT key, kind, fields, left_by_agent, waiting_at, done_at FROM needs_you_notices \
         WHERE done_at IS NULL ORDER BY waiting_at",
        [],
        push_notice_from_row,
    )
}

/// The requests told of that were done at `since` or later, oldest first.
pub fn done_notices_since(conn: &Connection, since: DateTime<Utc>) -> Result<Vec<PushNotice>> {
    query_collect(
        conn,
        "SELECT key, kind, fields, left_by_agent, waiting_at, done_at FROM needs_you_notices \
         WHERE done_at >= :since ORDER BY done_at",
        named_params! { ":since": rfc3339(since) },
        push_notice_from_row,
    )
}

/// Whether the request `key` has a notice, open or done: a person was told of it.
pub fn has_notice(conn: &Connection, key: &str) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM needs_you_notices WHERE key = :key)",
        named_params! { ":key": key },
        |r| r.get(0),
    )?)
}

/// The iPhone app's target for everything that isn't one request: the queue.
pub const APP_QUEUE_TARGET: &str = "conductor://queue";

/// The iPhone app's target of the request `key` ([`request_key`]), whose run is `run_id`, for the
/// `url` of an Apple push (#4045):
///
/// - a queue item: `conductor://queue/items/<id>`;
/// - a gate: `conductor://runs/<run_id>/gates/<step_id>`;
/// - another request of a run: `conductor://runs/<run_id>`;
/// - a script that waits for a person: `conductor://runs/<run_id>` of the script's run;
/// - a question, and a Claude session's permission request: `conductor://agent-runs/<id>`;
/// - else, and for a gate with no run, [`APP_QUEUE_TARGET`].
pub fn app_target(key: &str, run_id: Option<&str>) -> String {
    let run_id = run_id.filter(|r| !r.is_empty());
    let mut parts = key.split('|');
    let (tag, id) = (parts.next(), parts.next().filter(|id| !id.is_empty()));
    match (tag, id) {
        (Some("item"), Some(id)) => format!("conductor://queue/items/{id}"),
        (Some("gate"), Some(step)) => match run_id {
            Some(run) => format!("conductor://runs/{run}/gates/{step}"),
            None => APP_QUEUE_TARGET.to_string(),
        },
        (Some("run" | "script_wait"), Some(id)) => format!("conductor://runs/{id}"),
        (Some("question" | "agent_run"), Some(id)) => format!("conductor://agent-runs/{id}"),
        _ => APP_QUEUE_TARGET.to_string(),
    }
}

// ---------------------------------------------------------------------------------------
// The mode's end
// ---------------------------------------------------------------------------------------

/// The watch mode a poll last saw: this time it is in force, and its `notify`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct SeenMode {
    /// `off`, or `<mode>|<set_at>`.
    instance: String,
    mode: String,
    notify: NotifyMode,
}

fn seen_mode(conn: &Connection, mode: &WatchModeStatus) -> Result<SeenMode> {
    let set_at = crate::queue::watch::modes::current_set_at(conn, mode)?;
    let instance = match set_at {
        Some(set_at) if mode.mode != OFF => format!("{}|{set_at}", mode.mode),
        _ => OFF.to_string(),
    };
    Ok(SeenMode {
        instance,
        mode: mode.mode.clone(),
        notify: mode.notify,
    })
}

fn read_last_mode(conn: &Connection) -> Result<Option<SeenMode>> {
    let value: Option<String> = conn
        .query_row(
            "SELECT value FROM _conductor_meta WHERE key = :key",
            named_params! { ":key": LAST_MODE_KEY },
            |r| r.get(0),
        )
        .optional()?;
    Ok(value.and_then(|v| match serde_json::from_str(&v) {
        Ok(seen) => Some(seen),
        Err(e) => {
            tracing::warn!("the last watch mode a poll saw can't be read ({e}): it is seen as new");
            None
        }
    }))
}

fn write_last_mode(conn: &Connection, seen: &SeenMode) -> Result<()> {
    let value = serde_json::to_string(seen)
        .map_err(|e| ConductorError::InvalidInput(format!("the last watch mode seen: {e}")))?;
    conn.execute(
        "INSERT OR REPLACE INTO _conductor_meta (key, value) VALUES (:key, :value)",
        named_params! { ":key": LAST_MODE_KEY, ":value": value },
    )?;
    Ok(())
}

// ---------------------------------------------------------------------------------------
// The notifier
// ---------------------------------------------------------------------------------------

/// Fires `needs_you.waiting` and `needs_you.done`, and remembers the requests it knows a notice
/// of, so that a steady poll writes nothing.
#[derive(Debug)]
pub struct NeedsYouNotifier {
    /// The keys of the requests with an open notice.
    told: HashSet<String>,
    last_poll: Option<DateTime<Utc>>,
    min_interval: Duration,
}

impl Default for NeedsYouNotifier {
    fn default() -> Self {
        Self::new()
    }
}

impl NeedsYouNotifier {
    pub fn new() -> Self {
        NeedsYouNotifier {
            told: HashSet::new(),
            last_poll: None,
            min_interval: Duration::seconds(DEFAULT_MIN_INTERVAL_SECS),
        }
    }

    /// With polls at most every `interval`: a poll sooner does nothing.
    pub fn with_min_interval(mut self, interval: Duration) -> Self {
        self.min_interval = interval;
        self
    }

    /// Fire for what changed at `now`. With no notification sink configured, and no
    /// `[notifications.apns]` (whose pushes follow the notices), it does nothing. A
    /// failed read is logged and fires nothing, so a request is never told of as gone by mistake.
    pub fn poll(
        &mut self,
        conn: &Connection,
        config: &Config,
        hooks: NotifyHooks<'_>,
        dedup_store: Arc<dyn DedupStore>,
        now: DateTime<Utc>,
    ) -> Vec<NeedsYouFired> {
        self.poll_with(
            conn,
            config,
            hooks,
            dedup_store,
            now,
            &crate::process_utils::pid_is_alive,
        )
    }

    /// [`Self::poll`], with `alive` deciding whether a recorded wait's process is alive.
    pub fn poll_with(
        &mut self,
        conn: &Connection,
        config: &Config,
        hooks: NotifyHooks<'_>,
        dedup_store: Arc<dyn DedupStore>,
        now: DateTime<Utc>,
        alive: &dyn Fn(u32) -> bool,
    ) -> Vec<NeedsYouFired> {
        // Apple push reads the notices this writes, so it is a sink of its own (#4045).
        if !notification_sink_configured(&config.notifications, hooks)
            && config.notifications.apns.is_none()
        {
            return Vec::new();
        }
        if self
            .last_poll
            .is_some_and(|last| now >= last && now - last < self.min_interval)
        {
            return Vec::new();
        }
        self.last_poll = Some(now);
        match self.try_poll(conn, config, hooks, dedup_store, now, alive) {
            Ok(fired) => fired,
            Err(e) => {
                tracing::warn!("needs_you notice poll failed: {e}");
                Vec::new()
            }
        }
    }

    fn try_poll(
        &mut self,
        conn: &Connection,
        config: &Config,
        hooks: NotifyHooks<'_>,
        dedup_store: Arc<dyn DedupStore>,
        now: DateTime<Utc>,
        alive: &dyn Fn(u32) -> bool,
    ) -> Result<Vec<NeedsYouFired>> {
        let mode = current_mode(conn, &config.watch_modes(), now)?;
        let mut needs = try_needs_you_in_mode(conn, config, &mode, now, alive)?;
        needs.requests.retain(|entry| !is_failed_run(entry));
        let web_url = config.notifications.web_url.clone().unwrap_or_default();
        let fire = |event: &Event, key: &str, event_type: &str| {
            hooks
                .runner_for(conn, event)
                .with_dedup_store(dedup_store.clone())
                .fire_with_dedup(event, key, event_type);
        };
        let mut fired = Vec::new();
        let entries: Vec<(String, &NeedsYouEntry)> = needs
            .requests
            .iter()
            .map(|entry| (request_key(entry), entry))
            .collect();

        // The end of a mode with `notify = none`: one summary of what waits. The claim of the
        // end, the claim of each request and the last mode are written in one transaction: an
        // error partway rolls all of it back, and the next poll tries again. What is told, and
        // the summary, follow the commit.
        let seen = seen_mode(conn, &mode)?;
        let last = read_last_mode(conn)?;
        if last.as_ref() != Some(&seen) {
            let ended = last
                .as_ref()
                .filter(|last| last.instance != seen.instance && last.notify == NotifyMode::None);
            let tx = crate::db::immediate(conn)?;
            let mut summary: Option<(&SeenMode, Vec<String>)> = None;
            if let Some(last) = ended {
                let claim = format!("{MODE_END_CLAIM_TYPE}|{}", last.instance);
                if try_claim_notification(&tx, &claim, MODE_END_CLAIM_TYPE)? {
                    let mut told = Vec::new();
                    for (key, entry) in &entries {
                        if !entry.request.needs_person_at(now) || entry.handling.in_agent_hands {
                            continue;
                        }
                        // The summary is its notice: it isn't told of again on its own.
                        if claim_told(&tx, key, entry, &web_url, now)?.is_some() {
                            told.push(key.clone());
                        }
                    }
                    summary = Some((last, told));
                }
            }
            write_last_mode(&tx, &seen)?;
            tx.commit().inspect_err(|e| {
                tracing::warn!("the watch mode {} isn't remembered: {e}", seen.instance)
            })?;
            if let Some((last, told)) = summary.filter(|(_, told)| !told.is_empty()) {
                let count = told.len();
                self.told.extend(told);
                let event = needs_you_summary_event(&last.mode, count, &web_url, now);
                fire(
                    &event,
                    &format!("needs_you_summary|{}", last.instance),
                    NEEDS_YOU_WAITING_EVENT_TYPE,
                );
                fired.push(NeedsYouFired {
                    event: catalog::NEEDS_YOU_WAITING,
                    key: format!("summary|{}", last.mode),
                    left_by_agent: false,
                    count: Some(count),
                });
            }
        }

        // Waiting: what the mode lets through.
        for (key, entry) in &entries {
            if self.told.contains(key) || !entry.request.needs_person_at(now) {
                continue;
            }
            let tell = match mode.notify {
                NotifyMode::All => true,
                NotifyMode::Unhandled => !entry.handling.in_agent_hands,
                NotifyMode::None => false,
            };
            if !tell {
                continue;
            }
            if let Some((fields, left)) = claim_told(conn, key, entry, &web_url, now)? {
                let event = waiting_event(&fields, now);
                fire(
                    &event,
                    &format!("needs_you_waiting|{key}|{}", rfc3339(now)),
                    NEEDS_YOU_WAITING_EVENT_TYPE,
                );
                fired.push(NeedsYouFired {
                    event: catalog::NEEDS_YOU_WAITING,
                    key: key.clone(),
                    left_by_agent: left,
                    count: None,
                });
            }
            // Told of by this process or another one.
            self.told.insert(key.clone());
        }

        // Done: a request told of that is no longer listed.
        let listed: HashSet<&str> = entries.iter().map(|(key, _)| key.as_str()).collect();
        for notice in open_notices(conn)? {
            if listed.contains(notice.key.as_str()) {
                continue;
            }
            if claim_done(conn, &notice.key, now)? {
                let event = needs_you_done_event(&notice.fields, &notice.waiting_at, now);
                fire(
                    &event,
                    &format!("needs_you_done|{}|{}", notice.key, notice.waiting_at),
                    NEEDS_YOU_DONE_EVENT_TYPE,
                );
                fired.push(NeedsYouFired {
                    event: catalog::NEEDS_YOU_DONE,
                    key: notice.key.clone(),
                    left_by_agent: notice.left_by_agent,
                    count: None,
                });
            }
        }
        self.told.retain(|key| listed.contains(key.as_str()));
        Ok(fired)
    }
}

#[cfg(test)]
mod tests;
