//! Signs that an agent step is stuck (#4090).
//!
//! The number of turns says little about whether an agent gets anywhere: a big ticket can need
//! hundreds. What the agent does says more. While an agent step runs, conductor watches its log
//! and its worktree for a sign that it isn't getting anywhere, and warns. A sign never stops the
//! agent: it is recorded once per step occurrence and sign, sent as an `agent_run.stuck_sign`
//! notification, returned once by `queue wait`, and shown as a field on the run, the queue item
//! and the run view.
//!
//! Of the four signs the ticket named, only one told good steps from bad ones in the stored logs
//! of past steps (`docs/perf/stuck-signs-report.md`), so only it ships:
//!
//! - **`no_change`**: an agent step that is meant to change files (its agent has
//!   `can_commit: true`) takes `[agents] stuck_no_change_turns` turns (default 20, `0` turns it
//!   off) and the worktree stays the same. Turns are the agent's own assistant messages, each
//!   counted once by its message ID; a helper's (subagent's) messages add none, but what a helper
//!   changes is in the worktree, so it counts as the agent's work. The worktree's state is a git
//!   tree, untracked files included ([`crate::workflow::turn_limit::worktree_tree`]), read at the
//!   step's first event, every [`SAMPLE_TURNS`] turns, after a successful edit and when the
//!   threshold is reached. The count starts at the step's start, so long reading at the start
//!   counts too, and starts again at each read that finds a changed tree.
//!
//! [`NoChangeWatch`] is the rule, on lines of the agent's stream-json log and the trees read.
//! [`StuckWatch`] drives it from the log file while the step runs, and [`note_seen`] records a sign
//! and sends its notification. All SQL on `agent_stuck_signs` is here.

use std::collections::{HashMap, HashSet};
use std::io::{Read as _, Seek as _, SeekFrom};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use rusqlite::{named_params, Connection, Row};
use serde::{Deserialize, Serialize};

use crate::config::{AgentsConfig, Config};
use crate::db::query_collect;
use crate::error::Result;
use crate::workflow::ROOTS_TREE_CTE;

/// How many turns apart the worktree's state is read while nothing else asks for it.
pub const SAMPLE_TURNS: u32 = 5;

/// The least time between two reads of the log while a step runs, so the agent's event drain
/// isn't slowed.
pub const POLL_INTERVAL: Duration = Duration::from_secs(1);

/// The tools whose successful call changes a file: a read of the worktree right after one can
/// start the count again early.
const EDIT_TOOLS: [&str; 4] = ["Edit", "Write", "MultiEdit", "NotebookEdit"];

/// A sign that an agent step is stuck.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum StuckSign {
    /// Many turns of a step that is meant to change files, and its worktree stayed the same.
    NoChange,
}

impl StuckSign {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NoChange => "no_change",
        }
    }

    /// The sign named `name`, as [`Self::as_str`] gives it.
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "no_change" => Some(Self::NoChange),
            _ => None,
        }
    }
}

impl std::fmt::Display for StuckSign {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A sign as the rule sees it: which, what was seen, and at which of the agent's turns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignSeen {
    pub sign: StuckSign,
    /// What was seen, for a person: `no change to the worktree in 20 turns (turns 1–20)`.
    pub detail: String,
    pub turn: u32,
}

/// A sign seen on a step occurrence, as it is stored and shown.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct StuckSignSeen {
    /// `no_change`: no change to the worktree in `[agents] stuck_no_change_turns` turns.
    pub sign: StuckSign,
    /// The run that has the step (a child's, maybe).
    pub run_id: String,
    pub step_name: String,
    /// The step's iteration in its loop; 0 outside one.
    pub iteration: i64,
    /// The attempt (step row) that saw it.
    pub step_id: String,
    /// That attempt's agent run.
    pub agent_run_id: Option<String>,
    /// What was seen, such as `no change to the worktree in 20 turns (turns 1–20)`.
    pub detail: String,
    /// The agent's turn when it was seen.
    pub turn: u32,
    /// When it was seen (RFC 3339).
    pub seen_at: String,
}

