//! Who may use a `[queue] max_concurrent` slot (#3801).
//!
//! An item takes a slot by becoming `running`. A start or resume takes one through
//! [`claim_slot`], and a run whose gate a person answered takes one through [`answer_gate`] or,
//! when none was free then, through the runner's [`grant_slots`]. Each does its check and its
//! write in one immediate transaction, so they can't both take the last slot.
//!
//! An answered run that has no slot yet is *held*. Nothing stores that: the item is still
//! `gated`, and a run in its tree is still `waiting` although a person decided its newest gate
//! ([`held_answer`]). The engine moves a run out of `waiting` only when it acts on the answer,
//! and it waits to do so while [`gate_hold`] says so (`workflow::slot_hold`).
//!
//! A merge run takes no slot. Its answered gate is held by the merge lane instead
//! ([`super::lane`], #3855), through the same [`gate_hold`].

use chrono::{DateTime, Utc};
use runkon_flow::executors::gate::GATE_RESOLVER_ACTOR_PREFIX;
use rusqlite::{named_params, Connection, OptionalExtension};

use super::lane::Lanes;
use super::runner::{read_row, stale_after_secs};
use super::{list_items, set_state, QueueItem, QueueState};
use crate::config::Config;
use crate::db::immediate;
use crate::db::query_collect;
use crate::error::{ConductorError, Result};
use crate::usage::parse_time;
use crate::workflow::gate_refusal::{answer_target, no_such_step, refused};
use crate::workflow::helpers::gate_step_sql;
use crate::workflow::manager::takeover::DEAD_PARENT_MSG;
use crate::workflow::{
    get_workflow_run_status, waiting_gates_in_tree, GateRefusalReason, RUN_TREE_CTE,
};

/// An answered gate whose run waits for a free slot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WaitingForSlot {
    /// The run that owns the gate (a child's, maybe).
    pub run_id: String,
    pub step_name: String,
    pub answered_at: String,
}

/// A person's answer to a gate.
#[derive(Debug, Clone)]
pub enum GateAnswer<'a> {
    Approve {
        feedback: Option<&'a str>,
        selections: Option<&'a [String]>,
    },
    Reject {
        feedback: Option<&'a str>,
    },
}

/// A recorded answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnsweredGate {
    pub step_id: String,
    pub step_name: String,
    pub after: AfterAnswer,
}

/// What the run does once its gate is answered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AfterAnswer {
    /// It continues straight away.
    Continues,
    /// No queue slot is free: it continues when one is, before any other ready item starts.
    WaitsForSlot,
    /// Another merge is running: this one continues after it.
    WaitsForMerge,
}

impl AfterAnswer {
    /// What to tell the person who answered, when the run doesn't continue straight away. The
    /// CLI, MCP, API and TUI all say this.
    pub fn message(self) -> Option<&'static str> {
        match self {
            AfterAnswer::Continues => None,
            AfterAnswer::WaitsForSlot => Some(
                "The answer is recorded. The run is waiting for a free queue slot and continues \
                 before any other ready item starts.",
            ),
            AfterAnswer::WaitsForMerge => Some(
                "The answer is recorded. Another PR is being merged; this merge continues after \
                 it, before any other approved item starts.",
            ),
        }
    }
}

/// Is there a runner to grant a slot?
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RunnerPresence {
    Live,
    /// Its process is alive but its heartbeat is old. That is also how a live runner looks
    /// right after the machine wakes from sleep, or during a long worktree setup.
    Silent,
    /// No process, or one that was asked to stop: it grants nothing more.
    Gone,
}

fn runner_presence(
    conn: &Connection,
    config: &Config,
    now: DateTime<Utc>,
    alive: &dyn Fn(u32) -> bool,
) -> Result<RunnerPresence> {
    let row = read_row(conn)?;
    if row.stop_requested_at.is_some() || !row.pid.is_some_and(alive) {
        return Ok(RunnerPresence::Gone);
    }
    let fresh = row
        .heartbeat_at
        .as_deref()
        .and_then(parse_time)
        .is_some_and(|t| (now - t).num_seconds() <= stale_after_secs(config) as i64);
    Ok(if fresh {
        RunnerPresence::Live
    } else {
        RunnerPresence::Silent
    })
}

