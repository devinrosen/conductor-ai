//! Everything about one queue item in one read (#4515): `conductor queue show <ticket>` and
//! `conductor_queue_show`.
//!
//! [`show_item`] collects into one [`QueueShow`] the item as `queue status --json` has it, what
//! it waits for (a held check's questions, a gate with the runs down to it, or its blockers), why
//! it failed (each run of the failure chain and the last step's error), the path of running
//! steps, its newest finished review and the commands that can come next. `--json` and the MCP
//! tool both print [`show_json`], so they can't differ, and cut nothing. [`format_show`] is the
//! text, which cuts only the error, at [`ERROR_TEXT_MAX_CHARS`].
//!
//! It only reads the local database: it doesn't ask GitHub (the blockers are as the runner last
//! stored them) and records nothing.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use rusqlite::Connection;
use serde::Serialize;
use serde_json::Value;

use super::check::CheckState;
use super::person::NeedsPerson;
use super::retry::{RetryAction, RetryOption};
use super::{
    read_queue_at, resolve_item, ItemFilter, ParkedFrom, QueueState, QueueStatusAfter,
    QueueStatusBlocker, QueueStatusItem, StatusEntry,
};
use crate::config::Config;
use crate::error::{ConductorError, Result};
use crate::workflow::manager::failure_chain::run_failure_leaves;
use crate::workflow::{
    get_runs_with_ancestors, get_workflow_run_unenriched, review_for_wait, run_failure_chain,
    running_step_chain, FailedOrStopped, StepLimits, WaitGateSummary, WaitReview,
    WorkflowRunStatus,
};

/// The longest error the text shows, in characters. The JSON has all of it.
pub const ERROR_TEXT_MAX_CHARS: usize = 4_000;

/// Everything about one queue item, as `conductor queue show <ticket> --json` and
/// `conductor_queue_show` give it. Nothing in it is cut.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct QueueShow {
    /// The state in the word `queue status`'s STATE column shows: `failed`, `sign-off`,
    /// `not-ready`, `held` and so on for a parked item, else its state.
    pub shown_state: String,
    /// The item exactly as `queue status --json` has it, with `agent_handling` and `agent_may`.
    pub item: QueueStatusItem,
    /// What the item waits for; `null` when it waits for nothing.
    pub waits: Option<ShowWaits>,
    /// Why it failed: each run from the one that failed down to the failed step, and that step's
    /// error in full. `null` unless the item failed.
    pub failure: Option<ShowFailure>,
    /// The runs from the item's live run down to the deepest one, each with the step at work in
    /// it. Empty when nothing runs.
    pub running: Vec<ShowRunLevel>,
    /// The newest finished review in the item's runs; `null` when there is none.
    pub review: Option<WaitReview>,
    /// The commands that can come next, the recommended one first.
    pub next: Vec<ShowCommand>,
}

/// What an item waits for.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ShowWaits {
    /// Its ready check holds it as not ready, with these questions in full.
    Check {
        questions: Option<String>,
        /// Why the held ticket couldn't be read again, when it couldn't.
        note: Option<String>,
        /// The check's run.
        run_id: Option<String>,
    },
    /// Its run, or a run below it, waits at a gate.
    Gate {
        /// The runs from the item's run down to the one with the gate, which is last.
        path: Vec<ShowRunRef>,
        /// The run with the gate: the one to answer.
        run_id: String,
        /// The gate's step, which an answer names.
        step_id: String,
        step_name: String,
        gate_type: String,
        /// The prompt in full.
        prompt: Option<String>,
        waiting_since: Option<String>,
        /// Whether an agent may answer it now, and why not; as the item's `agent_may`.
        agent_may: Option<super::watch::AgentMay>,
    },
    /// A script step of its run waits for a person (#4616), such as for a dialog on the machine.
    /// Nothing in conductor answers it: the script goes on once the person has done it.
    ScriptWait {
        /// `Script waits for you`.
        label: String,
        /// What the script asks, in its words.
        message: String,
        /// The run of the script's step.
        run_id: Option<String>,
        /// When the wait started.
        since: String,
    },
    /// It waits for other tickets: its blockers, the item a `retry --after` or a merge hold
    /// waits for, or an earlier release.
    Blockers {
        waiting_on: Vec<QueueStatusBlocker>,
        after: Option<QueueStatusAfter>,
        release: Option<String>,
    },
    /// Anything else, in the words of `queue status`'s WAITS ON column: a slot, a merge, the
    /// runner, the usage limit and so on.
    Other { detail: String },
}