impl StuckSignSeen {
    /// `stuck (no_change): no change to the worktree in 20 turns (turns 1–20)`: the line a view
    /// shows under the step, which adds its own indentation.
    pub fn line(&self) -> String {
        format!("stuck ({}): {}", self.sign, self.detail)
    }

    /// `implement: no change to the worktree in 20 turns (turns 1–20)`.
    pub fn describe(&self) -> String {
        format!("{}: {}", self.step_name, self.detail)
    }
}

// ---------------------------------------------------------------------------------------
// The rule
// ---------------------------------------------------------------------------------------

/// The sign `no_change` on one attempt of an agent step: fed the lines of the agent's
/// stream-json log ([`Self::on_line`]) and, when it asks ([`Self::wants_sample`]), the
/// worktree's state as a git tree ([`Self::on_sample`]). Gives the sign at most once.
#[derive(Debug, Clone)]
pub struct NoChangeWatch {
    threshold: u32,
    turns: u32,
    message_ids: HashSet<String>,
    /// The open calls of an edit tool, by tool-use ID.
    edit_calls: HashSet<String>,
    /// A successful edit since the last read of the worktree.
    edited: bool,
    /// The worktree's tree at the last read that found it changed, or at the first read.
    tree: Option<String>,
    /// The turn from which the worktree is known to have stayed the same.
    since_turn: u32,
    last_sample_turn: Option<u32>,
    fired: bool,
}

impl NoChangeWatch {
    /// A watch that gives the sign after `threshold` turns without a change.
    pub fn new(threshold: u32) -> Self {
        Self {
            threshold: threshold.max(1),
            turns: 0,
            message_ids: HashSet::new(),
            edit_calls: HashSet::new(),
            edited: false,
            tree: None,
            since_turn: 0,
            last_sample_turn: None,
            fired: false,
        }
    }

    /// The watch for an agent step, or `None` when the sign doesn't apply: the step isn't meant
    /// to change files (`can_commit` false: reading, planning and reviewing steps), or
    /// `[agents] stuck_no_change_turns = 0` turned it off.
    pub fn for_step(can_commit: bool, agents: &AgentsConfig) -> Option<Self> {
        if !can_commit {
            return None;
        }
        agents.stuck_no_change_turns().map(Self::new)
    }

    /// The agent's turns so far.
    pub fn turns(&self) -> u32 {
        self.turns
    }

