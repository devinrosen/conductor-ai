//! Agent steps stopped at their turn limit (#4089).
//!
//! runkon gives such a stop a cause of its own ([`StepFailureCause::TurnLimit`]) and retries it
//! at most once in a row, while the step's `retries` allow it: the first stop goes on by itself in
//! a new attempt, and a second one in a row fails the step. This module is conductor's part:
//!
//! - **The limit given to one step of one run** (`step_turn_limits`): `queue retry` and
//!   `workflow resume` with `--from-step <step> --max-turns N` set it, and the agent executor uses
//!   it ahead of the step's `max_turns` in the `.wf` file and the config
//!   ([`effective_max_turns`]). An explicit retry or resume of the run replaces it; the runner's
//!   own resumes leave it, so it survives a restart of the runner or the engine.
//! - **Each stop** (`turn_limit_stops`), with the worktree's state then (a git tree made through
//!   a temporary index, untracked files included), and what changed since the stop before it of
//!   the same step occurrence ([`note_stop`]).
//! - **The words** a stop is shown with: "continued after N turns" on an attempt that went on
//!   ([`continued_after`]), and the reason of a run that failed at its second stop in a row
//!   ([`stop_text`], [`describe_step`]).
//!
//! All SQL on both tables is here.

use std::path::Path;
use std::process::Command;

use chrono::{DateTime, Utc};
use runkon_flow::dsl::{WorkflowDef, WorkflowNode};
use runkon_flow::types::StepFailureCause;
use rusqlite::{named_params, Connection, OptionalExtension, Row};

use crate::config::AgentsConfig;
use crate::error::Result;
use crate::workflow::{WorkflowRunStep, WorkflowStepStatus};

/// What a second stop in a row says when the worktree didn't change between the two.
pub const NOTHING_CHANGED: &str = "nothing changed since the last stop";
/// The refusal of `--max-turns` without a step to resume from.
pub const MAX_TURNS_NEEDS_STEP: &str =
    "--max-turns needs --from-step <step>: the limit holds for that one step";
/// The refusal of `--max-turns 0`.
pub const MAX_TURNS_AT_LEAST_ONE: &str = "--max-turns must be at least 1";
/// The refusal of a `max_turns` that isn't a whole number of turns.
pub const MAX_TURNS_WHOLE_NUMBER: &str = "max_turns must be a whole number of 1 or more";
/// How many changed paths a stop keeps.
const PATHS_KEPT: usize = 10;
/// How many of them its text names.
const PATHS_SHOWN: usize = 3;

// ---------------------------------------------------------------------------------------
// The limit given to one step of one run
// ---------------------------------------------------------------------------------------

/// Who set a step's limit, as `step_turn_limits.set_by` stores it.
pub const SET_BY_PERSON: &str = "person";
/// An agent's (a limited caller's) limit.
pub const SET_BY_AGENT: &str = "agent";

/// Give step `step_name` of run `run_id` a limit of `max_turns`, in place of any the run's steps
/// had: an explicit retry or resume sets the limit of one step only.
pub fn set_step_turn_limit(
    conn: &Connection,
    run_id: &str,
    step_name: &str,
    max_turns: u32,
    set_by: &str,
    now: DateTime<Utc>,
) -> Result<()> {
    clear_step_turn_limits(conn, run_id)?;
    conn.execute(
        "INSERT INTO step_turn_limits (workflow_run_id, step_name, max_turns, set_by, set_at) \
         VALUES (:run, :step, :max, :by, :at)",
        named_params! {
            ":run": run_id,
            ":step": step_name,
            ":max": max_turns,
            ":by": set_by,
            ":at": now.to_rfc3339(),
        },
    )?;
    Ok(())
}

/// Forget the limits given to the steps of run `run_id`: a retry or resume without `--max-turns`
/// has the usual limit again. Returns how many there were.
pub fn clear_step_turn_limits(conn: &Connection, run_id: &str) -> Result<usize> {
    Ok(conn.execute(
        "DELETE FROM step_turn_limits WHERE workflow_run_id = :run",
        named_params! { ":run": run_id },
    )?)
}

