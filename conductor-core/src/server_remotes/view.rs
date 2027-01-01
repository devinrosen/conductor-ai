//! Another server's queue and person requests, in the form the local commands have.
//!
//! The JSON passes through as it came: a field a newer server adds stays, and one an older server
//! lacks is absent. Only what is about agents on the other machine is taken out.

use std::path::Path;

use chrono::{DateTime, Utc};
use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::{Map, Value};

use super::client::{key_refused, Answer, CallError, Client, WRONG_SHAPE};
use super::{find, RemoteInfo};
use crate::error::{ConductorError, Result};
use crate::needs_you::NeedsYou;
use crate::queue::watch::WatchModeStatus;
use crate::queue::{QueuePause, RunnerStatus, StatusRow};

/// Where an answer came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteSource {
    pub name: String,
    pub url: String,
    /// The conductor release that server runs.
    pub release: String,
}

impl RemoteSource {
    /// `From studio (conductor 0.55.0)`.
    pub fn line(&self) -> String {
        format!("From {} (conductor {})", self.name, self.release)
    }

    /// The text form of its answer can't be made.
    fn unreadable(&self, what: &str) -> ConductorError {
        ConductorError::RemoteUnavailable(format!(
            "this conductor can't show {what} of {} (conductor {}) as text. Use --json, or \
             install the same version on both machines",
            self.name, self.release
        ))
    }
}

/// What a queue status asks another server for: the options of `queue status`. `--open` isn't
/// among them, since that server sends only the unfinished items.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RemoteStatusRequest {
    /// Only the items of these repos, by the names the answer has; every repo when empty.
    pub repos: Vec<String>,
    /// Only the items with this base branch.
    pub base: Option<String>,
    /// One short object per item.
    pub brief: bool,
    /// The finished items too, which is refused.
    pub all: bool,
}

/// Another server's queue.
#[derive(Debug, Clone)]
pub struct RemoteQueue {
    pub source: RemoteSource,
    /// What `queue status --json --open` prints there, without `agent_may`, `agent_handling` and
    /// `branch_suites`.
    pub json: Value,
    /// The items, for the text forms.
    rows: Vec<StatusRow>,
}

/// The parts of the text forms of `queue status`.
#[derive(Debug, Clone)]
pub struct RemoteQueueText {
    pub runner: RunnerStatus,
    /// `None` when the server doesn't say it.
    pub watch_mode: Option<WatchModeStatus>,
    pub rows: Vec<StatusRow>,
}

/// Another server's open person requests.
#[derive(Debug, Clone)]
pub struct RemoteNeedsYou {
    pub source: RemoteSource,
    /// What `needs-you --json` prints there.
    pub json: Value,
}

/// The queue of the server `name` of the list in `dir`, as `request` asks for it.
pub fn read_queue(
    dir: &Path,
    name: &str,
    request: &RemoteStatusRequest,
    now: DateTime<Utc>,
) -> Result<RemoteQueue> {
    if request.all {
        return Err(ConductorError::InvalidInput(
            "another server sends only its unfinished items, so `all` can't go with `server`: \
             leave it out"
                .into(),
        ));
    }
    let (source, body) = ask(dir, name, "/api/queue")?;
    match queue_of(body, request, now) {
        Some((json, rows)) => Ok(RemoteQueue { source, json, rows }),
        None => Err(wrong_shape(&source)),
    }
}

/// What needs a person on the server `name` of the list in `dir`.
pub fn read_needs_you(dir: &Path, name: &str) -> Result<RemoteNeedsYou> {
    let (source, json) = ask(dir, name, "/api/needs-you")?;
    if !json["requests"].is_array() {
        return Err(wrong_shape(&source));
    }
    Ok(RemoteNeedsYou { source, json })
}

fn ask(dir: &Path, name: &str, path: &'static str) -> Result<(RemoteSource, Value)> {
    let remote = find(dir, name)?;
    let RemoteInfo { name, url, .. } = &remote.info;
    let Answer { release, body } =
        Client::default()
            .ask(url, &remote.key, path)
            .map_err(|e| match e {
                CallError::KeyRefused => key_refused(&remote.info),
                e => e.into_error(name, url),
            })?;
    let source = RemoteSource {
        name: name.clone(),
        url: url.clone(),
        release,
    };
    Ok((source, body))
}

fn wrong_shape(source: &RemoteSource) -> ConductorError {
    CallError::NotConductor(WRONG_SHAPE.to_string()).into_error(&source.name, &source.url)
}