    /// Take one line of the agent's stream-json log. An assistant message of the agent's own
    /// (no `parent_tool_use_id`) is a turn, counted once however many lines it has; a helper's
    /// adds none. A successful call of an edit tool, the agent's or a helper's, asks for a read
    /// of the worktree. Anything else, and a line that isn't JSON, is passed over.
    pub fn on_line(&mut self, line: &str) {
        let line = line.trim();
        if line.is_empty() {
            return;
        }
        let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
            return;
        };
        let content = value
            .pointer("/message/content")
            .and_then(serde_json::Value::as_array);
        match value.get("type").and_then(serde_json::Value::as_str) {
            Some("assistant") => {
                let own = value
                    .get("parent_tool_use_id")
                    .is_none_or(serde_json::Value::is_null);
                if own {
                    let id = value
                        .pointer("/message/id")
                        .and_then(serde_json::Value::as_str);
                    let new = match id {
                        Some(id) => self.message_ids.insert(id.to_string()),
                        None => true,
                    };
                    if new {
                        self.turns += 1;
                    }
                }
                for block in content.into_iter().flatten() {
                    let is_edit = block.get("type").and_then(serde_json::Value::as_str)
                        == Some("tool_use")
                        && block
                            .get("name")
                            .and_then(serde_json::Value::as_str)
                            .is_some_and(|n| EDIT_TOOLS.contains(&n));
                    if let (true, Some(id)) =
                        (is_edit, block.get("id").and_then(serde_json::Value::as_str))
                    {
                        self.edit_calls.insert(id.to_string());
                    }
                }
            }
            Some("user") => {
                for block in content.into_iter().flatten() {
                    if block.get("type").and_then(serde_json::Value::as_str) != Some("tool_result")
                    {
                        continue;
                    }
                    let Some(id) = block.get("tool_use_id").and_then(serde_json::Value::as_str)
                    else {
                        continue;
                    };
                    let failed = block
                        .get("is_error")
                        .and_then(serde_json::Value::as_bool)
                        .unwrap_or(false);
                    if self.edit_calls.remove(id) && !failed {
                        self.edited = true;
                    }
                }
            }
            _ => {}
        }
    }

    /// Whether the worktree's state should be read now: never once the sign was given; else at
    /// the first chance, after a successful edit, [`SAMPLE_TURNS`] turns after the last read, and
    /// at the turn the threshold is reached.
    pub fn wants_sample(&self) -> bool {
        if self.fired {
            return false;
        }
        let Some(last) = self.last_sample_turn else {
            return true;
        };
        self.edited
            || self.turns >= last + SAMPLE_TURNS
            || (self.turns > last && self.turns >= self.since_turn + self.threshold)
    }

    /// Take the worktree's state now, `None` when it couldn't be read. Gives the sign when the
    /// worktree has stayed the same for the threshold's turns, once.
    pub fn on_sample(&mut self, tree: Option<&str>) -> Option<SignSeen> {
        self.last_sample_turn = Some(self.turns);
        self.edited = false;
        let tree = tree?;
        match &self.tree {
            None => self.tree = Some(tree.to_string()),
            Some(before) if before == tree => {}
            Some(_) => {
                self.tree = Some(tree.to_string());
                self.since_turn = self.turns;
            }
        }
        let unchanged = self.turns.saturating_sub(self.since_turn);
        if self.fired || unchanged < self.threshold {
            return None;
        }
        self.fired = true;
        Some(SignSeen {
            sign: StuckSign::NoChange,
            detail: no_change_detail(unchanged, self.since_turn + 1, self.turns),
            turn: self.turns,
        })
    }
}

/// `no change to the worktree in 20 turns (turns 1–20)`.
fn no_change_detail(turns: u32, from: u32, to: u32) -> String {
    format!("no change to the worktree in {turns} turns (turns {from}\u{2013}{to})")
}

// ---------------------------------------------------------------------------------------
// While a step runs
// ---------------------------------------------------------------------------------------

/// The step occurrence an attempt belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepOccurrence {
    pub workflow_run_id: String,
    /// The attempt's step row.
    pub step_id: String,
    pub step_name: String,
    pub iteration: i64,
}

/// The signs of one attempt of an agent step, read from its log file and its worktree while it
/// runs ([`Self::poll`]). Everything about the log and git is best-effort: a log that can't be
/// read gives no turns, and a tree git can't make tells nothing.
pub struct StuckWatch {
    occurrence: StepOccurrence,
    agent_run_id: String,
    log_path: PathBuf,
    worktree: PathBuf,
    watch: NoChangeWatch,
    offset: u64,
    last_poll: Option<Instant>,
    min_interval: Duration,
}

impl StuckWatch {
    /// The watch of the attempt `occurrence` whose agent run is `agent_run_id`, writing its log
    /// to `log_path`, in the worktree `worktree`; `None` when no sign applies
    /// ([`NoChangeWatch::for_step`]).
    pub fn for_step(
        can_commit: bool,
        agents: &AgentsConfig,
        occurrence: StepOccurrence,
        agent_run_id: &str,
        log_path: PathBuf,
        worktree: PathBuf,
    ) -> Option<Self> {
        let watch = NoChangeWatch::for_step(can_commit, agents)?;
        Some(Self {
            occurrence,
            agent_run_id: agent_run_id.to_string(),
            log_path,
            worktree,
            watch,
            offset: 0,
            last_poll: None,
            min_interval: POLL_INTERVAL,
        })
    }

