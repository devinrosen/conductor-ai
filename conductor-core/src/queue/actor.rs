//! Who answered a gate or changed a queue item (#4004): a person or an agent, with the time and
//! the note, one row of `queue_actions` (migration 116) for each action.
//!
//! The actor comes from where the action was taken: an MCP tool is an agent's, a web route's and
//! the TUI's are a person's, and the CLI's is an agent's when `CLAUDECODE=1` (which Claude Code
//! sets in the shells it starts), else a person's, unless `--actor` says which. What the queue
//! runner or a workflow does by itself comes through none of the entry points that record, so it
//! is neither. `queue recap` lists the agents' actions ([`super::recap`]).
//!
//! A record that fails is logged and the action stands: it was made already.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::str::FromStr;

use chrono::{DateTime, SecondsFormat, Utc};
use rusqlite::{named_params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use super::QueueItem;
use crate::db::query_collect;
use crate::error::{ConductorError, Result};
pub use crate::refusals::answerer_with_key;

/// The environment variable that Claude Code sets to `1` in the shells it starts.
pub const AGENT_ENV: &str = "CLAUDECODE";

/// What comes before the person's name in a gate answer given by an agent (#4512):
/// `agent for <user>`, as [`Caller::answerer`] builds it.
pub const AGENT_FOR_PREFIX: &str = "agent for ";

/// Who took an action: a person or an agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "lowercase")]
pub enum Actor {
    Person,
    Agent,
}

impl Actor {
    /// The forms `--actor` takes.
    pub const ACCEPTED: &'static str = "person or agent";

    /// Its name, as serde writes it: the one place the names are written.
    pub fn name(self) -> String {
        serde_name(&self)
    }

    /// The actor of a CLI command: `flag` (`--actor`) when given, else an agent when the
    /// environment has `CLAUDECODE=1`, else a person.
    pub fn from_cli(flag: Option<Actor>) -> Actor {
        Self::from_cli_env(flag, std::env::var(AGENT_ENV).ok().as_deref())
    }

    /// [`Actor::from_cli`] with the value of `CLAUDECODE` given, so a test needn't change the
    /// process's environment.
    pub fn from_cli_env(flag: Option<Actor>, env_value: Option<&str>) -> Actor {
        match flag {
            Some(actor) => actor,
            None if env_value.map(str::trim) == Some("1") => Actor::Agent,
            None => Actor::Person,
        }
    }
}

impl fmt::Display for Actor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.name())
    }
}

impl FromStr for Actor {
    type Err = ConductorError;

    fn from_str(value: &str) -> Result<Self> {
        let name = value.trim().to_ascii_lowercase();
        from_serde_name(&name).ok_or_else(|| {
            ConductorError::InvalidInput(format!(
                "unknown actor `{name}`: give {}",
                Actor::ACCEPTED
            ))
        })
    }
}

/// Who calls a queue action, and whether a watch mode limits them (#3999).
///
/// `actor` is what is recorded. An agent is limited: an MCP tool's caller, and the CLI's under
/// `CLAUDECODE=1` (even with `--actor person`, which changes only what is recorded) or with
/// `--actor agent`. A person is not: the CLI outside an agent's shell, the TUI and the web routes.
/// An [`Actor`] converts to a caller who isn't limited, as the TUI, the routes and tests pass it.
#[derive(Debug, Clone, PartialEq)]
pub struct Caller {
    /// Who the action is recorded as.
    pub actor: Actor,
    /// The machine's watch modes, when the caller is limited by them.
    modes: Option<super::watch::WatchModes>,
    /// The server key the caller came with (#4536): only an API call has one.
    key: Option<RecordedKey>,
}

impl Caller {
    /// A person: not limited.
    pub fn person() -> Self {
        Actor::Person.into()
    }

    /// An agent, limited by the watch modes of `config`: an MCP tool's caller.
    pub fn agent(config: &crate::config::Config) -> Self {
        Caller {
            actor: Actor::Agent,
            modes: Some(config.watch_modes()),
            key: None,
        }
    }

    /// The caller of a CLI command: recorded as [`Actor::from_cli`] says, and limited when the
    /// environment has `CLAUDECODE=1` or the actor is an agent.
    pub fn from_cli(flag: Option<Actor>, config: &crate::config::Config) -> Self {
        Self::from_cli_env(flag, std::env::var(AGENT_ENV).ok().as_deref(), config)
    }