/// What an explicit retry or resume of run `run_id` leaves: the limit `limit` gives (a step and its
/// turns), or none.
pub fn replace_step_turn_limit(
    conn: &Connection,
    run_id: &str,
    limit: Option<(&str, u32)>,
    set_by: &str,
    now: DateTime<Utc>,
) -> Result<()> {
    match limit {
        Some((step, max_turns)) => set_step_turn_limit(conn, run_id, step, max_turns, set_by, now),
        None => clear_step_turn_limits(conn, run_id).map(|_| ()),
    }
}

/// A limit given to a step of a run, as the table keeps it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepLimit {
    pub step_name: String,
    pub max_turns: u32,
    pub set_by: String,
    pub set_at: String,
}

/// The limits given to the steps of run `run_id`, to put back ([`restore_step_turn_limits`]) when
/// a change that replaced them is refused after all.
pub fn step_turn_limits(conn: &Connection, run_id: &str) -> Result<Vec<StepLimit>> {
    let mut stmt = conn.prepare(
        "SELECT step_name, max_turns, set_by, set_at FROM step_turn_limits \
         WHERE workflow_run_id = :run ORDER BY step_name",
    )?;
    let rows = stmt.query_map(named_params! { ":run": run_id }, |r| {
        Ok(StepLimit {
            step_name: r.get(0)?,
            max_turns: r.get(1)?,
            set_by: r.get(2)?,
            set_at: r.get(3)?,
        })
    })?;
    Ok(rows.collect::<std::result::Result<_, _>>()?)
}

/// Make `limits` the limits of the steps of run `run_id` again, in place of any it has now. All or
/// nothing: a failure leaves the limits as they were, and names the run.
pub fn restore_step_turn_limits(
    conn: &Connection,
    run_id: &str,
    limits: &[StepLimit],
) -> Result<()> {
    let put = || -> Result<()> {
        let tx = conn.unchecked_transaction()?;
        clear_step_turn_limits(&tx, run_id)?;
        for limit in limits {
            tx.execute(
                "INSERT INTO step_turn_limits (workflow_run_id, step_name, max_turns, set_by, \
                 set_at) VALUES (:run, :step, :max, :by, :at)",
                named_params! {
                    ":run": run_id,
                    ":step": limit.step_name,
                    ":max": limit.max_turns,
                    ":by": limit.set_by,
                    ":at": limit.set_at,
                },
            )?;
        }
        tx.commit()?;
        Ok(())
    };
    put().map_err(|e| {
        crate::error::ConductorError::Workflow(format!(
            "putting back the turn limits of run {run_id}: {e}"
        ))
    })
}

/// [`restore_step_turn_limits`], for a retry that is refused: the failure is logged (it names the
/// run), as the run isn't retried and the next retry sets its limits anyway.
pub fn put_back_turns(conn: &Connection, run_id: &str, previous: &[StepLimit]) {
    if let Err(e) = restore_step_turn_limits(conn, run_id, previous) {
        tracing::warn!("a refused retry left the turn limits changed: {e}");
    }
}

/// What a retry with `--max-turns` does to run `run_id` before the retry is stored (#4089): checks
/// `limit` (a step and its turns) against the run's definition, then replaces the run's limits
/// with it, or clears them when there is none, and returns the limits it replaced, to put back
/// ([`restore_step_turn_limits`]) if the retry is refused. The one write the queue's retry and the
/// API's share. The inner `Err` is a refusal in words for the caller.
pub fn give_retry_turns(
    conn: &Connection,
    run_id: &str,
    limit: Option<(&str, u32)>,
    set_by: &str,
    now: DateTime<Utc>,
) -> Result<std::result::Result<Vec<StepLimit>, String>> {
    if let Some((step, n)) = limit {
        if let Err(message) = check_max_turns_for_run(conn, run_id, Some(step), n)? {
            return Ok(Err(message));
        }
    }
    let tx = conn.unchecked_transaction()?;
    let previous = step_turn_limits(&tx, run_id)?;
    replace_step_turn_limit(&tx, run_id, limit, set_by, now)?;
    tx.commit()?;
    Ok(Ok(previous))
}

/// The limit given to step `step_name` of run `run_id`, when it has one.
pub fn step_turn_limit(conn: &Connection, run_id: &str, step_name: &str) -> Result<Option<u32>> {
    Ok(conn
        .query_row(
            "SELECT max_turns FROM step_turn_limits \
             WHERE workflow_run_id = :run AND step_name = :step",
            named_params! { ":run": run_id, ":step": step_name },
            |r| r.get::<_, u32>(0),
        )
        .optional()?)
}