fn answered_by_person(answered_by: Option<&str>) -> bool {
    answered_by.is_some_and(|by| !by.starts_with(GATE_RESOLVER_ACTOR_PREFIX))
}

/// The answered gate in `root_run_id`'s tree that its run hasn't acted on yet, the first
/// answered one if there are several. For a `gated` item it means the run waits for a slot;
/// for a `running` one, that the engine is about to continue; for a `merging` one, that the
/// run waits for the lane or is about to continue.
///
/// A run whose engine died counts too when the dead-parent reaper changed its status: nothing
/// may have started after the gate then.
pub(crate) fn held_answer(conn: &Connection, root_run_id: &str) -> Result<Option<WaitingForSlot>> {
    let sql = format!(
        "{RUN_TREE_CTE}
         SELECT r.id, s.step_name, s.ended_at, s.gate_approved_by
         FROM workflow_runs r
         JOIN workflow_run_steps s ON s.id = (
           SELECT g.id FROM workflow_run_steps g
           WHERE g.workflow_run_id = r.id AND {newest}
           ORDER BY datetime(g.started_at) DESC, g.position DESC, g.id DESC LIMIT 1)
         WHERE r.id IN (SELECT id FROM tree)
           AND (r.status = 'waiting'
             OR ((r.status = 'needs_resume' OR (r.status = 'failed' AND r.error = :dead_parent))
               AND NOT EXISTS (
                 SELECT 1 FROM workflow_run_steps n
                 WHERE n.workflow_run_id = r.id AND n.id != s.id
                   AND (datetime(n.started_at) > datetime(s.ended_at)
                     OR n.position > s.position))))
           AND s.ended_at IS NOT NULL
           AND NOT EXISTS (
             SELECT 1 FROM workflow_run_steps w
             WHERE w.workflow_run_id = r.id AND {open} AND w.status = 'waiting')",
        newest = gate_step_sql("g"),
        open = gate_step_sql("w"),
    );
    let answered = query_collect(
        conn,
        &sql,
        named_params! { ":root": root_run_id, ":dead_parent": DEAD_PARENT_MSG },
        |r| {
            Ok((
                WaitingForSlot {
                    run_id: r.get(0)?,
                    step_name: r.get(1)?,
                    answered_at: r.get(2)?,
                },
                r.get::<_, Option<String>>(3)?,
            ))
        },
    )?;
    Ok(answered
        .into_iter()
        .filter(|(_, by)| answered_by_person(by.as_deref()))
        .map(|(held, _)| held)
        .min_by_key(|held| parse_time(&held.answered_at)))
}

/// The `gated` items whose answered run waits for a slot, in the order they were answered
/// (then queue order).
fn held_items(conn: &Connection) -> Result<Vec<QueueItem>> {
    let mut held = Vec::new();
    for item in list_items(conn)? {
        if item.state != QueueState::Gated {
            continue;
        }
        let Some(run_id) = item.workflow_run_id.as_deref() else {
            continue;
        };
        if let Some(answer) = held_answer(conn, run_id)? {
            held.push((parse_time(&answer.answered_at), item));
        }
    }
    // Stable, so equal times keep the queue order.
    held.sort_by_key(|(answered_at, _)| *answered_at);
    Ok(held.into_iter().map(|(_, item)| item).collect())
}

fn free_slots(conn: &Connection, config: &Config) -> Result<usize> {
    let running: i64 = conn.query_row(
        "SELECT COUNT(*) FROM queue_items WHERE state = 'running'",
        [],
        |r| r.get(0),
    )?;
    let max = i64::from(config.queue.max_concurrent.max(1));
    Ok((max - running).max(0) as usize)
}

/// Mark a `ready` item `running` if a slot is free and no answered run waits for one. False
/// when it got none: an answer can take the slot while the item's worktree is being set up.
pub(super) fn claim_slot(conn: &Connection, config: &Config, item_id: &str) -> Result<bool> {
    let tx = immediate(conn)?;
    if free_slots(&tx, config)? == 0 || !held_items(&tx)?.is_empty() {
        return Ok(false);
    }
    set_state(&tx, item_id, QueueState::Running, None)?;
    tx.commit()?;
    Ok(true)
}