    /// With `interval` as the least time between two reads of the log (tests use none).
    pub fn with_min_interval(mut self, interval: Duration) -> Self {
        self.min_interval = interval;
        self
    }

    /// The agent run whose events drive the watch.
    pub fn agent_run_id(&self) -> &str {
        &self.agent_run_id
    }

    pub fn occurrence(&self) -> &StepOccurrence {
        &self.occurrence
    }

    /// Read what the log has gained since the last call and, when the rule asks, the worktree's
    /// state. Gives a sign the first time it is seen. At most once per
    /// [`Self::with_min_interval`].
    pub fn poll(&mut self) -> Option<StuckSignSeen> {
        let worktree = self.worktree.clone();
        self.poll_with(Instant::now(), &mut || {
            crate::workflow::turn_limit::worktree_tree(&worktree)
        })
    }

    /// [`Self::poll`] at `now`, with `tree` reading the worktree's state.
    pub fn poll_with(
        &mut self,
        now: Instant,
        tree: &mut dyn FnMut() -> Option<String>,
    ) -> Option<StuckSignSeen> {
        if self
            .last_poll
            .is_some_and(|last| now.duration_since(last) < self.min_interval)
        {
            return None;
        }
        self.last_poll = Some(now);
        self.read_new_lines();
        // One read of the worktree after the new lines: it is the worktree's state now, so it
        // belongs to the latest turn.
        if !self.watch.wants_sample() {
            return None;
        }
        let seen = self.watch.on_sample(tree().as_deref())?;
        Some(StuckSignSeen {
            sign: seen.sign,
            run_id: self.occurrence.workflow_run_id.clone(),
            step_name: self.occurrence.step_name.clone(),
            iteration: self.occurrence.iteration,
            step_id: self.occurrence.step_id.clone(),
            agent_run_id: Some(self.agent_run_id.clone()),
            detail: seen.detail,
            turn: seen.turn,
            seen_at: Utc::now().to_rfc3339(),
        })
    }

    /// Feed the complete lines the log gained since the last read to the rule. A log that got
    /// shorter was written again: it is read from the start, and a message seen before isn't a
    /// new turn.
    fn read_new_lines(&mut self) {
        let Ok(mut file) = std::fs::File::open(&self.log_path) else {
            return;
        };
        let Ok(len) = file.metadata().map(|m| m.len()) else {
            return;
        };
        if len < self.offset {
            self.offset = 0;
        }
        if len == self.offset || file.seek(SeekFrom::Start(self.offset)).is_err() {
            return;
        }
        let mut buf = Vec::new();
        if file.read_to_end(&mut buf).is_err() {
            return;
        }
        // A line still being written is read next time.
        let Some(end) = buf.iter().rposition(|b| *b == b'\n') else {
            return;
        };
        let complete = &buf[..=end];
        for line in String::from_utf8_lossy(complete).lines() {
            self.watch.on_line(line);
        }
        self.offset += complete.len() as u64;
    }
}

/// What [`note_seen`] needs to send a sign's notification.
#[derive(Clone)]
pub struct StuckNotify {
    pub config: Config,
    /// The database the notification's dedup claims go to: the caller's, never
    /// `config::db_path()`.
    pub db_path: PathBuf,
}

/// Record `seen` and, the first time for its step occurrence and sign, send its
/// `agent_run.stuck_sign` notification through `notify`. Returns whether it was new.
pub fn note_seen(
    conn: &Connection,
    seen: &StuckSignSeen,
    notify: Option<&StuckNotify>,
) -> Result<bool> {
    if !record(conn, seen)? {
        return Ok(false);
    }
    tracing::info!(
        run_id = seen.run_id.as_str(),
        step = seen.step_name.as_str(),
        "stuck sign {}: {}",
        seen.sign,
        seen.detail
    );
    if let Some(notify) = notify {
        fire_notification(conn, seen, notify);
    }
    Ok(true)
}