/// A run on the way down to a gate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ShowRunRef {
    pub run_id: String,
    pub workflow: String,
}

/// Why an item failed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ShowFailure {
    /// From the run that failed (the ticket run, or the `prepare-merge` or merge run of a failed
    /// merge) down to the run of the failed step, which is last.
    pub chain: Vec<ShowFailureLevel>,
    /// The last step's error in full: its `step_error`, else its result, else the error of the
    /// run that ended without a failed step.
    pub error: String,
}

/// One level of a failure chain.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ShowFailureLevel {
    pub run_id: String,
    pub workflow: String,
    /// The failed step; `(no step)` for a run that ended without one.
    pub step_name: String,
    /// The run a failed `call workflow` step called, which is the next level.
    pub child_run_id: Option<String>,
}

/// One level of the path of running steps.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ShowRunLevel {
    pub run_id: String,
    pub workflow: String,
    pub step_id: String,
    pub step_name: String,
    /// `script`, `workflow` for a `call workflow` step, or `actor` or `reviewer` for an agent.
    pub role: String,
    pub started_at: Option<String>,
    /// How long the step has been running, in seconds, at the time of the read.
    pub running_secs: Option<i64>,
}

/// A command that can come next.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ShowCommand {
    pub command: String,
    /// What it does, in a sentence.
    pub does: String,
    /// True for the one to run when in doubt.
    pub recommended: bool,
}

/// Everything about the item `spec` names (any form `queue retry` takes) at `now`, from the local
/// database. An unknown or ambiguous ticket is an error, as for `queue retry`.
pub fn show_item(
    conn: &Connection,
    config: &Config,
    spec: &str,
    now: DateTime<Utc>,
) -> Result<QueueShow> {
    let wanted = resolve_item(conn, spec)?;
    let mut limits = StepLimits::default();
    let read = read_queue_at(conn, config, ItemFilter::All, &mut limits, now)?;
    let unread = || ConductorError::InvalidInput(format!("can't read {}", wanted.label()));
    let entry = read
        .entries
        .into_iter()
        .find(|e| e.item.id == wanted.id)
        .ok_or_else(unread)?;
    Ok(show_entry(conn, config, &entry, now))
}

/// [`show_item`] of a read `entry`.
fn show_entry(
    conn: &Connection,
    config: &Config,
    entry: &StatusEntry,
    now: DateTime<Utc>,
) -> QueueShow {
    let handling = crate::needs_you::agent_handling_by_item_or_empty(conn, config, now);
    let agent_may = super::agent_may_of_entries(conn, config, std::slice::from_ref(entry), now);
    let mut item = QueueStatusItem::from(entry);
    item.set_agent_handling(&handling);
    item.set_agent_may(&agent_may);
    QueueShow {
        shown_state: entry.shown_state_at(now).to_string(),
        waits: waits_of(conn, entry, &item),
        failure: failure_of(conn, entry),
        running: running_of(conn, &item, now),
        review: review_of(conn, &item),
        next: next_of(entry, &item, now),
        item,
    }
}

/// [`QueueShow`] as JSON, for `queue show --json` and `conductor_queue_show` alike.
pub fn show_json(show: &QueueShow) -> Value {
    serde_json::to_value(show).expect("QueueShow has only string keys")
}

