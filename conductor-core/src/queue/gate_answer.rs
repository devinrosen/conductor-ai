//! Answering a gate (#3801, #3822, #3855), and what its run does next.
//!
//! The answer is the engine's: it goes to the gate's step, and the run's engine acts on it. A
//! run of the queue then needs a place in its pool again, because it gave the one it had back
//! while it waited. When the pool is full the run suspends, and the queue runner resumes it once
//! it has a place. A run started outside the queue goes straight on, unless it was assigned a pool
//! (#4086) and that is full.
//!
//! runkon-ops records the answer (#4149), a person's answer to a `pr_checks` or `pr_approval` gate
//! included, which conductor allows ([`super::run_ops`]). The one answer conductor writes itself
//! is to a gate row stored before gates had a type, which runkon doesn't take for a gate.

use std::collections::HashSet;

use chrono::Utc;
use runkon_ops::{AnswerGate, OpError, PoolView, RefusalCode};
use runkon_pool::{Holder, PoolCapacity, PoolKey};
use rusqlite::{named_params, Connection};

use super::actor::{record_action, ActionRecord, Caller, QueueActionKind};
use super::pool_wait::item_slot_wait;
use super::readiness::shown_state;
use super::run_ops::answer_run_gate;
use super::runkon::item::{merge_pool, pool_of, RunKind};
use super::store::Stores;
use super::watch::{authorize, AgentAction};
use super::{list_live_items, resolve_item, QueueItem, QueueState};
use crate::db::query_collect;
use crate::error::{ConductorError, Result};
use crate::waits::gate_kind::gate_ask;
use crate::waits::{parse_since, root_run_id};
use crate::workflow::gate_refusal::{answer_target, no_such_step, refused};
use crate::workflow::manager::steps::validate_gate_selections;
use crate::workflow::{
    get_run_place, get_step_by_id, get_workflow_run, get_workflow_run_status,
    waiting_gates_in_tree, GateRefusal, GateRefusalReason, OpenGate, WaitGateSummary,
    WorkflowRunStatus,
};

/// A person's answer to a gate.
#[derive(Debug, Clone, Copy)]
pub enum GateAnswer<'a> {
    Approve {
        feedback: Option<&'a str>,
        selections: Option<&'a [String]>,
    },
    Reject {
        feedback: Option<&'a str>,
    },
}

impl GateAnswer<'_> {
    /// The answer's kind of action, and its note.
    fn action(&self) -> (QueueActionKind, Option<&str>) {
        match *self {
            GateAnswer::Approve { feedback, .. } => (QueueActionKind::GateApprove, feedback),
            GateAnswer::Reject { feedback } => (QueueActionKind::GateReject, feedback),
        }
    }

    fn request(&self) -> AnswerGate {
        let (answer, feedback) = match *self {
            GateAnswer::Approve {
                feedback,
                selections,
            } => {
                let selections = selections.unwrap_or_default().iter().cloned();
                (AnswerGate::approve().with_selections(selections), feedback)
            }
            GateAnswer::Reject { feedback } => (AnswerGate::reject(), feedback),
        };
        match feedback {
            Some(feedback) => answer.with_feedback(feedback),
            None => answer,
        }
    }
}

/// A recorded answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnsweredGate {
    /// The run that holds the gate.
    pub run_id: String,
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

/// Answer the gate `step_id` of run `run_id` as `by`, for `actor`. The CLI, MCP, API and TUI all
/// come here. A recorded answer is also recorded as `actor`'s action (#4004).
///
/// The answer has to name its gate, so it can't land on a later one (#3822). Without a
/// `step_id`, or when that step isn't a waiting gate of this run (any more), it is refused
/// with [`ConductorError::GateAnswerRefused`] and nothing changes. The write only takes a gate
/// that still waits, so of two answers the first is kept. `conn` must not be in a transaction.
///
/// `after` says what the pools look like right after the answer. It is for the person only: the
/// engine asks for the place itself.
pub fn answer_gate(
    conn: &Connection,
    run_id: &str,
    step_id: Option<&str>,
    by: &str,
    answer: GateAnswer<'_>,
    caller: impl Into<Caller>,
) -> Result<AnsweredGate> {
    let caller = caller.into();
    if caller.is_limited() {
        authorize_gate(conn, &caller, run_id, step_id)?;
    }
    let (step_id, step_name) = record(conn, run_id, step_id, by, answer)?;
    record_gate_action(conn, run_id, &step_id, &step_name, answer, &caller);
    // The answer stands, whatever this lookup does.
    let after = after_answer(conn, run_id).unwrap_or_else(|e| {
        tracing::warn!(run_id, "what the answered run waits for: {e}");
        AfterAnswer::Continues
    });
    Ok(AnsweredGate {
        run_id: run_id.to_string(),
        step_id,
        step_name,
        after,
    })
}