/// The turn limit of an agent step: the one given to this step of this run (`given`), else the
/// step's `max_turns` in the `.wf` file (`wf_step`), else the config's
/// ([`AgentsConfig::workflow_max_turns`]). A given limit holds also with
/// `enforce_turn_limit = false`, since it was asked for.
pub fn effective_max_turns(
    given: Option<u32>,
    wf_step: Option<u32>,
    agents: &AgentsConfig,
) -> Option<u32> {
    given.or_else(|| agents.workflow_max_turns(wf_step))
}

/// The turns a retry with more turns is suggested: twice the limit the step stopped at.
pub fn suggested_max_turns(limit: u32) -> u32 {
    limit.saturating_mul(2).max(1)
}

// ---------------------------------------------------------------------------------------
// The worktree at a stop
// ---------------------------------------------------------------------------------------

/// What changed in the worktree between two stops.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TreeDiff {
    pub files: u32,
    pub insertions: u32,
    pub deletions: u32,
    /// The first [`PATHS_KEPT`] changed paths.
    pub paths: Vec<String>,
}

impl TreeDiff {
    /// Nothing changed.
    pub fn is_empty(&self) -> bool {
        self.files == 0
    }

    /// `3 files, +120 -14 (src/a.rs, src/b.rs, src/c.rs, …)`.
    pub fn describe(&self) -> String {
        let files = if self.files == 1 {
            "1 file".to_string()
        } else {
            format!("{} files", self.files)
        };
        let mut shown: Vec<&str> = self
            .paths
            .iter()
            .take(PATHS_SHOWN)
            .map(String::as_str)
            .collect();
        if self.files as usize > shown.len() {
            shown.push("…");
        }
        let paths = if shown.is_empty() {
            String::new()
        } else {
            format!(" ({})", shown.join(", "))
        };
        format!("{files}, +{} -{}{paths}", self.insertions, self.deletions)
    }
}

/// `git` in `dir` with `args`, through the index file `index` when given: its stdout, or `None`
/// when it failed (logged).
fn git_in(dir: &Path, index: Option<&Path>, args: &[&str]) -> Option<String> {
    let mut cmd = Command::new("git");
    cmd.args(args).current_dir(dir);
    if let Some(index) = index {
        cmd.env("GIT_INDEX_FILE", index);
    }
    let out = match cmd.output() {
        Ok(out) => out,
        Err(e) => {
            tracing::debug!("turn limit: git {args:?} in {}: {e}", dir.display());
            return None;
        }
    };
    if !out.status.success() {
        tracing::debug!(
            "turn limit: git {args:?} in {} failed: {}",
            dir.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        );
        return None;
    }
    String::from_utf8(out.stdout).ok()
}

/// Copy the real index of the worktree in `dir` to `dest`. `false` when it has none or the copy
/// failed. The real index is only read.
fn seed_index_from_real(dir: &Path, dest: &Path) -> bool {
    let Some(path) = git_in(dir, None, &["rev-parse", "--git-path", "index"]) else {
        return false;
    };
    let src = dir.join(path.trim());
    std::fs::copy(src, dest).is_ok()
}

/// The worktree in `dir` as a git tree object: its committed files with every change on top,
/// untracked files that aren't ignored included. Made through a temporary index, so the real
/// index is untouched. `None` when git couldn't make it, for example outside a repository.
pub fn worktree_tree(dir: &Path) -> Option<String> {
    let tmp = tempfile::tempdir().ok()?;
    let index = tmp.path().join("index");
    // A copy of the real index has its stat cache warm, so `add -A` hashes only the files whose
    // stat changed, not the whole tree. Without one (or when it can't be copied), start from HEAD.
    if !seed_index_from_real(dir, &index)
        && git_in(dir, Some(&index), &["read-tree", "HEAD"]).is_none()
    {
        // A repository without a commit yet.
        git_in(dir, Some(&index), &["read-tree", "--empty"])?;
    }
    git_in(dir, Some(&index), &["add", "-A"])?;
    let tree = git_in(dir, Some(&index), &["write-tree"])?;
    let tree = tree.trim();
    (!tree.is_empty()).then(|| tree.to_string())
}