/// The status JSON and the rows of `body`, the answer of `GET /api/queue`, as `request` asks for
/// them; `None` when it isn't such an answer.
pub(super) fn queue_of(
    mut body: Value,
    request: &RemoteStatusRequest,
    now: DateTime<Utc>,
) -> Option<(Value, Vec<StatusRow>)> {
    let Value::Array(items) = body.get_mut("items")?.take() else {
        return None;
    };
    let runner = body.get_mut("runner_status").map(Value::take);
    let pause = runner
        .as_ref()
        .and_then(|runner| serde_json::from_value::<QueuePause>(runner["pause"].clone()).ok());

    let scoped = !request.repos.is_empty() || request.base.is_some();
    let in_scope = |detail: &Value| {
        let base = request.base.as_deref();
        (request.repos.is_empty() || request.repos.iter().any(|repo| detail["repo"] == **repo))
            && base.is_none_or(|base| detail["base_branch"] == *base)
    };
    let mut details: Vec<Value> = items
        .into_iter()
        // An item that server can't read has no detail; its own `queue status` leaves it out too.
        .filter_map(|mut item| item.get_mut("detail").map(Value::take))
        .filter(|detail| detail.is_object() && in_scope(detail))
        .collect();
    details.iter_mut().for_each(leave_out_agents);
    let rows: Vec<StatusRow> = details
        .iter()
        .map(|detail| StatusRow::of_detail(detail, pause.as_ref(), now))
        .collect();

    let mut json = Map::new();
    // As `queue status` has it, `in_flight` is that of the items shown.
    let in_flight = if scoped {
        Some(Value::from(rows.iter().any(|row| row.under_way)))
    } else {
        body.get_mut("in_flight").map(Value::take)
    };
    let shown = if request.brief {
        let brief: Vec<_> = rows
            .iter()
            .filter(|row| !row.finished)
            .map(|row| &row.brief)
            .collect();
        serde_json::to_value(brief).ok()?
    } else {
        Value::Array(details)
    };
    json.insert("items".into(), shown);
    let others = [
        ("runner", runner),
        ("in_flight", in_flight),
        ("watch_mode", body.get_mut("watch_mode").map(Value::take)),
    ];
    for (key, value) in others {
        if let Some(value) = value {
            json.insert(key.into(), value);
        }
    }
    Some((Value::Object(json), rows))
}

/// Take out of an item what is about agents on the other machine: no agent here may answer there.
fn leave_out_agents(detail: &mut Value) {
    if let Some(item) = detail.as_object_mut() {
        item.remove("agent_handling");
        item.remove("agent_may");
    }
    if let Some(gate) = detail
        .get_mut("waiting_gate")
        .and_then(Value::as_object_mut)
    {
        gate.remove("agent_may");
    }
}

impl RemoteQueue {
    /// The parts of its text form.
    pub fn text(self) -> Result<RemoteQueueText> {
        let what = "the queue";
        let runner = match self.json.get("runner") {
            Some(runner) => over_default(&RunnerStatus::default(), runner)
                .ok_or_else(|| self.source.unreadable(what))?,
            None => RunnerStatus::default(),
        };
        let watch_mode = match self.json.get("watch_mode") {
            Some(mode) if !mode.is_null() => Some(
                over_default(&WatchModeStatus::off(), mode)
                    .ok_or_else(|| self.source.unreadable(what))?,
            ),
            _ => None,
        };
        Ok(RemoteQueueText {
            runner,
            watch_mode,
            rows: self.rows,
        })
    }
}

impl RemoteNeedsYou {
    /// The requests, for the text form.
    pub fn report(&self) -> Result<NeedsYou> {
        serde_json::from_value(self.json.clone())
            .map_err(|_| self.source.unreadable("the requests"))
    }
}

/// `value` read as a `T`, with the fields it lacks as `default` has them: an older server doesn't
/// send a field that came later. `None` when it can't be read.
///
/// The types have no `#[serde(default)]` for this, which would make their fields optional in the
/// API's description too.
fn over_default<T: Serialize + DeserializeOwned>(default: &T, value: &Value) -> Option<T> {
    let mut whole = serde_json::to_value(default).ok()?;
    lay_over(&mut whole, value);
    serde_json::from_value(whole).ok()
}

fn lay_over(under: &mut Value, over: &Value) {
    match (under, over) {
        (Value::Object(under), Value::Object(over)) => {
            for (key, value) in over {
                lay_over(under.entry(key.clone()).or_insert(Value::Null), value);
            }
        }
        (under, over) => *under = over.clone(),
    }
}