/// Send the `agent_run.stuck_sign` notification of `seen`. A run that can't be read leaves the
/// run's fields empty.
fn fire_notification(conn: &Connection, seen: &StuckSignSeen, notify: &StuckNotify) {
    let run = crate::workflow::get_workflow_run(conn, &seen.run_id).unwrap_or_else(|e| {
        tracing::warn!(
            run_id = seen.run_id.as_str(),
            "stuck sign: reading the run: {e}"
        );
        None
    });
    let target_label = run.as_ref().and_then(|r| r.target_label.clone());
    let (repo_slug, branch) = crate::notify::parse_target_label(target_label.as_deref());
    let args = crate::notify::StuckSignArgs {
        seen,
        workflow_name: run.as_ref().map_or("", |r| r.run.workflow_name.as_str()),
        target_label: target_label.as_deref(),
        repo_slug,
        branch,
        repo_id: run.as_ref().and_then(|r| r.repo_id.as_deref()),
        worktree_id: run.as_ref().and_then(|r| r.worktree_id.as_deref()),
    };
    crate::notify::fire_stuck_sign_notification(
        conn,
        &notify.config.notifications,
        notify.config.notify_hooks(),
        Arc::new(crate::notify::SqliteDedupStore::new(notify.db_path.clone())),
        &args,
    );
}

// ---------------------------------------------------------------------------------------
// The table
// ---------------------------------------------------------------------------------------

const COLUMNS: &str =
    "sign, workflow_run_id, step_name, iteration, step_id, agent_run_id, detail, turn, seen_at";

/// A row, or `None` for a sign this binary doesn't know.
fn from_row(r: &Row<'_>) -> rusqlite::Result<Option<StuckSignSeen>> {
    let sign: String = r.get(0)?;
    let Some(sign) = StuckSign::parse(&sign) else {
        return Ok(None);
    };
    Ok(Some(StuckSignSeen {
        sign,
        run_id: r.get(1)?,
        step_name: r.get(2)?,
        iteration: r.get(3)?,
        step_id: r.get(4)?,
        agent_run_id: r.get(5)?,
        detail: r.get(6)?,
        turn: r.get(7)?,
        seen_at: r.get(8)?,
    }))
}

/// Store `seen`, unless its step occurrence already has the sign. Returns whether it was stored.
pub fn record(conn: &Connection, seen: &StuckSignSeen) -> Result<bool> {
    let inserted = conn.execute(
        &format!(
            "INSERT OR IGNORE INTO agent_stuck_signs ({COLUMNS}) VALUES (:sign, :run, :step, \
             :iteration, :step_id, :agent_run, :detail, :turn, :seen_at)"
        ),
        named_params! {
            ":sign": seen.sign.as_str(),
            ":run": seen.run_id,
            ":step": seen.step_name,
            ":iteration": seen.iteration,
            ":step_id": seen.step_id,
            ":agent_run": seen.agent_run_id,
            ":detail": seen.detail,
            ":turn": seen.turn,
            ":seen_at": seen.seen_at,
        },
    )?;
    Ok(inserted > 0)
}

/// Record that the caller reports `seen` (`queue wait`). True only the first time: of several
/// callers only one gets true.
pub fn claim(conn: &Connection, seen: &StuckSignSeen, now: DateTime<Utc>) -> Result<bool> {
    let changed = conn.execute(
        "UPDATE agent_stuck_signs SET reported_at = :now \
         WHERE workflow_run_id = :run AND step_name = :step AND iteration = :iteration \
           AND sign = :sign AND reported_at IS NULL",
        named_params! {
            ":now": now.to_rfc3339(),
            ":run": seen.run_id,
            ":step": seen.step_name,
            ":iteration": seen.iteration,
            ":sign": seen.sign.as_str(),
        },
    )?;
    Ok(changed > 0)
}