/// What changed from the tree `from` to the tree `to`, both of the repository in `dir`. `None`
/// when git couldn't tell.
pub fn tree_diff(dir: &Path, from: &str, to: &str) -> Option<TreeDiff> {
    let out = git_in(dir, None, &["diff", "--numstat", "--no-renames", from, to])?;
    Some(parse_numstat(&out))
}

/// `git diff --numstat` output as a [`TreeDiff`]. A binary file counts no lines.
fn parse_numstat(out: &str) -> TreeDiff {
    let mut diff = TreeDiff::default();
    for line in out.lines().filter(|l| !l.trim().is_empty()) {
        let mut parts = line.splitn(3, '\t');
        let insertions = parts.next().and_then(|n| n.parse::<u32>().ok());
        let deletions = parts.next().and_then(|n| n.parse::<u32>().ok());
        let Some(path) = parts.next() else {
            continue;
        };
        diff.files += 1;
        diff.insertions = diff.insertions.saturating_add(insertions.unwrap_or(0));
        diff.deletions = diff.deletions.saturating_add(deletions.unwrap_or(0));
        if diff.paths.len() < PATHS_KEPT {
            diff.paths.push(path.to_string());
        }
    }
    diff
}

// ---------------------------------------------------------------------------------------
// The stops
// ---------------------------------------------------------------------------------------

/// One attempt of an agent step that stopped at its turn limit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnLimitStop {
    pub id: String,
    pub workflow_run_id: String,
    /// The failed attempt's step row.
    pub step_id: String,
    pub step_name: String,
    pub iteration: i64,
    pub turns: u32,
    pub limit: u32,
    /// The worktree's tree then, when git could make it.
    pub tree: Option<String>,
    /// The attempt before it of the same step occurrence stopped at its limit too.
    pub follows_stop: bool,
    /// What changed since that stop; `None` when it isn't a second stop or git couldn't tell.
    pub diff: Option<TreeDiff>,
    pub stopped_at: String,
}

const STOP_COLUMNS: &str = "id, workflow_run_id, step_id, step_name, iteration, turns, \
     turn_limit, tree, follows_stop, changed_files, insertions, deletions, files, stopped_at";

fn stop_from_row(r: &Row<'_>) -> rusqlite::Result<TurnLimitStop> {
    let changed: Option<u32> = r.get(9)?;
    let files: Option<String> = r.get(12)?;
    let diff = match changed {
        Some(files_changed) => Some(TreeDiff {
            files: files_changed,
            insertions: r.get::<_, Option<u32>>(10)?.unwrap_or(0),
            deletions: r.get::<_, Option<u32>>(11)?.unwrap_or(0),
            paths: files
                .as_deref()
                .and_then(|f| serde_json::from_str(f).ok())
                .unwrap_or_default(),
        }),
        None => None,
    };
    Ok(TurnLimitStop {
        id: r.get(0)?,
        workflow_run_id: r.get(1)?,
        step_id: r.get(2)?,
        step_name: r.get(3)?,
        iteration: r.get(4)?,
        turns: r.get(5)?,
        limit: r.get(6)?,
        tree: r.get(7)?,
        follows_stop: r.get(8)?,
        diff,
        stopped_at: r.get(13)?,
    })
}

/// Store `stop`.
pub fn record_stop(conn: &Connection, stop: &TurnLimitStop) -> Result<()> {
    let paths = stop
        .diff
        .as_ref()
        .map(|d| serde_json::json!(d.paths).to_string());
    conn.execute(
        &format!(
            "INSERT INTO turn_limit_stops ({STOP_COLUMNS}) VALUES (:id, :run, :step_id, :step, \
             :iteration, :turns, :limit, :tree, :follows, :changed, :ins, :del, :files, :at)"
        ),
        named_params! {
            ":id": stop.id,
            ":run": stop.workflow_run_id,
            ":step_id": stop.step_id,
            ":step": stop.step_name,
            ":iteration": stop.iteration,
            ":turns": stop.turns,
            ":limit": stop.limit,
            ":tree": stop.tree,
            ":follows": stop.follows_stop,
            ":changed": stop.diff.as_ref().map(|d| d.files),
            ":ins": stop.diff.as_ref().map(|d| d.insertions),
            ":del": stop.diff.as_ref().map(|d| d.deletions),
            ":files": paths,
            ":at": stop.stopped_at,
        },
    )?;
    Ok(())
}