    /// [`Caller::from_cli`] with the value of `CLAUDECODE` given.
    pub fn from_cli_env(
        flag: Option<Actor>,
        env_value: Option<&str>,
        config: &crate::config::Config,
    ) -> Self {
        let actor = Actor::from_cli_env(flag, env_value);
        let in_agent_shell = env_value.map(str::trim) == Some("1");
        Caller {
            actor,
            modes: (in_agent_shell || actor == Actor::Agent).then(|| config.watch_modes()),
            key: None,
        }
    }

    /// This caller, come with the server key `key` (#4536): what it does is recorded with the
    /// key's id and name.
    pub fn with_key(self, key: impl Into<RecordedKey>) -> Self {
        Caller {
            key: Some(key.into()),
            ..self
        }
    }

    /// The server key the caller came with; `None` from the CLI, the TUI, MCP and on a server
    /// without keys.
    pub fn key(&self) -> Option<&RecordedKey> {
        self.key.as_ref()
    }

    /// Whether a watch mode limits the caller.
    pub fn is_limited(&self) -> bool {
        self.modes.is_some()
    }

    /// The watch modes that limit the caller; `None` for one who isn't limited.
    pub fn modes(&self) -> Option<&super::watch::WatchModes> {
        self.modes.as_ref()
    }

    /// Who answered a gate, as the step's `gate_approved_by` stores it and the CLI prints it
    /// (#4512): `agent for <user>` when the caller counts as an agent (limited: `CLAUDECODE=1`
    /// or `--actor agent`), else `user` itself.
    pub fn answerer(&self, user: &str) -> String {
        if self.is_limited() {
            format!("{AGENT_FOR_PREFIX}{user}")
        } else {
            user.to_string()
        }
    }
}

impl From<Actor> for Caller {
    /// A caller recorded as `actor` whom no watch mode limits.
    fn from(actor: Actor) -> Self {
        Caller {
            actor,
            modes: None,
            key: None,
        }
    }
}

/// The server key an action was taken with (#4536): its id, as `server key list` shows it, and
/// its name at the time, a copy that a revoke or a reuse of the name doesn't change.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct RecordedKey {
    pub id: String,
    pub name: String,
}

impl From<&crate::server_keys::KeyHolder> for RecordedKey {
    fn from(holder: &crate::server_keys::KeyHolder) -> Self {
        RecordedKey {
            id: holder.id.clone(),
            name: holder.name.clone(),
        }
    }
}

impl From<&Caller> for Caller {
    fn from(caller: &Caller) -> Self {
        caller.clone()
    }
}

/// What kind of action a row records.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum QueueActionKind {
    /// A gate approved (`workflow gate-approve`, `conductor_approve_gate`, the apps, the TUI).
    GateApprove,
    /// A gate rejected.
    GateReject,
    /// `queue approve`: a sign-off, or a start anyway (`detail` says which).
    Approve,
    /// `queue retry` (`detail` is the retry's action).
    Retry,
    /// `queue fixing`: the item marked as being fixed, with the note.
    Fixing,
    /// `queue fixing --clear`.
    FixingClear,
    /// `queue recheck` (`detail` is what came of it).
    Recheck,
    /// `queue branch-suites --run` (#4491): the device suites run again on a base branch
    /// (`detail` is the base, `run_id` the run).
    BranchSuitesRun,
    /// `queue branch-suites --accept` (#4491): a person lifted a base branch's hold without a
    /// pass (`detail` is the base).
    BranchSuitesAccept,
    // The changes over the API (#4536). `detail` says what was changed.
    /// Tickets added to the queue (`detail`: the tickets).
    Add,
    /// Items moved in the queue order (`detail`: how).
    Move,
    /// Items taken out of the queue (`detail`: the items).
    Remove,
    /// The runner paused.
    Pause,
    /// The pause ended.
    Resume,
    /// The runner told to stop.
    RunnerStop,
    /// The stop called off.
    RunnerCancelStop,
    /// The runner's holds dropped.
    RunnerDropHolds,
    /// An item held behind another one (`detail`: the other item).
    Hold,
    /// An item's hold behind another one released.
    HoldClear,
    /// The watch mode set or ended (`detail`: the mode).
    WatchMode,
    /// A pool's size set (`detail`: the pool and the size).
    PoolCapacity,
    /// A pool's size set back to the configured one (`detail`: the pool).
    PoolCapacityReset,
    /// A workflow assigned to a pool (`detail`: the workflow and the pool).
    PoolAssign,
    /// A workflow's pool assignment removed (`detail`: the workflow).
    PoolUnassign,
    /// A repo's tickets synced (`detail`: what was synced).
    TicketSync,
    /// A run cancelled (`run_id`).
    RunCancel,
    /// A run paused (`run_id`).
    RunPause,
    /// A run resumed (`run_id`).
    RunResume,
    /// A finished run dismissed (`run_id`).
    RunDismiss,
    /// An agent's question answered (`detail`: the question's id). The answer isn't copied.
    /// Nothing records it from 0.56.0 on, when agents' questions were removed (#4829); it stays so
    /// the actions recorded before still read.
    AgentAnswer,
    /// A device registered for push notices (`detail`: at most its platform; never its token).
    PushDeviceAdd,
    /// A device's registration for push notices removed.
    PushDeviceRemove,
    /// A repo added (#4586): its add started (`detail`: the name and the source).
    RepoAdd,
    /// A repo removed (#4586; `repo_id`, and `detail`: its name).
    RepoRemove,
    /// A worktree deleted (#4827; `repo_id`, and `detail`: its name).
    WorktreeDelete,
}