/// The signs seen in run `root` and the runs below it, the first seen first.
pub fn signs_of_run_tree(conn: &Connection, root: &str) -> Result<Vec<StuckSignSeen>> {
    select_in_tree(conn, root, "")
}

/// The signs of run `root` and the runs below it that no `queue wait` has returned yet, the
/// first seen first.
pub fn unreported_of_run_tree(conn: &Connection, root: &str) -> Result<Vec<StuckSignSeen>> {
    select_in_tree(conn, root, "AND reported_at IS NULL")
}

fn select_in_tree(conn: &Connection, root: &str, filter: &str) -> Result<Vec<StuckSignSeen>> {
    Ok(select_in_trees(conn, &[root], filter)?
        .remove(root)
        .unwrap_or_default())
}

/// [`signs_of_run_tree`] of each of `roots`, in one query however many there are (#4666): root →
/// its signs, the first seen first. A sign of a run in the trees of two roots is in each. A root
/// without signs isn't in the map; no roots read nothing.
pub fn signs_of_run_trees(
    conn: &Connection,
    roots: &[&str],
) -> Result<HashMap<String, Vec<StuckSignSeen>>> {
    select_in_trees(conn, roots, "")
}

/// The signs of the trees of `roots` that `filter` (a leading `AND` clause on the table) keeps,
/// by root, each tree's in the order of [`select_in_tree`].
fn select_in_trees(
    conn: &Connection,
    roots: &[&str],
    filter: &str,
) -> Result<HashMap<String, Vec<StuckSignSeen>>> {
    let roots = crate::db::unique_ids(roots.iter().copied());
    let mut out: HashMap<String, Vec<StuckSignSeen>> = HashMap::new();
    if roots.is_empty() {
        return Ok(out);
    }
    let rows = query_collect(
        conn,
        &format!(
            "{ROOTS_TREE_CTE},
             runs(root, id) AS (SELECT DISTINCT root, id FROM tree)
             SELECT {COLUMNS}, t.root FROM runs t \
             JOIN agent_stuck_signs ON workflow_run_id = t.id {filter} \
             ORDER BY seen_at, step_name"
        ),
        named_params! { ":roots": crate::db::json_ids(&roots)? },
        |r| Ok((r.get::<_, String>(9)?, from_row(r)?)),
    )?;
    for (root, sign) in rows {
        if let Some(sign) = sign {
            out.entry(root).or_default().push(sign);
        }
    }
    Ok(out)
}

/// The signs of `signs` that the attempt (step row) `step_id` saw.
pub fn signs_for_step<'a>(
    signs: &'a [StuckSignSeen],
    step_id: &'a str,
) -> impl Iterator<Item = &'a StuckSignSeen> + 'a {
    signs.iter().filter(move |s| s.step_id == step_id)
}

/// The signs of the step occurrence `step_name`, `iteration` of run `run_id`.
pub fn signs_of_occurrence(
    conn: &Connection,
    run_id: &str,
    step_name: &str,
    iteration: i64,
) -> Result<Vec<StuckSignSeen>> {
    let rows = query_collect(
        conn,
        &format!(
            "SELECT {COLUMNS} FROM agent_stuck_signs \
             WHERE workflow_run_id = :run AND step_name = :step AND iteration = :iteration \
             ORDER BY seen_at"
        ),
        named_params! { ":run": run_id, ":step": step_name, ":iteration": iteration },
        from_row,
    )?;
    Ok(rows.into_iter().flatten().collect())
}

/// [`signs_of_run_tree`], with a failed read logged as none: a sign is never worth failing a view.
pub fn signs_of_run_tree_or_none(conn: &Connection, root: &str) -> Vec<StuckSignSeen> {
    signs_of_run_tree(conn, root).unwrap_or_else(|e| {
        tracing::warn!(run_id = root, "reading the stuck signs failed: {e}");
        Vec::new()
    })
}

#[cfg(test)]
mod tests;