/// Whether the item is held by its ready check.
fn held_by_check(item: &QueueStatusItem) -> bool {
    item.state == QueueState::Parked
        && item
            .check
            .as_ref()
            .is_some_and(|c| c.state == CheckState::Held)
}

fn waits_of(conn: &Connection, entry: &StatusEntry, item: &QueueStatusItem) -> Option<ShowWaits> {
    if held_by_check(item) {
        let check = item.check.as_ref()?;
        return Some(ShowWaits::Check {
            questions: check.questions.clone(),
            note: check.note.clone(),
            run_id: check.run_id.clone(),
        });
    }
    if let Some(gate) = &item.waiting_gate {
        return Some(ShowWaits::Gate {
            path: gate_path(conn, &entry.item.run_ids(), &gate.run_id),
            run_id: gate.run_id.clone(),
            step_id: gate.step_id.clone(),
            step_name: gate.step_name.clone(),
            gate_type: gate.gate_type.clone(),
            prompt: gate.prompt.clone(),
            waiting_since: gate.waiting_since.clone(),
            agent_may: gate.agent_may.clone(),
        });
    }
    if let Some(request) = entry
        .person_request
        .as_ref()
        .filter(|r| r.kind == crate::waits::PersonRequestKind::ScriptWait)
    {
        return Some(ShowWaits::ScriptWait {
            label: request.kind.label().to_string(),
            message: request.asks.clone(),
            run_id: match &request.asker {
                Some(crate::waits::Subject::Run { id }) => Some(id.clone()),
                _ => None,
            },
            since: request.since.clone(),
        });
    }
    if !item.waiting_on.is_empty()
        || item.waiting_after.is_some()
        || item.waiting_for_release.is_some()
    {
        return Some(ShowWaits::Blockers {
            waiting_on: item.waiting_on.clone(),
            after: item.waiting_after.clone(),
            release: item.waiting_for_release.clone(),
        });
    }
    item.display
        .detail
        .clone()
        .map(|detail| ShowWaits::Other { detail })
}

/// The runs from the item's run (one of `own`) down to `gate_run`, followed up through each run's
/// parent. Only `gate_run` when the runs can't be read (logged).
fn gate_path(conn: &Connection, own: &[String], gate_run: &str) -> Vec<ShowRunRef> {
    let runs = get_runs_with_ancestors(conn, &[gate_run]).unwrap_or_else(|e| {
        tracing::warn!(run_id = %gate_run, "reading the runs above a gate: {e}");
        HashMap::new()
    });
    let mut path = Vec::new();
    let mut at = Some(gate_run.to_string());
    while let Some(id) = at.take() {
        if path.iter().any(|r: &ShowRunRef| r.run_id == id) {
            break;
        }
        let run = runs.get(&id);
        path.push(ShowRunRef {
            run_id: id.clone(),
            workflow: run.map(|r| r.workflow_name.clone()).unwrap_or_default(),
        });
        if own.contains(&id) {
            break;
        }
        at = run.and_then(|r| r.parent_workflow_run_id.clone());
    }
    path.reverse();
    path
}

/// The runs to look in for the item's failure, the likeliest first: a failed merge's runs before
/// the ticket run.
fn failed_run_candidates(entry: &StatusEntry) -> Vec<String> {
    let i = &entry.item;
    let ordered = match i.parked_from {
        Some(ParkedFrom::Merge) => [&i.merge_run_id, &i.prepare_run_id, &i.workflow_run_id],
        _ => [&i.workflow_run_id, &i.prepare_run_id, &i.merge_run_id],
    };
    let mut ids: Vec<String> = Vec::new();
    for id in ordered.into_iter().flatten() {
        if !ids.contains(id) {
            ids.push(id.clone());
        }
    }
    ids
}