impl QueueActionKind {
    /// Its name, as serde writes it (the `kind` column).
    pub fn name(self) -> String {
        serde_name(&self)
    }

    /// The kind named `value`; `None` for a name this build doesn't know.
    fn parse(value: &str) -> Option<Self> {
        from_serde_name(value)
    }
}

/// The name serde gives a unit variant: the one place a variant's name is written, so the
/// column, the JSON and the parse can't disagree.
///
/// A value that serde doesn't write as a plain string (a variant that isn't a unit one, a failed
/// serialization) is logged and named [`UNNAMED`], never stored as an empty name.
pub(crate) fn serde_name<T: Serialize>(value: &T) -> String {
    match serde_json::to_value(value) {
        Ok(serde_json::Value::String(name)) => name,
        Ok(other) => {
            tracing::error!(
                ty = std::any::type_name::<T>(),
                %other,
                "queue: a name that serde doesn't write as a string"
            );
            UNNAMED.to_string()
        }
        Err(e) => {
            tracing::error!(
                ty = std::any::type_name::<T>(),
                "queue: a name that serde can't write: {e}"
            );
            UNNAMED.to_string()
        }
    }
}

/// The name given when serde can't name a value.
pub(crate) const UNNAMED: &str = "unknown";

/// The unit variant that serde names `name`.
pub(crate) fn from_serde_name<T: serde::de::DeserializeOwned>(name: &str) -> Option<T> {
    serde_json::from_value(serde_json::Value::String(name.to_string())).ok()
}

/// An action to record.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ActionRecord {
    pub repo_id: Option<String>,
    pub item_id: Option<String>,
    pub ticket: Option<String>,
    pub run_id: Option<String>,
    pub step_id: Option<String>,
    pub step_name: Option<String>,
    pub detail: Option<String>,
    pub note: Option<String>,
}

impl ActionRecord {
    /// An action on `item`.
    pub(crate) fn on_item(item: &QueueItem) -> Self {
        ActionRecord {
            repo_id: Some(item.repo_id.clone()),
            item_id: Some(item.id.clone()),
            ticket: Some(item.ticket_source_id.clone()),
            ..Self::default()
        }
    }

    /// With `detail`: what was changed.
    pub fn with_detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = Some(detail.into());
        self
    }

    /// With `note`, when one was given: a blank note is none.
    pub fn with_note(mut self, note: Option<&str>) -> Self {
        self.note = note
            .map(str::trim)
            .filter(|note| !note.is_empty())
            .map(str::to_string);
        self
    }
}

/// A stored action.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StoredAction {
    pub id: String,
    /// RFC 3339.
    pub at: String,
    pub actor: Actor,
    pub kind: QueueActionKind,
    pub repo_id: Option<String>,
    pub item_id: Option<String>,
    pub ticket: Option<String>,
    pub run_id: Option<String>,
    pub step_id: Option<String>,
    pub step_name: Option<String>,
    pub detail: Option<String>,
    pub note: Option<String>,
    /// The server key it was taken with (#4536); `None` without one.
    pub key: Option<RecordedKey>,
}