/// Give the free slots to the answered runs that wait for one, first answered first. Returns
/// the ids of the items now `running`.
pub(super) fn grant_slots(conn: &Connection, config: &Config) -> Result<Vec<String>> {
    let tx = immediate(conn)?;
    let free = free_slots(&tx, config)?;
    if free == 0 {
        return Ok(Vec::new());
    }
    let mut granted = Vec::new();
    for item in held_items(&tx)?.into_iter().take(free) {
        set_state(&tx, &item.id, QueueState::Running, None)?;
        granted.push(item.id);
    }
    tx.commit()?;
    Ok(granted)
}

/// Mark an item `gated` if its run still waits at a gate. An answer that landed since the
/// caller looked kept the item's slot, so the item must stay `running`. True when it changed.
pub(super) fn mark_gated(conn: &Connection, item_id: &str, run_id: &str) -> Result<bool> {
    let tx = immediate(conn)?;
    if held_answer(&tx, run_id)?.is_some() || waiting_gates_in_tree(&tx, run_id)?.is_empty() {
        return Ok(false);
    }
    set_state(&tx, item_id, QueueState::Gated, None)?;
    tx.commit()?;
    Ok(true)
}

/// What an answered gate's run needs from the queue before it continues.
enum Needs {
    /// A `max_concurrent` slot, for this `gated` item.
    Slot(String),
    /// The merge lane, for this `merging` item.
    Lane(String),
}

/// The `gated` item whose own run, or the `merging` item whose merge run, is `run_id` or an
/// ancestor of it.
fn needs_of_run(conn: &Connection, run_id: &str) -> Result<Option<Needs>> {
    Ok(conn
        .query_row(
            "WITH RECURSIVE up(id) AS (
               SELECT :run
               UNION
               SELECT r.parent_workflow_run_id FROM workflow_runs r JOIN up ON r.id = up.id
               WHERE r.parent_workflow_run_id IS NOT NULL
             )
             SELECT id, state FROM queue_items
             WHERE (state = 'gated' AND workflow_run_id IN (SELECT id FROM up))
                OR (state = 'merging' AND merge_run_id IN (SELECT id FROM up)) LIMIT 1",
            named_params! { ":run": run_id },
            |r| {
                let id = r.get(0)?;
                Ok(match r.get::<_, QueueState>(1)? {
                    QueueState::Merging => Needs::Lane(id),
                    _ => Needs::Slot(id),
                })
            },
        )
        .optional()?)
}

/// Does the answered merge `item_id` have to let another one go first?
fn merge_is_blocked(conn: &Connection, item_id: &str, no_runner: bool) -> Result<bool> {
    let lanes = Lanes::read(conn, &list_items(conn)?, no_runner)?;
    Ok(lanes.is_held(item_id) && lanes.blocker(item_id).is_some())
}

/// The gate step's run and who answered it.
fn gate_row(conn: &Connection, step_id: &str) -> Result<Option<(String, Option<String>)>> {
    Ok(conn
        .query_row(
            "SELECT workflow_run_id, gate_approved_by FROM workflow_run_steps WHERE id = :id",
            named_params! { ":id": step_id },
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?)
}

/// Whether the engine may act on an answered gate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum GateHold {
    Free,
    /// The run has no slot yet, or another merge runs. `runner_silent`: the runner that would
    /// grant the slot is alive but hasn't heartbeated for a while. Never set for a merge: it
    /// waits for the other merge, not for the runner.
    Held {
        run_id: String,
        runner_silent: bool,
    },
}

/// Does the run at the answered gate `step_id` have to wait? Only when a person answered it and
/// its run belongs to a `gated` item, with a runner there to grant a slot, or to a `merging`
/// item whose turn it isn't.
pub(crate) fn gate_hold(conn: &Connection, config: &Config, step_id: &str) -> Result<GateHold> {
    let Some((run_id, answered_by)) = gate_row(conn, step_id)? else {
        return Ok(GateHold::Free);
    };
    if !answered_by_person(answered_by.as_deref()) {
        return Ok(GateHold::Free);
    }
    let Some(needs) = needs_of_run(conn, &run_id)? else {
        return Ok(GateHold::Free);
    };
    let presence = runner_presence(
        conn,
        config,
        Utc::now(),
        &crate::process_utils::pid_is_alive,
    )?;
    if let Needs::Lane(item_id) = needs {
        return Ok(
            if merge_is_blocked(conn, &item_id, presence == RunnerPresence::Gone)? {
                GateHold::Held {
                    run_id,
                    runner_silent: false,
                }
            } else {
                GateHold::Free
            },
        );
    }
    Ok(match presence {
        RunnerPresence::Gone => GateHold::Free,
        RunnerPresence::Live | RunnerPresence::Silent => GateHold::Held {
            run_id,
            runner_silent: presence == RunnerPresence::Silent,
        },
    })
}