fn failure_of(conn: &Connection, entry: &StatusEntry) -> Option<ShowFailure> {
    let i = &entry.item;
    let failed = match i.state {
        QueueState::Failed => true,
        QueueState::Parked => i.parked_from != Some(ParkedFrom::Dependency),
        _ => false,
    };
    if !failed {
        return None;
    }
    for run_id in failed_run_candidates(entry) {
        // A run that completed (one that found the ticket already fixed, or a merge that was
        // refused after it) has no failure to show.
        let ended_badly = get_workflow_run_unenriched(conn, &run_id)
            .ok()
            .flatten()
            .is_some_and(|run| {
                run.status.is_failed_or_stopped() || run.status == WorkflowRunStatus::Cancelled
            });
        if !ended_badly {
            continue;
        }
        let chain = match run_failure_chain(conn, &run_id) {
            Ok(chain) => chain,
            Err(e) => {
                tracing::warn!(run_id = %run_id, "reading the failure chain: {e}");
                continue;
            }
        };
        let Some(last) = chain.last() else {
            continue;
        };
        let error = full_error(conn, &run_id, &last.run_id).unwrap_or_else(|| last.error.clone());
        return Some(ShowFailure {
            chain: chain
                .iter()
                .map(|link| ShowFailureLevel {
                    run_id: link.run_id.clone(),
                    workflow: link.workflow_name.clone(),
                    step_name: link.step_name.clone(),
                    child_run_id: link.child_run_id.clone(),
                })
                .collect(),
            error,
        });
    }
    None
}

/// The whole error at the end of `root`'s failure chain: the leaf step's `step_error`, else its
/// result, else the error of `last_run`, the run that ended without a failed step.
fn full_error(conn: &Connection, root: &str, last_run: &str) -> Option<String> {
    let set = |text: &Option<String>| text.clone().filter(|t| !t.trim().is_empty());
    let leaves = run_failure_leaves(conn, &[root.to_string()]).unwrap_or_else(|e| {
        tracing::warn!(run_id = %root, "reading the failed step: {e}");
        HashMap::new()
    });
    if let Some(step) = leaves.get(root) {
        if let Some(text) = set(&step.step_error).or_else(|| set(&step.result_text)) {
            return Some(text);
        }
    }
    let run = get_workflow_run_unenriched(conn, last_run).ok().flatten()?;
    set(&run.error).or_else(|| set(&run.result_summary))
}

fn running_of(conn: &Connection, item: &QueueStatusItem, now: DateTime<Utc>) -> Vec<ShowRunLevel> {
    let Some(run_id) = item.active_run_id.as_deref() else {
        return Vec::new();
    };
    let chain = running_step_chain(conn, run_id).unwrap_or_else(|e| {
        tracing::warn!(run_id = %run_id, "reading the running steps: {e}");
        Vec::new()
    });
    chain
        .into_iter()
        .map(|link| ShowRunLevel {
            running_secs: link.running_secs(now),
            run_id: link.run_id,
            workflow: link.workflow,
            step_id: link.step_id,
            step_name: link.step_name,
            role: link.role,
            started_at: link.started_at,
        })
        .collect()
}

/// The newest finished review in the item's runs, by the review run's ID (a ULID).
fn review_of(conn: &Connection, item: &QueueStatusItem) -> Option<WaitReview> {
    item.run_ids
        .iter()
        .filter_map(|run_id| match review_for_wait(conn, run_id) {
            Ok(review) => review,
            Err(e) => {
                tracing::warn!(run_id = %run_id, "reading the review: {e}");
                None
            }
        })
        .max_by(|a, b| a.run_id.cmp(&b.run_id))
}

