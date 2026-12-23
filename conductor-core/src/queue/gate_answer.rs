//! Answering a gate (#3801, #3822, #3855), and what its run does next.
//!
//! The answer is the engine's: it goes to the gate's step, and the run's engine acts on it. A
//! run of the queue then needs a place in its pool again, because it gave the one it had back
//! while it waited. When the pool is full the run suspends, and the queue runner resumes it once
//! it has a place. A run started outside the queue goes straight on, unless it was assigned a pool
//! (#4086) and that is full.

use std::collections::HashSet;

use chrono::Utc;
use runkon_ops::PoolView;
use runkon_pool::{Holder, PoolKey};
use rusqlite::{named_params, Connection};

use super::runkon::item::{merge_pool, pool_of, RunKind};
use super::store::Stores;
use super::{QueueItem, QueueState};
use crate::db::{immediate, query_collect};
use crate::error::{ConductorError, Result};
use crate::waits::root_run_id;
use crate::workflow::gate_refusal::{answer_target, no_such_step, refused};
use crate::workflow::{get_run_place, get_workflow_run_status, GateRefusalReason};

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
    /// No place in its pool is free: it continues when one is.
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
                 when its turn in the queue order comes.",
            ),
            AfterAnswer::WaitsForMerge => Some(
                "The answer is recorded. Another PR is being merged; this merge continues after \
                 it, when its turn in the queue order comes.",
            ),
        }
    }
}

/// Answer the gate `step_id` of run `run_id` as `by`. The CLI, MCP, API and TUI all come here.
///
/// The answer has to name its gate, so it can't land on a later one (#3822). Without a
/// `step_id`, or when that step isn't a waiting gate of this run (any more), it is refused
/// with [`ConductorError::GateAnswerRefused`] and nothing changes. The check and the write are
/// in one immediate transaction, so of two answers the first is kept.
///
/// `after` says what the pools look like right after the answer. It is for the person only: the
/// engine asks for the place itself.
pub fn answer_gate(
    conn: &Connection,
    run_id: &str,
    step_id: Option<&str>,
    by: &str,
    answer: GateAnswer<'_>,
) -> Result<AnsweredGate> {
    let (step_id, step_name) = record(conn, run_id, step_id, by, answer)?;
    // The answer stands, whatever this lookup does.
    let after = after_answer(conn, run_id).unwrap_or_else(|e| {
        tracing::warn!(run_id, "what the answered run waits for: {e}");
        AfterAnswer::Continues
    });
    Ok(AnsweredGate {
        step_id,
        step_name,
        after,
    })
}

/// Write the answer. Returns the gate's step and its name.
fn record(
    conn: &Connection,
    run_id: &str,
    step_id: Option<&str>,
    by: &str,
    answer: GateAnswer<'_>,
) -> Result<(String, String)> {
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
    tx.commit()?;
    Ok((step_id.to_string(), target.step_name))
}

/// What the run `run_id`, whose gate was just answered, waits for.
fn after_answer(conn: &Connection, run_id: &str) -> Result<AfterAnswer> {
    let stores = Stores::on(conn)?;
    let tree = ancestors(conn, run_id)?;
    let in_tree = |run: &Option<String>| run.as_ref().is_some_and(|run| tree.contains(run));
    for row in stores.open_rows(conn)? {
        let (kind, waits) = match row.view.state {
            // A gate during prepare (#4217): its run needs an agent place, as a ticket run does.
            QueueState::Gated | QueueState::Preparing if in_tree(&row.view.prepare_run_id) => {
                (RunKind::Prepare, AfterAnswer::WaitsForSlot)
            }
            QueueState::Running | QueueState::Gated if in_tree(&row.view.workflow_run_id) => {
                (RunKind::Ticket, AfterAnswer::WaitsForSlot)
            }
            QueueState::Merging if in_tree(&row.view.merge_run_id) => {
                (RunKind::Merge, AfterAnswer::WaitsForMerge)
            }
            _ => continue,
        };
        let pool = item_pool(conn, kind, &row.view)?;
        let full = finds_no_place(&stores, &pool, Some(&row.view), &tree)?;
        return Ok(if full { waits } else { AfterAnswer::Continues });
    }
    let place = get_run_place(conn, &root_run_id(conn, run_id)?)?;
    if let Some(pool) = place.pool.as_ref().filter(|_| place.is_outside()) {
        if finds_no_place(&stores, pool, None, &tree)? {
            return Ok(AfterAnswer::WaitsForSlot);
        }
    }
    Ok(AfterAnswer::Continues)
}

/// The pool that `item`'s run of `kind` started with. One from before that was stored (#4086) has
/// the pool of its kind.
fn item_pool(conn: &Connection, kind: RunKind, item: &QueueItem) -> Result<PoolKey> {
    let run_id = match kind {
        RunKind::Merge => item.merge_run_id.as_deref(),
        RunKind::Prepare => item.prepare_run_id.as_deref(),
        _ => item.workflow_run_id.as_deref(),
    };
    let kept = match run_id {
        Some(run_id) => get_run_place(conn, run_id)?.pool,
        None => None,
    };
    Ok(kept.unwrap_or_else(|| match kind {
        RunKind::Merge => merge_pool(&item.repo_slug, &item.base_branch),
        _ => PoolKey::new(pool_of(kind).name),
    }))
}

/// [`is_full`] of the pool `key`. A pool that nobody has used or sized has room.
fn finds_no_place(
    stores: &Stores<'_>,
    key: &PoolKey,
    item: Option<&QueueItem>,
    tree: &HashSet<String>,
) -> Result<bool> {
    let pools = stores.pool_views(Utc::now())?;
    let pool = pools.iter().find(|view| view.key == *key);
    Ok(pool.is_some_and(|view| is_full(view, item, tree)))
}