/// The stop recorded for the step row `step_id`, when that attempt stopped at its limit.
pub fn stop_for_step(conn: &Connection, step_id: &str) -> Result<Option<TurnLimitStop>> {
    Ok(conn
        .query_row(
            &format!(
                "SELECT {STOP_COLUMNS} FROM turn_limit_stops WHERE step_id = :id \
                 ORDER BY stopped_at DESC LIMIT 1"
            ),
            named_params! { ":id": step_id },
            stop_from_row,
        )
        .optional()?)
}

/// The turns and the limit of a step row that failed at its turn limit.
pub fn turn_limit_cause(step: &WorkflowRunStep) -> Option<(u32, u32)> {
    match step.failure_cause.as_ref()? {
        StepFailureCause::TurnLimit { turns, limit } => Some((*turns, *limit)),
        _ => None,
    }
}

/// The attempt of `step`'s occurrence (same run, name, iteration and position) that ran before
/// it: its row ID and its stored `failure_cause`.
fn previous_attempt(
    conn: &Connection,
    step: &WorkflowRunStep,
) -> Result<Option<(String, Option<String>)>> {
    Ok(conn
        .query_row(
            "SELECT id, failure_cause FROM workflow_run_steps \
             WHERE workflow_run_id = :run AND step_name = :name AND iteration = :iteration \
               AND position = :position AND id <> :id \
               AND (started_at IS NULL OR :started IS NULL OR started_at <= :started) \
             ORDER BY started_at DESC, retry_count DESC LIMIT 1",
            named_params! {
                ":run": step.workflow_run_id,
                ":name": step.step_name,
                ":iteration": step.iteration,
                ":position": step.position,
                ":id": step.id,
                ":started": step.started_at,
            },
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?)
}

/// Record that the attempt in the step row `step_id` stopped at its limit after `turns` turns of
/// `limit`, with `tree`, the worktree in `working_dir` as [`worktree_tree`] read it then. When the
/// attempt before it of the same step occurrence stopped too, what changed since is recorded with
/// it. Everything about the worktree is best-effort: a git failure leaves the tree and the diff
/// unknown.
pub fn note_stop(
    conn: &Connection,
    step_id: &str,
    working_dir: &Path,
    tree: Option<String>,
    turns: u32,
    limit: u32,
    now: DateTime<Utc>,
) -> Result<Option<TurnLimitStop>> {
    let Some(step) = crate::workflow::get_step_by_id(conn, step_id)? else {
        return Ok(None);
    };
    let previous = match previous_attempt(conn, &step)? {
        Some((id, Some(cause)))
            if StepFailureCause::from_json(&cause).is_some_and(|c| c.is_turn_limit()) =>
        {
            Some(stop_for_step(conn, &id)?)
        }
        _ => None,
    };
    let follows_stop = previous.is_some();
    let diff = match (previous.flatten().and_then(|p| p.tree), tree.as_deref()) {
        (Some(before), Some(now_tree)) if before == now_tree => Some(TreeDiff::default()),
        (Some(before), Some(now_tree)) => tree_diff(working_dir, &before, now_tree),
        _ => None,
    };
    let stop = TurnLimitStop {
        id: crate::new_id(),
        workflow_run_id: step.workflow_run_id.clone(),
        step_id: step.id.clone(),
        step_name: step.step_name.clone(),
        iteration: step.iteration,
        turns,
        limit,
        tree,
        follows_stop,
        diff,
        stopped_at: now.to_rfc3339(),
    };
    record_stop(conn, &stop)?;
    Ok(Some(stop))
}

// ---------------------------------------------------------------------------------------
// The words
// ---------------------------------------------------------------------------------------

/// `1 turn`, `40 turns`.
fn turns_words(turns: u32) -> String {
    if turns == 1 {
        "1 turn".to_string()
    } else {
        format!("{turns} turns")
    }
}

/// The label of an attempt that stopped at its turn limit and went on.
pub fn continued_label(turns: u32) -> String {
    format!("continued after {}", turns_words(turns))
}

/// The turns `step` stopped at, when it is an attempt that stopped at its turn limit and went on
/// in a later attempt of the same occurrence among `steps` (the run's rows): such an attempt is
/// shown as "continued after N turns", not as a failure.
pub fn continued_after(step: &WorkflowRunStep, steps: &[WorkflowRunStep]) -> Option<u32> {
    if step.status != WorkflowStepStatus::Failed {
        return None;
    }
    let (turns, _) = turn_limit_cause(step)?;
    let later = steps.iter().any(|s| {
        s.id != step.id
            && s.workflow_run_id == step.workflow_run_id
            && s.step_name == step.step_name
            && s.iteration == step.iteration
            && s.position == step.position
            && (s.retry_count > step.retry_count
                || matches!(
                    (&s.started_at, &step.started_at),
                    (Some(a), Some(b)) if a > b
                ))
    });
    later.then_some(turns)
}

/// The reason of a step that failed at its turn limit: the step, the turns and the limit, and,
/// at a second stop in a row (`stop`), what changed in the worktree since the first.
pub fn stop_text(step_name: &str, turns: u32, limit: u32, stop: Option<&TurnLimitStop>) -> String {
    let twice = stop.is_some_and(|s| s.follows_stop);
    let turns = turns_words(turns);
    let mut text = if twice {
        format!(
            "stopped at its turn limit twice in a row at step {step_name} ({turns}, limit {limit})"
        )
    } else {
        format!("stopped at its turn limit at step {step_name} ({turns}, limit {limit})")
    };
    if twice {
        match stop.and_then(|s| s.diff.as_ref()) {
            Some(diff) if diff.is_empty() => {
                text.push_str("; ");
                text.push_str(NOTHING_CHANGED);
            }
            Some(diff) => {
                text.push_str("; since the last stop: ");
                text.push_str(&diff.describe());
            }
            None => text.push_str("; what changed since the last stop is unknown"),
        }
    }
    text
}

/// `text`, then the command that goes on with more turns.
pub fn with_more_turns(text: &str, command: &str) -> String {
    format!("{text}; go on with more turns: {command}")
}

/// The `queue retry` that goes on with step `step` of `label`'s run with more turns than `limit`.
pub fn queue_retry_command(label: &str, step: &str, limit: u32) -> String {
    format!(
        "conductor queue retry {label} --from-step {step} --max-turns {}",
        suggested_max_turns(limit)
    )
}

/// The `workflow resume` that goes on with step `step` of run `run_id` with more turns than
/// `limit`.
pub fn workflow_resume_command(run_id: &str, step: &str, limit: u32) -> String {
    format!(
        "conductor workflow resume {run_id} --from-step {step} --max-turns {}",
        suggested_max_turns(limit)
    )
}

/// The reason of `step`, when it failed at its turn limit ([`stop_text`] with its recorded stop),
/// followed by `; seen: <what>` for each stuck sign seen on its step occurrence (#4090). `None`
/// for any other step. A failed read of the stop is logged and leaves the diff out; one of the
/// signs leaves them out.
pub fn describe_step(conn: &Connection, step: &WorkflowRunStep) -> Option<String> {
    let (turns, limit) = turn_limit_cause(step)?;
    let stop = stop_for_step(conn, &step.id).unwrap_or_else(|e| {
        tracing::warn!("turn limit: reading the stop of step {}: {e}", step.id);
        None
    });
    let mut text = stop_text(&step.step_name, turns, limit, stop.as_ref());
    let signs = crate::workflow::stuck_signs::signs_of_occurrence(
        conn,
        &step.workflow_run_id,
        &step.step_name,
        step.iteration,
    )
    .unwrap_or_else(|e| {
        tracing::warn!(
            "turn limit: reading the stuck signs of step {}: {e}",
            step.id
        );
        Vec::new()
    });
    for sign in signs {
        text.push_str("; seen: ");
        text.push_str(&sign.detail);
    }
    Some(text)
}

// ---------------------------------------------------------------------------------------
// Which steps take `--max-turns`
// ---------------------------------------------------------------------------------------

/// What a step of a workflow definition is, for `--max-turns`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepKind {
    /// An agent call, alone or in a parallel block.
    Agent,
    ChildWorkflow,
    Script,
    Gate,
    ForEach,
}