/// How `queue_actions.at` is written: one form, so that the window's bounds compare as text.
pub(crate) fn stored_time(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// Record that `actor` took the action `kind` at `at`. A failure is logged, never returned: the
/// action has been made already.
pub fn record_action(
    conn: &Connection,
    by: impl Into<Caller>,
    kind: QueueActionKind,
    record: ActionRecord,
    at: DateTime<Utc>,
) {
    if let Err(e) = insert_action(conn, &by.into(), kind, &record, at) {
        tracing::warn!(
            kind = kind.name(),
            item = record.item_id.as_deref().unwrap_or_default(),
            run = record.run_id.as_deref().unwrap_or_default(),
            "queue: recording who took the action: {e}"
        );
    }
}

/// [`record_action`] for a change of the item `item_id`, which is looked up for its repo and
/// ticket. When it can't be read (it was removed), the change is recorded with the ID alone.
pub fn record_api_action_on_item(
    conn: &Connection,
    caller: &Caller,
    kind: QueueActionKind,
    item_id: &str,
    detail: Option<String>,
    at: DateTime<Utc>,
) {
    record_on_item_id(conn, caller, kind, item_id, detail, None, at);
}

/// Record `actor`'s action `kind` on `item`, with the `detail` and the `note` when there are
/// some: the one place an action on an item is put together.
pub(crate) fn record_on_item(
    conn: &Connection,
    by: impl Into<Caller>,
    kind: QueueActionKind,
    item: &QueueItem,
    detail: Option<String>,
    note: Option<&str>,
    now: DateTime<Utc>,
) {
    let mut record = ActionRecord::on_item(item);
    record.detail = detail;
    record_action(conn, by, kind, record.with_note(note), now);
}

/// [`record_on_item`] for the item `item_id`, which is looked up. When it can't be read, the
/// action is recorded with the ID alone.
pub(crate) fn record_on_item_id(
    conn: &Connection,
    by: impl Into<Caller>,
    kind: QueueActionKind,
    item_id: &str,
    detail: Option<String>,
    note: Option<&str>,
    now: DateTime<Utc>,
) {
    match super::store::get_item(conn, item_id) {
        Ok(item) => record_on_item(conn, by, kind, &item, detail, note, now),
        Err(e) => {
            tracing::warn!("queue: the item {item_id} of a recorded action: {e}");
            let record = ActionRecord {
                item_id: Some(item_id.to_string()),
                detail,
                ..ActionRecord::default()
            };
            record_action(conn, by, kind, record.with_note(note), now);
        }
    }
}

fn insert_action(
    conn: &Connection,
    by: &Caller,
    kind: QueueActionKind,
    record: &ActionRecord,
    at: DateTime<Utc>,
) -> Result<()> {
    conn.execute(
        "INSERT INTO queue_actions \
         (id, at, actor, kind, repo_id, item_id, ticket, run_id, step_id, step_name, detail, note, \
          key_id, key_name) \
         VALUES (:id, :at, :actor, :kind, :repo_id, :item_id, :ticket, :run_id, :step_id, \
                 :step_name, :detail, :note, :key_id, :key_name)",
        named_params! {
            ":id": crate::new_id(),
            ":at": stored_time(at),
            ":actor": by.actor.name(),
            ":key_id": by.key().map(|key| key.id.as_str()),
            ":key_name": by.key().map(|key| key.name.as_str()),
            ":kind": kind.name(),
            ":repo_id": record.repo_id,
            ":item_id": record.item_id,
            ":ticket": record.ticket,
            ":run_id": record.run_id,
            ":step_id": record.step_id,
            ":step_name": record.step_name,
            ":detail": record.detail,
            ":note": record.note,
        },
    )?;
    Ok(())
}

/// The columns [`read_actions`] reads, in its order.
const ACTION_COLUMNS: &str = "id, at, actor, kind, repo_id, item_id, ticket, run_id, step_id, \
                              step_name, detail, note, key_id, key_name";

/// The actions taken in `[from, to]`, oldest first, of the repo `repo_id` when one is given.
pub fn actions_between(
    conn: &Connection,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
    repo_id: Option<&str>,
) -> Result<Vec<StoredAction>> {
    read_actions(
        conn,
        &format!(
            "SELECT {ACTION_COLUMNS} FROM queue_actions \
             WHERE at >= :from AND at <= :to AND (:repo IS NULL OR repo_id = :repo) \
             ORDER BY at, id"
        ),
        named_params! {
            ":from": stored_time(from),
            ":to": stored_time(to),
            ":repo": repo_id,
        },
    )
}

/// Every pause and resume of the queue up to `to`, oldest first (#4700): what
/// [`super::pause_log`] folds into the times the queue was paused.
pub(crate) fn pause_actions_until(
    conn: &Connection,
    to: DateTime<Utc>,
) -> Result<Vec<StoredAction>> {
    read_actions(
        conn,
        &format!(
            "SELECT {ACTION_COLUMNS} FROM queue_actions \
             WHERE at <= :to AND kind IN ('pause', 'resume') \
             ORDER BY at, id"
        ),
        named_params! { ":to": stored_time(to) },
    )
}

/// The actions that `sql`, which selects [`ACTION_COLUMNS`], reads with `params`. A row that
/// can't be read (an actor or a kind this build doesn't know) is logged and left out.
fn read_actions(
    conn: &Connection,
    sql: &str,
    params: &[(&str, &dyn rusqlite::ToSql)],
) -> Result<Vec<StoredAction>> {
    type ActionRow = (String, String, String, String, [Option<String>; 10]);
    let rows: Vec<ActionRow> = query_collect(conn, sql, params, |r| {
        Ok((
            r.get(0)?,
            r.get(1)?,
            r.get(2)?,
            r.get(3)?,
            [
                r.get(4)?,
                r.get(5)?,
                r.get(6)?,
                r.get(7)?,
                r.get(8)?,
                r.get(9)?,
                r.get(10)?,
                r.get(11)?,
                r.get(12)?,
                r.get(13)?,
            ],
        ))
    })?;
    let mut actions = Vec::with_capacity(rows.len());
    for (id, at, actor, kind, fields) in rows {
        let (Ok(actor), Some(kind)) = (actor.parse::<Actor>(), QueueActionKind::parse(&kind))
        else {
            tracing::warn!(id, actor, kind, "queue: an action row that can't be read");
            continue;
        };
        let [repo_id, item_id, ticket, run_id, step_id, step_name, detail, note, key_id, key_name] =
            fields;
        actions.push(StoredAction {
            id,
            at,
            actor,
            kind,
            repo_id,
            item_id,
            ticket,
            run_id,
            step_id,
            step_name,
            detail,
            note,
            key: stored_key(key_id, key_name),
        });
    }
    Ok(actions)
}

/// The key of a row, from its `key_id` and `key_name`. Both are written together, so a row with
/// only one of them is damaged: it is logged and read as without a key, so that a key's name is
/// always a real one.
fn stored_key(id: Option<String>, name: Option<String>) -> Option<RecordedKey> {
    match (id, name) {
        (Some(id), Some(name)) => Some(RecordedKey { id, name }),
        (None, None) => None,
        (id, name) => {
            tracing::warn!(
                ?id,
                ?name,
                "queue: an action row with half a key; read as without one"
            );
            None
        }
    }
}

/// The keys that answered the gates `steps` (each a run's id and a step's id), by step id, read in
/// one statement for the whole list (#4536). Each gate has its newest answer; a gate answered
/// without a key, or not answered, isn't in the map.
pub fn gate_keys(
    conn: &Connection,
    steps: &[(&str, &str)],
) -> Result<HashMap<String, RecordedKey>> {
    if steps.is_empty() {
        return Ok(HashMap::new());
    }
    let runs: HashSet<&str> = steps.iter().map(|(run, _)| *run).collect();
    let wanted: HashSet<(&str, &str)> = steps.iter().copied().collect();
    let step_ids: Vec<&str> = steps.iter().map(|(_, step)| *step).collect();
    let runs: Vec<&str> = runs.into_iter().collect();
    let rows: Vec<(String, String, Option<String>, Option<String>)> = query_collect(
        conn,
        "SELECT run_id, step_id, key_id, key_name \
         FROM queue_actions \
         WHERE run_id IN (SELECT value FROM json_each(:runs)) \
           AND step_id IN (SELECT value FROM json_each(:steps)) \
           AND kind IN ('gate_approve', 'gate_reject') \
         ORDER BY at, id",
        named_params! {
            ":runs": serde_json::json!(runs).to_string(),
            ":steps": serde_json::json!(step_ids).to_string(),
        },
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    )?;
    let mut keys = HashMap::new();
    for (run_id, step_id, key_id, key_name) in rows {
        if !wanted.contains(&(run_id.as_str(), step_id.as_str())) {
            continue;
        }
        // The newest answer counts, also one without a key.
        match stored_key(key_id, key_name) {
            Some(key) => keys.insert(step_id, key),
            None => keys.remove(&step_id),
        };
    }
    Ok(keys)
}

/// When `queue_actions` was made (migration 116): an action before it has no row. `None` when
/// the time can't be read.
pub(crate) fn recorded_since(conn: &Connection) -> Result<Option<DateTime<Utc>>> {
    let value: Option<String> = conn
        .query_row(
            "SELECT value FROM _conductor_meta WHERE key = 'queue_actions_since'",
            [],
            |r| r.get(0),
        )
        .optional()?;
    Ok(
        value.and_then(|value| match DateTime::parse_from_rfc3339(&value) {
            Ok(at) => Some(at.with_timezone(&Utc)),
            Err(e) => {
                tracing::warn!(
                    value,
                    "queue: when actions began to be recorded can't be read ({e}); answers from \
                 before it aren't listed as not recorded"
                );
                None
            }
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_helpers::create_test_conn;
    use chrono::TimeZone;

    #[test]
    fn a_row_with_half_a_key_is_read_as_without_one() {
        let key = |id: &str, name: &str| RecordedKey {
            id: id.into(),
            name: name.into(),
        };
        assert_eq!(
            stored_key(Some("k1".into()), Some("iPhone".into())),
            Some(key("k1", "iPhone"))
        );
        assert_eq!(stored_key(None, None), None);
        assert_eq!(stored_key(Some("k1".into()), None), None);
        assert_eq!(stored_key(None, Some("iPhone".into())), None);
    }

    #[test]
    fn the_cli_actor_is_a_person_without_the_variable() {
        assert_eq!(Actor::from_cli_env(None, None), Actor::Person);
    }

    #[test]
    fn the_cli_actor_is_an_agent_with_claudecode_1() {
        assert_eq!(Actor::from_cli_env(None, Some("1")), Actor::Agent);
    }

    #[test]
    fn the_cli_actor_is_a_person_with_claudecode_0() {
        assert_eq!(Actor::from_cli_env(None, Some("0")), Actor::Person);
        assert_eq!(Actor::from_cli_env(None, Some("")), Actor::Person);
    }

    #[test]
    fn the_actor_flag_wins_over_the_variable() {
        assert_eq!(
            Actor::from_cli_env(Some(Actor::Person), Some("1")),
            Actor::Person
        );
        assert_eq!(Actor::from_cli_env(Some(Actor::Agent), None), Actor::Agent);
    }

    #[test]
    fn a_cli_caller_is_limited_in_an_agents_shell_even_as_a_person() {
        let config = crate::config::Config::default();
        let caller = |flag, env| Caller::from_cli_env(flag, env, &config);
        assert!(!caller(None, None).is_limited());
        assert!(!caller(Some(Actor::Person), None).is_limited());
        assert!(!caller(None, Some("0")).is_limited());
        assert!(caller(None, Some("1")).is_limited());
        let as_person = caller(Some(Actor::Person), Some("1"));
        assert!(as_person.is_limited());
        assert_eq!(
            as_person.actor,
            Actor::Person,
            "the flag changes what is recorded"
        );
        assert!(caller(Some(Actor::Agent), None).is_limited());
        assert!(Caller::agent(&config).is_limited());
        assert!(!Caller::person().is_limited());
        assert!(!Caller::from(Actor::Agent).is_limited());
    }

    #[test]
    fn an_agents_answer_names_the_agent_for_the_person() {
        let config = crate::config::Config::default();
        let answerer = |flag, env| Caller::from_cli_env(flag, env, &config).answerer("devin");
        assert_eq!(answerer(None, Some("1")), "agent for devin");
        assert_eq!(answerer(Some(Actor::Agent), None), "agent for devin");
        assert_eq!(
            answerer(Some(Actor::Person), Some("1")),
            "agent for devin",
            "--actor person in an agent's shell is still an agent's answer"
        );
        assert_eq!(answerer(None, None), "devin");
        assert_eq!(answerer(Some(Actor::Person), None), "devin");
        assert_eq!(Caller::agent(&config).answerer("devin"), "agent for devin");
    }

    #[test]
    fn an_actor_is_read_from_its_name() {
        assert_eq!("person".parse::<Actor>().unwrap(), Actor::Person);
        assert_eq!("Agent".parse::<Actor>().unwrap(), Actor::Agent);
        assert!("tui-user".parse::<Actor>().is_err());
    }

    #[test]
    fn every_kind_is_stored_under_its_serde_name_and_read_back() {
        use QueueActionKind::*;
        let kinds = [
            (GateApprove, "gate_approve"),
            (GateReject, "gate_reject"),
            (Approve, "approve"),
            (Retry, "retry"),
            (Fixing, "fixing"),
            (FixingClear, "fixing_clear"),
            (Recheck, "recheck"),
            (BranchSuitesRun, "branch_suites_run"),
            (BranchSuitesAccept, "branch_suites_accept"),
            (Add, "add"),
            (Move, "move"),
            (Remove, "remove"),
            (Pause, "pause"),
            (Resume, "resume"),
            (RunnerStop, "runner_stop"),
            (RunnerCancelStop, "runner_cancel_stop"),
            (RunnerDropHolds, "runner_drop_holds"),
            (Hold, "hold"),
            (HoldClear, "hold_clear"),
            (WatchMode, "watch_mode"),
            (PoolCapacity, "pool_capacity"),
            (PoolCapacityReset, "pool_capacity_reset"),
            (PoolAssign, "pool_assign"),
            (PoolUnassign, "pool_unassign"),
            (TicketSync, "ticket_sync"),
            (RunCancel, "run_cancel"),
            (RunPause, "run_pause"),
            (RunResume, "run_resume"),
            (RunDismiss, "run_dismiss"),
            (AgentAnswer, "agent_answer"),
            (PushDeviceAdd, "push_device_add"),
            (PushDeviceRemove, "push_device_remove"),
            (RepoAdd, "repo_add"),
            (RepoRemove, "repo_remove"),
            (WorktreeDelete, "worktree_delete"),
        ];
        for (kind, name) in kinds {
            assert_eq!(kind.name(), name);
            assert_eq!(QueueActionKind::parse(name), Some(kind));
        }
        assert_eq!(QueueActionKind::parse("unknown"), None);
        assert_eq!(Actor::Agent.name(), "agent");
        assert_eq!(Actor::Person.to_string(), "person");
    }

    #[test]
    fn a_value_serde_cannot_write_as_a_string_is_named_unknown_not_empty() {
        assert_eq!(serde_name(&5), UNNAMED);
        assert_eq!(serde_name(&(Actor::Agent, 1)), UNNAMED);
        assert_eq!(serde_name(&Actor::Agent), "agent");
    }

    #[test]
    fn an_unreadable_recording_start_is_none_rather_than_an_error() {
        let conn = create_test_conn();
        conn.execute(
            "INSERT OR REPLACE INTO _conductor_meta (key, value) \
             VALUES ('queue_actions_since', 'not a time')",
            [],
        )
        .unwrap();
        assert_eq!(recorded_since(&conn).unwrap(), None);
    }

    #[test]
    fn a_recorded_action_is_read_back_within_its_window() {
        let conn = create_test_conn();
        let at = Utc.with_ymd_and_hms(2026, 12, 25, 8, 0, 0).unwrap();
        let record = ActionRecord {
            repo_id: Some("r1".into()),
            item_id: Some("item".into()),
            ticket: Some("7".into()),
            ..ActionRecord::default()
        }
        .with_note(Some("  fixing the test  "));
        record_action(&conn, Actor::Agent, QueueActionKind::Fixing, record, at);
        let window = |from: DateTime<Utc>, to: DateTime<Utc>, repo: Option<&str>| {
            actions_between(&conn, from, to, repo).unwrap()
        };
        let hour = chrono::Duration::hours(1);
        let found = window(at - hour, at + hour, None);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].actor, Actor::Agent);
        assert_eq!(found[0].kind, QueueActionKind::Fixing);
        assert_eq!(found[0].note.as_deref(), Some("fixing the test"));
        assert_eq!(found[0].at, "2026-12-25T08:00:00.000Z");
        assert_eq!(window(at - hour, at + hour, Some("r1")).len(), 1);
        assert!(window(at - hour, at + hour, Some("r2")).is_empty());
        assert!(window(at + hour, at + hour + hour, None).is_empty());
    }

    fn keyed_caller(db: &std::path::Path, name: &str) -> Caller {
        let conn = crate::db::open_database(db).unwrap();
        let holder = crate::server_keys::list(&conn)
            .unwrap()
            .into_iter()
            .find(|key| key.name == name && key.revoked_at.is_none())
            .unwrap();
        Caller::person().with_key(RecordedKey {
            id: holder.id,
            name: holder.name,
        })
    }

    #[test]
    fn a_keyed_row_is_read_back_with_its_key_and_one_without_has_none() {
        let conn = create_test_conn();
        let at = Utc.with_ymd_and_hms(2026, 12, 25, 8, 0, 0).unwrap();
        let key = RecordedKey {
            id: "01MB0A7Q2M".into(),
            name: "iPhone".into(),
        };
        let caller = Caller::person().with_key(key.clone());
        record_action(
            &conn,
            &caller,
            QueueActionKind::Pause,
            ActionRecord::default().with_detail("lunch"),
            at,
        );
        let resume = ActionRecord::default();
        record_action(&conn, Actor::Person, QueueActionKind::Resume, resume, at);
        let hour = chrono::Duration::hours(1);
        let found = actions_between(&conn, at - hour, at + hour, None).unwrap();
        let by_kind = |kind| found.iter().find(|a| a.kind == kind).unwrap();
        assert_eq!(by_kind(QueueActionKind::Pause).key.as_ref(), Some(&key));
        assert_eq!(by_kind(QueueActionKind::Pause).actor, Actor::Person);
        let detail = by_kind(QueueActionKind::Pause).detail.clone();
        assert_eq!(detail.as_deref(), Some("lunch"));
        assert_eq!(by_kind(QueueActionKind::Resume).key, None);
    }

    #[test]
    fn a_rows_key_keeps_its_id_and_name_after_a_revoke_and_a_reuse_of_the_name() {
        let (db, conn) = crate::test_helpers::TestDb::open();
        crate::test_helpers::make_person_key(db.path(), "iPhone");
        let first = keyed_caller(db.path(), "iPhone");
        let at = Utc.with_ymd_and_hms(2026, 12, 25, 8, 0, 0).unwrap();
        let gate = |step: &str| ActionRecord {
            run_id: Some("run1".into()),
            step_id: Some(step.into()),
            ..ActionRecord::default()
        };
        record_action(&conn, &first, QueueActionKind::GateApprove, gate("s1"), at);
        crate::test_helpers::make_person_key(db.path(), "Mac");
        crate::test_helpers::revoke_key(db.path(), "iPhone");
        crate::test_helpers::make_person_key(db.path(), "iPhone");
        let second = keyed_caller(db.path(), "iPhone");
        assert_ne!(first.key().unwrap().id, second.key().unwrap().id);
        record_action(&conn, &second, QueueActionKind::GateReject, gate("s2"), at);

        let hour = chrono::Duration::hours(1);
        let found = actions_between(&conn, at - hour, at + hour, None).unwrap();
        let of = |kind| found.iter().find(|a| a.kind == kind).unwrap().key.clone();
        assert_eq!(of(QueueActionKind::GateApprove).as_ref(), first.key());
        assert_eq!(of(QueueActionKind::GateReject).as_ref(), second.key());
        let keys = gate_keys(&conn, &[("run1", "s1"), ("run1", "s2")]).unwrap();
        assert_eq!(keys.get("s1"), first.key());
        assert_eq!(keys.get("s2"), second.key());
    }

    #[test]
    fn gate_keys_has_the_newest_answer_of_each_asked_gate_only() {
        let conn = create_test_conn();
        let at = Utc.with_ymd_and_hms(2026, 12, 25, 8, 0, 0).unwrap();
        let key = |name: &str| RecordedKey {
            id: format!("id-{name}"),
            name: name.into(),
        };
        let gate = |run: &str, step: &str| ActionRecord {
            run_id: Some(run.into()),
            step_id: Some(step.into()),
            ..ActionRecord::default()
        };
        let with = |name: &str| Caller::person().with_key(key(name));
        let answer = |name: &str, kind, record, at| {
            record_action(&conn, with(name), kind, record, at);
        };
        answer("iPhone", QueueActionKind::GateApprove, gate("r1", "a"), at);
        // A key-less answer, and one of another kind on the same step, change nothing for `b`.
        let reject = QueueActionKind::GateReject;
        record_action(&conn, Actor::Person, reject, gate("r1", "b"), at);
        answer("Mac", QueueActionKind::Retry, gate("r1", "b"), at);
        // A later answer of `c` wins.
        answer("iPhone", QueueActionKind::GateApprove, gate("r1", "c"), at);
        let later = at + chrono::Duration::minutes(1);
        answer("Mac", QueueActionKind::GateReject, gate("r1", "c"), later);
        // The same step id under another run isn't asked for.
        answer("iPad", QueueActionKind::GateApprove, gate("r2", "d"), at);

        let asked = [("r1", "a"), ("r1", "b"), ("r1", "c"), ("r1", "d")];
        let keys = gate_keys(&conn, &asked).unwrap();
        assert_eq!(keys.get("a"), Some(&key("iPhone")));
        assert_eq!(keys.get("b"), None);
        assert_eq!(keys.get("c"), Some(&key("Mac")));
        assert_eq!(keys.get("d"), None);
        assert!(gate_keys(&conn, &[]).unwrap().is_empty());
    }

    #[test]
    fn an_answerer_with_a_key_is_named_with_it_in_brackets() {
        assert_eq!(answerer_with_key("sam", Some("iPhone")), "sam (iPhone)");
        assert_eq!(answerer_with_key("sam", None), "sam");
    }
}