fn next_of(entry: &StatusEntry, item: &QueueStatusItem, now: DateTime<Utc>) -> Vec<ShowCommand> {
    let label = format!("{}#{}", item.repo, item.ticket);
    if let Some(gate) = &entry.waiting_gate {
        return gate_commands(gate);
    }
    // Held before it starts (#4600): a person reads it, then takes the label off or starts it.
    if let Some(end) = super::start_hold::hold_end(&label, &item.ticket, &item.start_holds) {
        let does = match end {
            super::start_hold::HoldEnd::TakeLabelOff(_) => {
                "Takes the label needs-triage off, once you have read the ticket; it starts at \
                 the runner's next read."
            }
            super::start_hold::HoldEnd::Approve(_) => {
                "Starts the ticket by an untrusted author, once you have read it. A change of \
                 its title or body holds it again."
            }
        };
        return vec![ShowCommand {
            command: end.command().to_string(),
            does: does.to_string(),
            recommended: true,
        }];
    }
    if held_by_check(item) {
        return vec![
            ShowCommand {
                command: format!("conductor queue answer {label} --body <answer>"),
                does: "Posts the answer on the ticket, syncs it and checks it again.".to_string(),
                recommended: true,
            },
            ShowCommand {
                command: format!("conductor queue recheck {label}"),
                does: "Checks the ticket again, after it was edited.".to_string(),
                recommended: false,
            },
            ShowCommand {
                command: super::start_hold::approve_command(&label),
                does: "Starts it anyway, without the answers.".to_string(),
                recommended: false,
            },
        ];
    }
    if entry.needs_person_reason_at(now) == Some(NeedsPerson::SignOff) {
        return vec![ShowCommand {
            command: super::start_hold::approve_command(&label),
            does: "Signs the PR off, so its merge goes on.".to_string(),
            recommended: true,
        }];
    }
    let Some(plan) = &item.retry else {
        return Vec::new();
    };
    // A retry that can't pass until a person pushes or drops the local commits (#4766) comes after
    // that step, which is the one recommended.
    let by_hand = plan.hand_step.as_ref().map(|step| ShowCommand {
        command: step.command.clone(),
        does: step.does.clone(),
        recommended: true,
    });
    let retries = plan.options.iter().enumerate().filter_map(|(n, option)| {
        Some(ShowCommand {
            command: retry_command(&label, option, n == 0)?,
            does: option.description.clone(),
            recommended: n == 0 && plan.hand_step.is_none(),
        })
    });
    by_hand.into_iter().chain(retries).collect()
}

/// Approve and reject the open `gate`.
fn gate_commands(gate: &WaitGateSummary) -> Vec<ShowCommand> {
    vec![
        ShowCommand {
            command: gate.approve_command(),
            does: "Approves the gate, so the run goes on.".to_string(),
            recommended: true,
        },
        ShowCommand {
            command: gate.reject_command(),
            does: "Rejects the gate, which fails the run unless the gate continues on a \
                   rejection."
                .to_string(),
            recommended: false,
        },
    ]
}

/// The `queue retry` that does `option` for the item `label`. `None` for an option that only a
/// retry without options does, unless it is the `recommended` one, which that retry does.
fn retry_command(label: &str, option: &RetryOption, recommended: bool) -> Option<String> {
    let flag = match (option.action, option.from_step.as_deref()) {
        (RetryAction::CloseAsFixed, _) => " --close-as-fixed".to_string(),
        (RetryAction::FixFromNote, _) => " --fix-from-note".to_string(),
        (RetryAction::StartOver, _) => format!(" {}", super::retry::START_OVER_FLAG),
        (RetryAction::UseFinishedRun, _) if !recommended => " --use-finished-run".to_string(),
        (RetryAction::Resume, Some(step)) => format!(" --from-step {step}"),
        (RetryAction::CheckAgain, _) if !recommended => {
            return Some(format!("conductor queue recheck {label}"));
        }
        _ if recommended => String::new(),
        _ => return None,
    };
    Some(format!("conductor queue retry {label}{flag}"))
}

/// The text of `queue show`: the six sections in order, without those that don't apply. Only the
/// error is cut, at [`ERROR_TEXT_MAX_CHARS`].
pub fn format_show(show: &QueueShow) -> String {
    let mut out = String::new();
    state_section(&mut out, &show.shown_state, &show.item);
    if let Some(waits) = &show.waits {
        waits_section(&mut out, waits);
    }
    if let Some(failure) = &show.failure {
        failure_section(&mut out, failure);
    }
    if !show.running.is_empty() {
        running_section(&mut out, &show.running);
    }
    if let Some(review) = &show.review {
        review_section(&mut out, review);
    }
    if !show.next.is_empty() {
        next_section(&mut out, &show.next, show.item.agent_may.as_ref());
    }
    out.trim_end().to_string()
}