/// Check a limited caller's answer to the gate `step_id` of run `run_id` (#3999): every reason
/// the gate asks for must be in `answer_gates` of the watch mode and of the policy of the run's
/// repo, and a gate without one is a person's. Every gate is checked, in the queue or not. A step
/// that isn't a gate of this run is left to the answer's own refusal, which writes nothing.
fn authorize_gate(
    conn: &Connection,
    caller: &Caller,
    run_id: &str,
    step_id: Option<&str>,
) -> Result<()> {
    let step = match step_id.map(str::trim).filter(|id| !id.is_empty()) {
        Some(step_id) => get_step_by_id(conn, step_id)?,
        None => None,
    };
    let Some(step) = step.filter(|step| step.workflow_run_id == run_id) else {
        return Ok(());
    };
    let Some(run) = get_workflow_run(conn, run_id)? else {
        return Ok(());
    };
    let (workflow_name, repo_id) = (run.run.workflow_name, run.repo_id);
    let repo_id = match repo_id {
        Some(repo_id) => Some(repo_id),
        None => gate_item(conn, run_id)?.map(|item| item.repo_id),
    };
    let action = AgentAction::Gate(gate_ask(conn, &step, &workflow_name)?);
    authorize(conn, caller, repo_id.as_deref(), &action, Utc::now())?;
    Ok(())
}