/// Whether an answered run, `item`'s if it is one, whose ancestors are `tree`, finds no place in
/// the pool. A place it has, or kept while it waited, is its own.
fn is_full(pool: &PoolView, item: Option<&QueueItem>, tree: &HashSet<String>) -> bool {
    let own = |holder: &Holder| match holder {
        Holder::Run { run_id, .. } => tree.contains(run_id),
        Holder::QueueItem { item_id, .. } => item.is_some_and(|item| *item_id == item.id),
        Holder::Process { .. } => false,
    };
    if pool.holders.iter().any(|held| own(&held.holder)) {
        return false;
    }
    // An unlimited pool (no capacity) is never full.
    pool.capacity.is_some_and(|capacity| {
        pool.holders.len() >= usize::try_from(capacity).unwrap_or(usize::MAX)
    })
}

/// The run `run_id` and every run above it.
fn ancestors(conn: &Connection, run_id: &str) -> Result<HashSet<String>> {
    let ids: Vec<String> = query_collect(
        conn,
        "WITH RECURSIVE up(id) AS (
           SELECT :run
           UNION
           SELECT r.parent_workflow_run_id FROM workflow_runs r JOIN up ON r.id = up.id
           WHERE r.parent_workflow_run_id IS NOT NULL
         )
         SELECT id FROM up",
        named_params! { ":run": run_id },
        |r| r.get(0),
    )?;
    Ok(ids.into_iter().collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::queue::{
        add_items, fill_pool, get_item, set_merge_run, set_run, set_state, DEFAULT_WORKFLOW,
    };
    use crate::test_helpers::{
        create_test_conn, insert_test_approval_gate, insert_test_repo, insert_test_worktree,
        make_ticket, seed_workflow_run_on_worktree,
    };
    use crate::tickets::TicketSyncer;
    use crate::workflow::WorkflowRunStatus;

    /// Item 1, in `state`, whose run waits at a human gate, and the step of that gate.
    fn at_gate(conn: &Connection, state: QueueState) -> (String, String, String) {
        insert_test_repo(conn, "r1", "alpha", "/tmp/gate-answer-test");
        insert_test_worktree(conn, "w1", "r1", "feat-1", "/tmp/gate-answer-test/w1");
        let ticket = make_ticket("1", "One");
        let syncer = TicketSyncer::new(conn);
        syncer
            .upsert_tickets("r1", std::slice::from_ref(&ticket))
            .unwrap();
        let ticket = syncer.get_by_source_id("r1", "1").unwrap();
        let repo = crate::repo::RepoManager::new(conn, &crate::config::Config::default())
            .get_by_id("r1")
            .unwrap();
        let added = add_items(conn, &repo, &[ticket], "main", DEFAULT_WORKFLOW).unwrap();
        let item = added.added[0].id.clone();
        let run = seed_workflow_run_on_worktree(
            conn,
            "w1",
            DEFAULT_WORKFLOW,
            WorkflowRunStatus::Waiting,
            None,
            None,
        );
        let step = "gate-step".to_string();
        insert_test_approval_gate(
            conn,
            &step,
            &run,
            1,
            "2026-01-01T00:00:00Z",
            "waiting",
            None,
            None,
            None,
        );
        if state == QueueState::Merging {
            set_merge_run(conn, &item, Some(&run)).unwrap();
        } else {
            set_run(conn, &item, &run).unwrap();
        }
        set_state(conn, &item, state, None).unwrap();
        (item, run, step)
    }

    fn approve(conn: &Connection, run: &str, step: &str) -> AfterAnswer {
        let answer = GateAnswer::Approve {
            feedback: None,
            selections: None,
        };
        answer_gate(conn, run, Some(step), "cli", answer)
            .unwrap()
            .after
    }

    #[test]
    fn an_answered_ticket_run_waits_for_a_slot_only_when_the_pool_is_full() {
        for full in [false, true] {
            let conn = create_test_conn();
            let (item, run, step) = at_gate(&conn, QueueState::Gated);
            if full {
                fill_pool(
                    &conn,
                    &PoolKey::new(pool_of(RunKind::Ticket).name),
                    &Holder::run("another-run", "implement"),
                );
            }
            let want = if full {
                AfterAnswer::WaitsForSlot
            } else {
                AfterAnswer::Continues
            };
            assert_eq!(approve(&conn, &run, &step), want);
            assert_eq!(get_item(&conn, &item).unwrap().state, QueueState::Gated);
        }
    }

    #[test]
    fn an_answered_merge_waits_for_the_merge_of_its_own_base_only() {
        for (base, want) in [
            ("main", AfterAnswer::WaitsForMerge),
            ("other", AfterAnswer::Continues),
        ] {
            let conn = create_test_conn();
            let (_, run, step) = at_gate(&conn, QueueState::Merging);
            fill_pool(
                &conn,
                &merge_pool("alpha", base),
                &Holder::run("another-run", "start"),
            );
            assert_eq!(approve(&conn, &run, &step), want, "{base}");
        }
    }

    #[test]
    fn a_merge_that_kept_its_place_continues() {
        let conn = create_test_conn();
        let (_, run, step) = at_gate(&conn, QueueState::Merging);
        fill_pool(
            &conn,
            &merge_pool("alpha", "main"),
            &Holder::run(run.as_str(), "start"),
        );
        assert_eq!(approve(&conn, &run, &step), AfterAnswer::Continues);
    }
}
