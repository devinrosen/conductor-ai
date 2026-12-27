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

use std::fmt;
use std::str::FromStr;

use chrono::{DateTime, SecondsFormat, Utc};
use rusqlite::{named_params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use super::QueueItem;
use crate::db::query_collect;
use crate::error::{ConductorError, Result};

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
        }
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
        Caller { actor, modes: None }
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
pub(crate) struct ActionRecord {
    pub(crate) repo_id: Option<String>,
    pub(crate) item_id: Option<String>,
    pub(crate) ticket: Option<String>,
    pub(crate) run_id: Option<String>,
    pub(crate) step_id: Option<String>,
    pub(crate) step_name: Option<String>,
    pub(crate) detail: Option<String>,
    pub(crate) note: Option<String>,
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

    /// Only the recap tests set a detail, so the method exists for them alone.
    #[cfg(test)]
    pub(crate) fn with_detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = Some(detail.into());
        self
    }

    /// With `note`, when one was given: a blank note is none.
    pub(crate) fn with_note(mut self, note: Option<&str>) -> Self {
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
}

/// How `queue_actions.at` is written: one form, so that the window's bounds compare as text.
pub(crate) fn stored_time(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// Record that `actor` took the action `kind` at `at`. A failure is logged, never returned: the
/// action has been made already.
pub(crate) fn record_action(
    conn: &Connection,
    actor: Actor,
    kind: QueueActionKind,
    record: ActionRecord,
    at: DateTime<Utc>,
) {
    if let Err(e) = insert_action(conn, actor, kind, &record, at) {
        tracing::warn!(
            kind = kind.name(),
            item = record.item_id.as_deref().unwrap_or_default(),
            run = record.run_id.as_deref().unwrap_or_default(),
            "queue: recording who took the action: {e}"
        );
    }
}

/// Record `actor`'s action `kind` on `item`, with the `detail` and the `note` when there are
/// some: the one place an action on an item is put together.
pub(crate) fn record_on_item(
    conn: &Connection,
    actor: Actor,
    kind: QueueActionKind,
    item: &QueueItem,
    detail: Option<String>,
    note: Option<&str>,
    now: DateTime<Utc>,
) {
    let mut record = ActionRecord::on_item(item);
    record.detail = detail;
    record_action(conn, actor, kind, record.with_note(note), now);
}

/// [`record_on_item`] for the item `item_id`, which is looked up. When it can't be read, the
/// action is recorded with the ID alone.
pub(crate) fn record_on_item_id(
    conn: &Connection,
    actor: Actor,
    kind: QueueActionKind,
    item_id: &str,
    detail: Option<String>,
    note: Option<&str>,
    now: DateTime<Utc>,
) {
    match super::store::get_item(conn, item_id) {
        Ok(item) => record_on_item(conn, actor, kind, &item, detail, note, now),
        Err(e) => {
            tracing::warn!("queue: the item {item_id} of a recorded action: {e}");
            let record = ActionRecord {
                item_id: Some(item_id.to_string()),
                detail,
                ..ActionRecord::default()
            };
            record_action(conn, actor, kind, record.with_note(note), now);
        }
    }
}

fn insert_action(
    conn: &Connection,
    actor: Actor,
    kind: QueueActionKind,
    record: &ActionRecord,
    at: DateTime<Utc>,
) -> Result<()> {
    conn.execute(
        "INSERT INTO queue_actions \
         (id, at, actor, kind, repo_id, item_id, ticket, run_id, step_id, step_name, detail, note) \
         VALUES (:id, :at, :actor, :kind, :repo_id, :item_id, :ticket, :run_id, :step_id, \
                 :step_name, :detail, :note)",
        named_params! {
            ":id": crate::new_id(),
            ":at": stored_time(at),
            ":actor": actor.name(),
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

/// The actions taken in `[from, to]`, oldest first, of the repo `repo_id` when one is given.
pub fn actions_between(
    conn: &Connection,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
    repo_id: Option<&str>,
) -> Result<Vec<StoredAction>> {
    type ActionRow = (String, String, String, String, [Option<String>; 8]);
    let rows: Vec<ActionRow> = query_collect(
        conn,
        "SELECT id, at, actor, kind, repo_id, item_id, ticket, run_id, step_id, step_name, \
                detail, note \
         FROM queue_actions \
         WHERE at >= :from AND at <= :to AND (:repo IS NULL OR repo_id = :repo) \
         ORDER BY at, id",
        named_params! {
            ":from": stored_time(from),
            ":to": stored_time(to),
            ":repo": repo_id,
        },
        |r| {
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
                ],
            ))
        },
    )?;
    let mut actions = Vec::with_capacity(rows.len());
    for (id, at, actor, kind, fields) in rows {
        let (Ok(actor), Some(kind)) = (actor.parse::<Actor>(), QueueActionKind::parse(&kind))
        else {
            tracing::warn!(id, actor, kind, "queue: an action row that can't be read");
            continue;
        };
        let [repo_id, item_id, ticket, run_id, step_id, step_name, detail, note] = fields;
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
        });
    }
    Ok(actions)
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
}