/// Record `by`'s answer to the waiting gate `step_id` of run `run_id`, and say whether the run
/// continues now. The one path every surface answers a gate through.
///
/// The answer has to name its gate, so it can't land on a later one (#3822). Without a
/// `step_id`, or when that step isn't a waiting gate of this run (any more), it is refused
/// with [`ConductorError::GateAnswerRefused`] and nothing changes. The check and the write are
/// in one immediate transaction, so of two answers the first is kept.
///
/// The run of a `gated` queue item continues when a slot is free and no run answered earlier
/// waits for it, or when no runner is there to grant one later. The item then takes the slot in
/// the same transaction as the answer. An item that is still `running` (the runner hasn't seen
/// the gate yet) kept its slot. The merge run of a `merging` item continues when no other merge
/// runs and none was answered earlier. Any other run isn't the queue's to hold.
pub fn answer_gate(
    conn: &Connection,
    config: &Config,
    run_id: &str,
    step_id: Option<&str>,
    by: &str,
    answer: GateAnswer<'_>,
) -> Result<AnsweredGate> {
    answer_gate_with(
        conn,
        config,
        run_id,
        step_id,
        by,
        answer,
        Utc::now(),
        &crate::process_utils::pid_is_alive,
    )
}

/// [`answer_gate`] at `now`, with `alive` deciding whether the runner's PID is a live process.
#[allow(clippy::too_many_arguments)]
pub(super) fn answer_gate_with(
    conn: &Connection,
    config: &Config,
    run_id: &str,
    step_id: Option<&str>,
    by: &str,
    answer: GateAnswer<'_>,
    now: DateTime<Utc>,
    alive: &dyn Fn(u32) -> bool,
) -> Result<AnsweredGate> {
    let tx = immediate(conn)?;
    if get_workflow_run_status(&tx, run_id)?.is_none() {
        return Err(ConductorError::WorkflowRunNotFound { id: run_id.into() });
    }
    let refuse = |reason| Err(refused(&tx, Some(run_id), reason));
    let Some(step_id) = step_id.map(str::trim).filter(|id| !id.is_empty()) else {
        return refuse(GateRefusalReason::StepIdMissing);
    };
    let Some(target) = answer_target(&tx, step_id)? else {
        return refuse(no_such_step(step_id));
    };
    if target.run_id != run_id {
        return refuse(GateRefusalReason::NotWaiting {
            step_id: step_id.to_string(),
            detail: format!("it belongs to run {}", target.run_id),
        });
    }
    match answer {
        GateAnswer::Approve {
            feedback,
            selections,
        } => {
            crate::workflow::approve_gate(&tx, step_id, by, feedback, selections)?;
        }
        GateAnswer::Reject { feedback } => {
            crate::workflow::reject_gate(&tx, step_id, by, feedback)?;
        }
    }
    let after = match needs_of_run(&tx, run_id)? {
        None => AfterAnswer::Continues,
        Some(Needs::Lane(item_id)) => {
            let no_runner = runner_presence(&tx, config, now, alive)? == RunnerPresence::Gone;
            if merge_is_blocked(&tx, &item_id, no_runner)? {
                AfterAnswer::WaitsForMerge
            } else {
                AfterAnswer::Continues
            }
        }
        Some(Needs::Slot(item_id)) => {
            let continues = runner_presence(&tx, config, now, alive)? == RunnerPresence::Gone
                || (free_slots(&tx, config)? > 0
                    && held_items(&tx)?.iter().all(|held| held.id == item_id));
            if continues {
                set_state(&tx, &item_id, QueueState::Running, None)?;
                AfterAnswer::Continues
            } else {
                AfterAnswer::WaitsForSlot
            }
        }
    };
    tx.commit()?;
    Ok(AnsweredGate {
        step_id: step_id.to_string(),
        step_name: target.step_name,
        after,
    })
}