/// Each line of `text`, indented by `pad`.
fn push_indented(out: &mut String, text: &str, pad: &str) {
    for line in text.lines() {
        out.push_str(pad);
        out.push_str(line);
        out.push('\n');
    }
}

/// Section 1: the state in one line, as `queue status` shows it.
fn state_section(out: &mut String, shown_state: &str, item: &QueueStatusItem) {
    let mut line = format!(
        "{}#{} {}  {shown_state}  base {}",
        item.repo, item.ticket, item.title, item.base_branch
    );
    if let Some(pr) = item.pr_number {
        line.push_str(&format!("  PR #{pr}"));
    }
    if let Some(run) = item
        .active_run_id
        .as_deref()
        .or(item.workflow_run_id.as_deref())
    {
        line.push_str(&format!("  run {run}"));
    }
    if let Some(cost) = item.cost_usd {
        line.push_str(&format!("  ${cost:.2}"));
    }
    out.push_str(&line);
    out.push('\n');
    // The label and the WAITS ON text of `queue status`.
    match &item.display.detail {
        Some(detail) => out.push_str(&format!("  {}: {detail}\n", item.display.label)),
        None => out.push_str(&format!("  {}\n", item.display.label)),
    }
}

fn may_line(may: Option<&super::watch::AgentMay>) -> Option<String> {
    let may = may?;
    Some(if may.allowed {
        "An agent may answer it.".to_string()
    } else {
        format!(
            "Only a person may answer it: {}",
            may.reason.as_deref().unwrap_or("an agent may not")
        )
    })
}

/// Section 2: what the item waits for.
fn waits_section(out: &mut String, waits: &ShowWaits) {
    out.push('\n');
    match waits {
        ShowWaits::Check {
            questions,
            note,
            run_id,
        } => {
            out.push_str("Waits for: answers to the ready check's questions");
            if let Some(run) = run_id {
                out.push_str(&format!(" (check run {run})"));
            }
            out.push('\n');
            match questions {
                Some(questions) => push_indented(out, questions, "  "),
                None => out.push_str("  (no questions recorded)\n"),
            }
            if let Some(note) = note {
                out.push_str(&format!("  Note: {note}\n"));
            }
        }
        ShowWaits::Gate {
            path,
            run_id,
            step_id,
            step_name,
            gate_type,
            prompt,
            waiting_since,
            agent_may,
        } => {
            out.push_str(&format!("Waits for: the gate {step_name} ({gate_type})"));
            if let Some(since) = waiting_since {
                out.push_str(&format!(", since {since}"));
            }
            out.push('\n');
            out.push_str(&format!("  Run: {run_id}\n  Step: {step_id}\n"));
            if path.len() > 1 {
                let runs: Vec<String> = path
                    .iter()
                    .map(|r| format!("{} ({})", r.workflow, r.run_id))
                    .collect();
                out.push_str(&format!("  Runs: {}\n", runs.join(" › ")));
            }
            match prompt {
                Some(prompt) => {
                    out.push_str("  Prompt:\n");
                    push_indented(out, prompt, "    ");
                }
                None => out.push_str("  Prompt: (none)\n"),
            }
            if let Some(line) = may_line(agent_may.as_ref()) {
                out.push_str(&format!("  {line}\n"));
            }
        }
        ShowWaits::Blockers {
            waiting_on,
            after,
            release,
        } => {
            out.push_str("Waits for:\n");
            for b in waiting_on {
                let ticket = if b.repo.is_empty() {
                    b.ticket.clone()
                } else {
                    format!("{}#{}", b.repo, b.ticket)
                };
                out.push_str(&format!("  - {ticket} {} ({})\n", b.title, b.reason));
            }
            if let Some(after) = after {
                let state = after.state.map(|s| s.as_str()).unwrap_or("left the queue");
                let what = if after.hold {
                    "its merge is held until"
                } else {
                    "retries once it merges:"
                };
                out.push_str(&format!(
                    "  - {what} {}#{} ({state})\n",
                    after.repo, after.ticket
                ));
            }
            if let Some(release) = release {
                out.push_str(&format!("  - {release}\n"));
            }
        }
        ShowWaits::ScriptWait {
            label,
            message,
            run_id,
            since,
        } => {
            out.push_str(&format!("Waits for: you. {label}, since {since}\n"));
            out.push_str(&format!("  Message: {message}\n"));
            if let Some(run) = run_id {
                out.push_str(&format!("  Run: {run}\n"));
            }
            out.push_str(
                "  Nothing in conductor answers it: the script goes on once you have done it.\n",
            );
        }
        ShowWaits::Other { detail } => out.push_str(&format!("Waits for: {detail}\n")),
    }
}