impl StepKind {
    fn words(self) -> &'static str {
        match self {
            StepKind::Agent => "an agent step",
            StepKind::ChildWorkflow => "a child workflow",
            StepKind::Script => "a script step",
            StepKind::Gate => "a gate",
            StepKind::ForEach => "a foreach step",
        }
    }
}

/// What the step named `name` (as its rows name it) is in `def`, or `None` when `def` has no
/// such step.
pub fn step_kind(def: &WorkflowDef, name: &str) -> Option<StepKind> {
    fn walk(nodes: &[WorkflowNode], name: &str) -> Option<StepKind> {
        for node in nodes {
            let found = match node {
                WorkflowNode::Script(n) => (n.name == name).then_some(StepKind::Script),
                WorkflowNode::Call(n) => (n.agent.label() == name).then_some(StepKind::Agent),
                WorkflowNode::CallWorkflow(n) => {
                    (format!("workflow:{}", n.workflow) == name).then_some(StepKind::ChildWorkflow)
                }
                WorkflowNode::Gate(n) => (n.name == name).then_some(StepKind::Gate),
                WorkflowNode::Parallel(n) => n
                    .calls
                    .iter()
                    .any(|agent| agent.label() == name)
                    .then_some(StepKind::Agent),
                WorkflowNode::ForEach(n) => (n.name == name).then_some(StepKind::ForEach),
                WorkflowNode::While(n) => walk(&n.body, name),
                WorkflowNode::DoWhile(n) => walk(&n.body, name),
                WorkflowNode::Stop(_) => None,
                WorkflowNode::If(_)
                | WorkflowNode::Unless(_)
                | WorkflowNode::Do(_)
                | WorkflowNode::Always(_) => node.body().and_then(|body| walk(body, name)),
            };
            if found.is_some() {
                return found;
            }
        }
        None
    }
    walk(&def.body, name).or_else(|| walk(&def.always, name))
}