/// Where the gate to answer is (#4002): the run that owns it, or a queued ticket whose runs
/// hold it. The CLI and MCP both build one from their arguments and call [`answer_held_gate`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GateHolder<'a> {
    /// In this run.
    Run(&'a str),
    /// In one of the runs of this queued ticket, or a child of one.
    Ticket(&'a str),
}

impl<'a> GateHolder<'a> {
    /// The refusal for giving both a run ID and a ticket, or neither.
    pub const EXACTLY_ONE: &'static str = "give exactly one of run_id and ticket";

    /// From a run ID and a ticket, of which exactly one must be given. A blank value counts as
    /// not given.
    pub fn new(run_id: Option<&'a str>, ticket: Option<&'a str>) -> Result<Self> {
        let given = |value: Option<&'a str>| value.map(str::trim).filter(|v| !v.is_empty());
        match (given(run_id), given(ticket)) {
            (Some(run_id), None) => Ok(Self::Run(run_id)),
            (None, Some(ticket)) => Ok(Self::Ticket(ticket)),
            _ => Err(ConductorError::InvalidInput(Self::EXACTLY_ONE.into())),
        }
    }
}

/// Answer the gate `step_id` where `holder` says it is: [`answer_gate`] for a run,
/// [`answer_item_gate`] for a queued ticket.
pub fn answer_held_gate(
    conn: &Connection,
    holder: GateHolder<'_>,
    step_id: Option<&str>,
    by: &str,
    answer: GateAnswer<'_>,
    caller: impl Into<Caller>,
) -> Result<AnsweredGate> {
    match holder {
        GateHolder::Run(run_id) => answer_gate(conn, run_id, step_id, by, answer, caller),
        GateHolder::Ticket(ticket) => answer_item_gate(conn, ticket, step_id, by, answer, caller),
    }
}

/// Answer the gate `step_id` of the queue item `ticket` names (the forms `queue retry` takes) as
/// `by` (#4002): find which of the item's runs, or of their child runs, holds the gate, and give
/// it to [`answer_gate`].
///
/// A refusal changes nothing. It lists every gate that waits in the item's runs, and when none
/// does it is a [`ConductorError::InvalidInput`] with the item's state, whatever the answer named.
pub fn answer_item_gate(
    conn: &Connection,
    ticket: &str,
    step_id: Option<&str>,
    by: &str,
    answer: GateAnswer<'_>,
    caller: impl Into<Caller>,
) -> Result<AnsweredGate> {
    let caller = caller.into();
    let item = resolve_item(conn, ticket)?;
    let step_id = step_id.map(str::trim).filter(|id| !id.is_empty());
    // `answer_gate` checks the step again when it writes, so an answer that comes after another
    // one, which landed since this lookup, is still refused.
    let reason = match step_id {
        None => GateRefusalReason::StepIdMissing,
        Some(step_id) => match gate_run(conn, &item, step_id)? {
            Err(reason) => reason,
            Ok(run_id) => match answer_gate(conn, &run_id, Some(step_id), by, answer, caller) {
                Err(ConductorError::GateAnswerRefused(refusal)) => refusal.reason,
                other => return other,
            },
        },
    };
    let waiting_gates = item_gates(conn, &item)?;
    if waiting_gates.is_empty() {
        let for_slot = item_slot_wait(conn, &item)?.is_some();
        return Err(ConductorError::InvalidInput(format!(
            "{} has no gate waiting: it is {}",
            item.label(),
            shown_state(&item, false, for_slot)
        )));
    }
    Err(ConductorError::GateAnswerRefused(Box::new(GateRefusal {
        reason,
        waiting_gates,
    })))
}

/// The run of `item`, or a child of one, that holds the step `step_id`; else why an answer to
/// that step is refused.
fn gate_run(
    conn: &Connection,
    item: &QueueItem,
    step_id: &str,
) -> Result<std::result::Result<String, GateRefusalReason>> {
    let Some(target) = answer_target(conn, step_id)? else {
        return Ok(Err(no_such_step(step_id)));
    };
    let not_waiting = |detail: String| {
        Ok(Err(GateRefusalReason::NotWaiting {
            step_id: step_id.to_string(),
            detail,
        }))
    };
    let tree = ancestors(conn, &target.run_id)?;
    if !item.run_ids().iter().any(|run| tree.contains(run)) {
        return not_waiting(format!("it belongs to run {}", target.run_id));
    }
    // An ended run waits for nobody, although its last gate can still take an answer by run ID.
    let ended = get_workflow_run_status(conn, &target.run_id)?
        .and_then(|status| status.parse::<WorkflowRunStatus>().ok())
        .is_some_and(|status| status.is_terminal());
    if target.is_open && ended {
        return not_waiting("its run has ended".to_string());
    }
    Ok(Ok(target.run_id))
}

/// The gates that wait for a person in `item`'s runs and their child runs, oldest first.
fn item_gates(conn: &Connection, item: &QueueItem) -> Result<Vec<OpenGate>> {
    let mut gates: Vec<WaitGateSummary> = Vec::new();
    for run_id in item.run_ids() {
        for gate in waiting_gates_in_tree(conn, &run_id)? {
            if !gates.iter().any(|g| g.step_id == gate.step_id) {
                gates.push(gate);
            }
        }
    }
    gates.sort_by_key(|g| g.waiting_since.as_deref().and_then(parse_since));
    Ok(gates.into_iter().map(OpenGate::from).collect())
}

/// Record `actor`'s answer to the gate `step_id` (`step_name`) of run `run_id`, with the repo of
/// the run and the queue item whose runs hold it, if one does. A failure is logged.
fn record_gate_action(
    conn: &Connection,
    run_id: &str,
    step_id: &str,
    step_name: &str,
    answer: GateAnswer<'_>,
    by: &Caller,
) {
    let (kind, note) = answer.action();
    let mut record = match gate_item(conn, run_id) {
        Ok(Some(item)) => ActionRecord::on_item(&item),
        Ok(None) => ActionRecord::default(),
        Err(e) => {
            tracing::warn!(run_id, "the queue item of an answered gate: {e}");
            ActionRecord::default()
        }
    };
    if record.repo_id.is_none() {
        record.repo_id = run_repo(conn, run_id).unwrap_or_else(|e| {
            tracing::warn!(run_id, "the repo of an answered gate's run: {e}");
            None
        });
    }
    record.run_id = Some(run_id.to_string());
    record.step_id = Some(step_id.to_string());
    record.step_name = Some(step_name.to_string());
    record_action(conn, by, kind, record.with_note(note), Utc::now());
}

/// The live queue item whose runs, or their child runs, include `run_id`.
fn gate_item(conn: &Connection, run_id: &str) -> Result<Option<QueueItem>> {
    let tree = ancestors(conn, run_id)?;
    Ok(list_live_items(conn)?
        .into_iter()
        .find(|item| item.run_ids().iter().any(|run| tree.contains(run))))
}

/// The repo of the run `run_id`.
fn run_repo(conn: &Connection, run_id: &str) -> Result<Option<String>> {
    let repos: Vec<Option<String>> = query_collect(
        conn,
        "SELECT repo_id FROM workflow_runs WHERE id = :run",
        named_params! { ":run": run_id },
        |r| r.get(0),
    )?;
    Ok(repos.into_iter().next().flatten())
}

/// Write the answer. Returns the gate's step and its name.
fn record(
    conn: &Connection,
    run_id: &str,
    step_id: Option<&str>,
    by: &str,
    answer: GateAnswer<'_>,
) -> Result<(String, String)> {
    // runkon refuses an empty ID.
    let step_id = step_id.map(str::trim).unwrap_or_default();
    let was_open = answer_target(conn, step_id)?.is_some_and(|target| target.is_open);
    let recorded = answer_run_gate(conn, run_id, step_id, &answer.request(), by)?;

    // What the step is now, for its name and for the words of a refusal.
    if get_workflow_run_status(conn, run_id)?.is_none() {
        return Err(ConductorError::WorkflowRunNotFound { id: run_id.into() });
    }
    let refuse = |reason| Err(refused(conn, Some(run_id), reason));
    if step_id.is_empty() {
        return refuse(GateRefusalReason::StepIdMissing);
    }
    let Some(target) = answer_target(conn, step_id)? else {
        return refuse(no_such_step(step_id));
    };
    if target.run_id != run_id {
        return refuse(GateRefusalReason::NotWaiting {
            step_id: step_id.to_string(),
            detail: format!("it belongs to run {}", target.run_id),
        });
    }
    let is_ours = was_open && !target.is_open && target.answered_by.as_deref() == Some(by);
    match recorded {
        Ok(()) => {}
        // The answer is written before runkon reads what came of it, and only that read failed.
        Err(OpError::Failed(e)) if is_ours => {
            tracing::warn!(run_id, step_id, "the gate's answer is recorded, but: {e}");
        }
        Err(OpError::Refused(_)) if !target.is_open => {
            return refuse(target.closed_reason(step_id));
        }
        // A row from before gates had a type still waits, and runkon doesn't find it.
        Err(OpError::Refused(refusal)) if refusal.code == RefusalCode::GateNotFound => {
            answer_untyped(conn, step_id, by, answer)?;
        }
        Err(error) => {
            if let GateAnswer::Approve {
                selections: Some(selections),
                ..
            } = answer
            {
                // A wrong selection, in conductor's words.
                validate_gate_selections(conn, step_id, selections)?;
            }
            return Err(error.into());
        }
    }
    Ok((step_id.to_string(), target.step_name))
}

/// Write the answer to a gate row with no type, which runkon-ops doesn't take. It is refused when
/// the gate doesn't wait any more.
fn answer_untyped(
    conn: &Connection,
    step_id: &str,
    by: &str,
    answer: GateAnswer<'_>,
) -> Result<()> {
    match answer {
        GateAnswer::Approve {
            feedback,
            selections,
        } => crate::workflow::approve_gate(conn, step_id, by, feedback, selections),
        GateAnswer::Reject { feedback } => {
            crate::workflow::reject_gate(conn, step_id, by, feedback)
        }
    }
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
    let held = u32::try_from(pool.holders.len()).unwrap_or(u32::MAX);
    match &pool.size {
        PoolCapacity::Limited { places, .. } => held >= *places,
        // Nothing sizes it any more, so it has no places.
        PoolCapacity::NotConfigured => true,
        // A pool with no limit is never full.
        PoolCapacity::Unlimited | PoolCapacity::External => false,
        // A kind this conductor doesn't know: runkon's own answer for it.
        size => size.is_full(held),
    }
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
    use crate::queue::actor::Actor;
    use crate::queue::{
        add_items, fill_pool, get_item, set_merge_run, set_run, set_state, DEFAULT_WORKFLOW,
    };
    use crate::test_helpers::{
        create_test_conn, insert_test_approval_gate, insert_test_repo, insert_test_worktree,
        make_ticket, seed_workflow_run_on_worktree,
    };
    use crate::tickets::TicketSyncer;
    use crate::waits::test_support::{gate, queue_item, run};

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
        answer_gate(conn, run, Some(step), "cli", answer, Actor::Person)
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

    /// A pool of `size` whose places `holders` other runs have.
    fn pool_view(size: serde_json::Value, holders: usize) -> PoolView {
        let holders: Vec<_> = (0..holders)
            .map(|n| {
                serde_json::json!({
                    "holder": { "kind": "run", "run_id": format!("other-{n}"), "step": "implement" },
                    "label": format!("other-{n}"),
                    "since": "2026-01-01T00:00:00Z",
                })
            })
            .collect();
        serde_json::from_value(serde_json::json!({
            "id": "agent",
            "key": "agent",
            "is_pattern": false,
            "size": size,
            "sized_by": { "id": "agent", "key": "agent" },
            "holders": holders,
            "waiters": [],
        }))
        .unwrap()
    }

    /// A pool with 0 places is full; an unlimited and an external one never are, however many
    /// hold a place (#4636).
    #[test]
    fn an_answered_gate_finds_a_pool_full_by_the_kind_of_its_size() {
        let limited = |places: u32| serde_json::json!({ "kind": "limited", "places": places, "default": places, "live": null });
        let live_zero = serde_json::json!({
            "kind": "limited", "places": 0, "default": 2, "live": { "places": 0, "until": null }
        });
        let cases = [
            ("0 places", limited(0), 0, true),
            ("0 places set live", live_zero, 0, true),
            ("1 place, taken", limited(1), 1, true),
            ("2 places, 1 taken", limited(2), 1, false),
            (
                "not configured",
                serde_json::json!({ "kind": "not_configured" }),
                0,
                true,
            ),
            (
                "unlimited",
                serde_json::json!({ "kind": "unlimited" }),
                0,
                false,
            ),
            (
                "unlimited, held",
                serde_json::json!({ "kind": "unlimited" }),
                5,
                false,
            ),
            (
                "external",
                serde_json::json!({ "kind": "external" }),
                0,
                false,
            ),
            (
                "external, held",
                serde_json::json!({ "kind": "external" }),
                5,
                false,
            ),
        ];
        let tree = HashSet::from(["answered-run".to_string()]);
        for (case, size, holders, full) in cases {
            assert_eq!(
                is_full(&pool_view(size, holders), None, &tree),
                full,
                "{case}"
            );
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

    const APPROVE: GateAnswer<'static> = GateAnswer::Approve {
        feedback: None,
        selections: None,
    };
    const REJECT: GateAnswer<'static> = GateAnswer::Reject {
        feedback: Some("no"),
    };

    /// A step's ID, its status and who answered it.
    type Step = (String, String, Option<String>);

    fn step(id: &str, status: &str, by: Option<&str>) -> Step {
        (id.into(), status.into(), by.map(str::to_string))
    }

    fn steps(conn: &Connection) -> Vec<Step> {
        query_collect(
            conn,
            "SELECT id, status, gate_approved_by FROM workflow_run_steps ORDER BY id",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap()
    }

    /// The refusal of an approval and of a rejection of `step_id`, the same for both, which leave
    /// every step as it was.
    fn refused_by_ticket(conn: &Connection, ticket: &str, step_id: Option<&str>) -> ConductorError {
        let before = steps(conn);
        let rejected =
            answer_item_gate(conn, ticket, step_id, "cli", REJECT, Actor::Person).unwrap_err();
        let approved =
            answer_item_gate(conn, ticket, step_id, "cli", APPROVE, Actor::Person).unwrap_err();
        assert_eq!(rejected.to_string(), approved.to_string());
        assert_eq!(steps(conn), before);
        approved
    }

    fn refusal(err: ConductorError) -> GateRefusal {
        match err {
            ConductorError::GateAnswerRefused(refusal) => *refusal,
            other => panic!("not a refused answer: {other}"),
        }
    }

    /// The run and step of each gate the refusal lists.
    fn listed(refusal: &GateRefusal) -> Vec<(&str, &str)> {
        let gates = refusal.waiting_gates.iter();
        gates
            .map(|g| (g.run_id.as_str(), g.step_id.as_str()))
            .collect()
    }

    /// Item 1, `merging`, with a gate waiting in a child of its ticket run and one in its merge
    /// run.
    fn at_two_gates(conn: &Connection) {
        run(conn, "ticket", "ticket-to-pr", "waiting", None);
        run(conn, "child", "iterate-pr", "waiting", Some("ticket"));
        run(conn, "merge", "verify-and-merge", "waiting", None);
        gate(conn, "child-gate", "child", "human_approval", "waiting");
        gate(conn, "merge-gate", "merge", "human_review", "waiting");
        queue_item(conn, "1", "merging", Some("ticket"), Some("merge"));
    }

    #[test]
    fn a_ticket_names_the_run_that_holds_the_gate() {
        for (holder, state) in [
            ("ticket", QueueState::Gated),
            ("child", QueueState::Gated),
            ("prepare", QueueState::Preparing),
            ("merge", QueueState::Merging),
        ] {
            for (answer, status) in [(APPROVE, "completed"), (REJECT, "failed")] {
                let conn = create_test_conn();
                run(&conn, "ticket", "ticket-to-pr", "waiting", None);
                run(&conn, "child", "iterate-pr", "waiting", Some("ticket"));
                run(&conn, "prepare", "prepare-merge", "waiting", None);
                run(&conn, "merge", "merge-prepared", "waiting", None);
                gate(&conn, "the-gate", holder, "human_review", "waiting");
                let id = queue_item(&conn, "1", "pending", None, None);
                crate::queue::edit_item(&conn, &id, |item| {
                    item.state = state;
                    item.workflow_run_id = Some("ticket".into());
                    if state != QueueState::Gated {
                        item.prepare_run_id = Some("prepare".into());
                    }
                    if state == QueueState::Merging {
                        item.merge_run_id = Some("merge".into());
                    }
                })
                .unwrap();

                let named = Some(" the-gate ");
                let gate = answer_item_gate(&conn, "repo-r1#1", named, "me", answer, Actor::Person)
                    .unwrap();
                assert_eq!(gate.run_id, holder);
                assert_eq!(gate.step_id, "the-gate");
                let answered = step("the-gate", status, Some("me"));
                assert_eq!(steps(&conn), [answered], "{holder}");
            }
        }
    }

    #[test]
    fn of_two_waiting_gates_only_the_named_one_is_answered() {
        for (named, holder, other) in [
            ("child-gate", "child", "merge-gate"),
            ("merge-gate", "merge", "child-gate"),
        ] {
            let conn = create_test_conn();
            at_two_gates(&conn);
            let gate =
                answer_item_gate(&conn, "1", Some(named), "me", APPROVE, Actor::Person).unwrap();
            assert_eq!(gate.run_id, holder);
            assert!(steps(&conn).contains(&step(other, "waiting", None)));
        }
    }

    /// A person may overrule CI, which runkon-ops leaves to the gate's resolver.
    #[test]
    fn a_gate_that_a_resolver_decides_is_still_answered_by_hand() {
        for gate_type in ["pr_checks", "pr_approval"] {
            for (answer, status) in [(APPROVE, "completed"), (REJECT, "failed")] {
                let conn = create_test_conn();
                run(&conn, "run1", "wf", "waiting", None);
                gate(&conn, "ci", "run1", gate_type, "waiting");
                answer_gate(&conn, "run1", Some("ci"), "me", answer, Actor::Person).unwrap();
                let answered = step("ci", status, Some("me"));
                assert_eq!(steps(&conn), [answered], "{gate_type}");

                let late = answer_gate(&conn, "run1", Some("ci"), "you", APPROVE, Actor::Person)
                    .unwrap_err();
                assert_eq!(refusal(late).code(), "gate_already_answered");
            }
        }
    }

    #[test]
    fn a_wrong_selection_is_late_on_an_answered_gate_and_wrong_on_an_open_one() {
        let conn = create_test_conn();
        run(&conn, "run1", "wf", "waiting", None);
        gate(&conn, "pick", "run1", "human_review", "waiting");
        conn.execute(
            r#"UPDATE workflow_run_steps SET gate_options = '[{"value":"a","label":"A"}]'"#,
            [],
        )
        .unwrap();
        let wrong = ["b".to_string()];
        let pick = |selections| {
            let answer = GateAnswer::Approve {
                feedback: None,
                selections: Some(selections),
            };
            answer_gate(&conn, "run1", Some("pick"), "me", answer, Actor::Person)
        };
        let open = pick(&wrong).unwrap_err();
        assert!(matches!(open, ConductorError::InvalidInput(_)), "{open}");
        assert!(open.to_string().contains("Invalid gate selection 'b'"));
        assert_eq!(steps(&conn), [step("pick", "waiting", None)]);

        let right = ["a".to_string()];
        pick(&right).unwrap();
        let late = refusal(pick(&wrong).unwrap_err());
        assert_eq!(late.code(), "gate_already_answered");
    }

    #[test]
    fn an_answer_to_a_missing_run_says_so() {
        let conn = create_test_conn();
        let err = answer_gate(&conn, "nope", Some("s1"), "me", APPROVE, Actor::Person).unwrap_err();
        assert!(
            matches!(&err, ConductorError::WorkflowRunNotFound { id } if id == "nope"),
            "{err}"
        );
    }

    #[test]
    fn a_refused_answer_by_ticket_lists_every_waiting_gate_of_the_item() {
        let conn = create_test_conn();
        at_two_gates(&conn);
        // A gate of another item, one of an ended run of this item, and an answered one.
        run(&conn, "other", "ticket-to-pr", "waiting", None);
        gate(&conn, "other-gate", "other", "human_review", "waiting");
        queue_item(&conn, "2", "gated", Some("other"), None);
        run(&conn, "ended", "iterate-pr", "failed", Some("ticket"));
        gate(&conn, "ended-gate", "ended", "human_review", "waiting");
        gate(&conn, "answered", "ticket", "human_review", "waiting");
        answer_gate(
            &conn,
            "ticket",
            Some("answered"),
            "alice",
            APPROVE,
            Actor::Person,
        )
        .unwrap();

        for (step_id, code, says) in [
            (None, "gate_step_id_required", "must name its gate"),
            (Some("  "), "gate_step_id_required", "must name its gate"),
            (Some("nope"), "gate_not_waiting", "there is no such step"),
            (
                Some("other-gate"),
                "gate_not_waiting",
                "it belongs to run other",
            ),
            (Some("ended-gate"), "gate_not_waiting", "its run has ended"),
            (
                Some("answered"),
                "gate_already_answered",
                "already approved by alice",
            ),
        ] {
            let refusal = refusal(refused_by_ticket(&conn, "repo-r1#1", step_id));
            assert_eq!(refusal.code(), code, "{step_id:?}");
            assert!(refusal.message().contains(says), "{}", refusal.message());
            assert_eq!(
                listed(&refusal),
                [("child", "child-gate"), ("merge", "merge-gate")],
                "{step_id:?}"
            );
        }
    }

    #[test]
    fn an_item_with_no_gate_waiting_says_its_state() {
        let conn = create_test_conn();
        queue_item(&conn, "1", "pending", None, None);
        run(&conn, "r2", "ticket-to-pr", "running", None);
        queue_item(&conn, "2", "running", Some("r2"), None);
        run(&conn, "r3", "ticket-to-pr", "completed", None);
        queue_item(&conn, "3", "merged", Some("r3"), None);
        run(&conn, "r4", "ticket-to-pr", "failed", None);
        gate(&conn, "g4", "r4", "human_review", "waiting");
        let failed = queue_item(&conn, "4", "running", Some("r4"), None);
        let from = crate::queue::ParkedFrom::Run;
        crate::queue::park_item(&conn, &failed, "boom", from, None, None, None).unwrap();
        // Answered, and waiting for a slot: `queue status` shows it as ready.
        run(&conn, "r5", "ticket-to-pr", "waiting", None);
        gate(&conn, "g5", "r5", "human_review", "waiting");
        queue_item(&conn, "5", "gated", Some("r5"), None);
        answer_item_gate(&conn, "5", Some("g5"), "me", APPROVE, Actor::Person).unwrap();
        crate::queue::suspend_for_slot(&conn, "r5", "implement");

        for (n, step_id, state) in [
            ("1", None, "pending"),
            ("1", Some("nope"), "pending"),
            ("2", Some("nope"), "running"),
            ("3", None, "merged"),
            ("4", Some("g4"), "failed"),
            ("5", Some("g5"), "ready"),
        ] {
            let ticket = format!("repo-r1#{n}");
            let err = refused_by_ticket(&conn, &ticket, step_id);
            assert_eq!(
                err.to_string(),
                ConductorError::InvalidInput(format!(
                    "{ticket} has no gate waiting: it is {state}"
                ))
                .to_string()
            );
        }
    }

    #[test]
    fn a_ticket_that_is_not_queued_gets_the_error_of_queue_retry() {
        let conn = create_test_conn();
        at_two_gates(&conn);
        let err = refused_by_ticket(&conn, "repo-r1#99", Some("merge-gate"));
        let retry = resolve_item(&conn, "repo-r1#99").unwrap_err();
        assert_eq!(err.to_string(), retry.to_string());
    }

    /// A recorded action: actor, kind, item, run, step and note.
    type Action = (
        String,
        String,
        Option<String>,
        String,
        String,
        Option<String>,
    );

    fn actions(conn: &Connection) -> Vec<Action> {
        query_collect(
            conn,
            "SELECT actor, kind, item_id, run_id, step_id, note FROM queue_actions ORDER BY id",
            [],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ))
            },
        )
        .unwrap()
    }

    #[test]
    fn an_answer_records_its_actor_kind_and_note() {
        for (answer, actor, kind, note) in [
            (
                GateAnswer::Approve {
                    feedback: Some("looks right"),
                    selections: None,
                },
                Actor::Agent,
                "gate_approve",
                Some("looks right".to_string()),
            ),
            (REJECT, Actor::Person, "gate_reject", Some("no".to_string())),
            (APPROVE, Actor::Person, "gate_approve", None),
        ] {
            let conn = create_test_conn();
            let (item, run, step) = at_gate(&conn, QueueState::Gated);
            answer_gate(&conn, &run, Some(&step), "cli", answer, actor).unwrap();
            assert_eq!(
                actions(&conn),
                [(actor.name(), kind.to_string(), Some(item), run, step, note)]
            );
        }
    }

    #[test]
    fn a_refused_answer_records_nothing() {
        let conn = create_test_conn();
        let (_, run, step) = at_gate(&conn, QueueState::Gated);
        answer_gate(&conn, &run, Some(&step), "cli", APPROVE, Actor::Agent).unwrap();
        let late = answer_gate(&conn, &run, Some(&step), "cli", REJECT, Actor::Agent);
        assert!(late.is_err());
        assert!(answer_gate(&conn, &run, None, "cli", APPROVE, Actor::Agent).is_err());
        assert_eq!(actions(&conn).len(), 1, "only the first answer");
    }
}

#[cfg(test)]
mod holder_tests {
    use super::GateHolder;

    #[test]
    fn exactly_one_of_run_and_ticket() {
        assert_eq!(
            GateHolder::new(Some("r"), None).unwrap(),
            GateHolder::Run("r")
        );
        assert_eq!(
            GateHolder::new(None, Some(" a#1 ")).unwrap(),
            GateHolder::Ticket("a#1")
        );
        for (run, ticket) in [(Some("r"), Some("a#1")), (None, None), (Some(" "), None)] {
            let err = GateHolder::new(run, ticket).unwrap_err().to_string();
            assert!(err.contains(GateHolder::EXACTLY_ONE), "{err}");
        }
    }
}