/// Section 3: why the item failed.
fn failure_section(out: &mut String, failure: &ShowFailure) {
    out.push_str("\nFailed:\n");
    for (depth, level) in failure.chain.iter().enumerate() {
        out.push_str(&format!(
            "  {}{} › {} (run {})\n",
            "  ".repeat(depth),
            level.workflow,
            level.step_name,
            level.run_id
        ));
    }
    out.push_str("Error:\n");
    let chars = failure.error.chars().count();
    if chars > ERROR_TEXT_MAX_CHARS {
        let cut: String = failure.error.chars().take(ERROR_TEXT_MAX_CHARS).collect();
        push_indented(out, &cut, "  ");
        out.push_str(&format!(
            "  … {} more characters (`conductor queue show --json` has them all)\n",
            chars - ERROR_TEXT_MAX_CHARS
        ));
    } else {
        push_indented(out, &failure.error, "  ");
    }
}

/// Section 4: the path of running steps.
fn running_section(out: &mut String, running: &[ShowRunLevel]) {
    out.push_str("\nRunning:\n");
    for (depth, level) in running.iter().enumerate() {
        let time = level
            .running_secs
            .map(|secs| format!(", running {}", crate::usage::fmt_duration(secs)))
            .unwrap_or_default();
        out.push_str(&format!(
            "  {}{} › {} ({}{time}, run {})\n",
            "  ".repeat(depth),
            level.workflow,
            level.step_name,
            level.role,
            level.run_id
        ));
    }
}

/// Section 5: the newest finished review.
fn review_section(out: &mut String, review: &WaitReview) {
    let verdict = match (review.event.as_deref(), review.approved) {
        (Some(event), _) => event.to_string(),
        (None, Some(true)) => "approved".to_string(),
        (None, Some(false)) => "changes asked for".to_string(),
        (None, None) => "no verdict".to_string(),
    };
    out.push_str(&format!("\nReview: {verdict}"));
    if let Some(commit) = &review.commit {
        out.push_str(&format!(" at {commit}"));
    }
    out.push_str(&format!(" (run {})\n", review.run_id));
    for f in &review.blocking {
        let at = match f.line {
            Some(line) => format!("{}:{line}", f.file),
            None => f.file.clone(),
        };
        out.push_str(&format!("  - {at}: {}\n", f.text));
    }
}

/// Section 6: the commands that can come next.
fn next_section(out: &mut String, next: &[ShowCommand], may: Option<&super::watch::AgentMay>) {
    let whose = if may.is_some_and(|m| !m.allowed) {
        " (a person's)"
    } else {
        ""
    };
    out.push_str(&format!("\nNext{whose}:\n"));
    for c in next {
        let mark = if c.recommended { " (recommended)" } else { "" };
        out.push_str(&format!("  {}{mark}\n    {}\n", c.command, c.does));
    }
}

#[cfg(test)]
mod tests;