/// Check a `--max-turns` of `max_turns` given with the step `step` (`--from-step`), before
/// anything is written: it needs a step, at least 1, and, when the run's definition `def` is
/// known, a step of it that is an agent step. `Err` is the refusal, for a person.
pub fn check_max_turns(
    def: Option<&WorkflowDef>,
    step: Option<&str>,
    max_turns: u32,
) -> std::result::Result<(), String> {
    if max_turns == 0 {
        return Err(MAX_TURNS_AT_LEAST_ONE.to_string());
    }
    let Some(step) = step.filter(|s| !s.trim().is_empty()) else {
        return Err(MAX_TURNS_NEEDS_STEP.to_string());
    };
    let Some(def) = def else {
        return Ok(());
    };
    match step_kind(def, step) {
        Some(StepKind::Agent) => Ok(()),
        Some(kind) => Err(format!(
            "--max-turns applies to an agent step; {step} is {}",
            kind.words()
        )),
        None => Err(format!(
            "--max-turns applies to an agent step of the run; it has no step {step}"
        )),
    }
}

/// The `max_turns` an MCP tool or the API was given (#4089): none, or a whole number of at least 1
/// (a number, or a string of digits). The one place the surfaces' reading of it, and its
/// refusals, live. `Err` is the refusal, for a person.
pub fn parse_max_turns(
    value: Option<&serde_json::Value>,
) -> std::result::Result<Option<u32>, String> {
    let Some(value) = value.filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let number = value
        .as_u64()
        .or_else(|| value.as_str().and_then(|s| s.trim().parse().ok()));
    match number {
        Some(0) => Err(MAX_TURNS_AT_LEAST_ONE.to_string()),
        Some(n) => u32::try_from(n)
            .map(Some)
            .map_err(|_| MAX_TURNS_WHOLE_NUMBER.to_string()),
        None => Err(MAX_TURNS_WHOLE_NUMBER.to_string()),
    }
}

/// [`check_max_turns`] against the recorded definition of run `run_id`.
pub fn check_max_turns_for_run(
    conn: &Connection,
    run_id: &str,
    step: Option<&str>,
    max_turns: u32,
) -> Result<std::result::Result<(), String>> {
    let def = crate::workflow::step_attempts::load_run_definition(conn, run_id)?;
    Ok(check_max_turns(def.as_ref(), step, max_turns))
}

#[cfg(test)]
mod tests;
