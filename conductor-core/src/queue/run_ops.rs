//! What a person does with a run, through runkon-ops (#4149): answer a gate, cancel it, resume it.
//!
//! runkon decides about the run's status, its lease and its steps. Conductor's own part is here:
//! the checks before a resume that runkon doesn't know ([`Resumer`]), the plan to resume a run
//! after a usage limit, which a cancel drops ([`UsageResume`]), and the words of a refusal. A
//! person may also answer a gate a resolver decides, such as `pr_checks`.
//! What an answer does next is in [`super::gate_answer`], and stopping a cancelled run's agents in
//! [`crate::workflow::cancel_run`].

use std::fmt;
use std::sync::{Arc, Mutex};

use chrono::{DateTime, Utc};
use runkon_flow::types::WorkflowRun;
use runkon_ops::{
    AnswerGate, IdKind, OpError, PlannedResume, QueueOps, Refusal, RefusalCode,
    ResolverGateAnswers, ResumeRun, RunOps, RunResumed,
};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};

use super::ops::{lock, runner_stores, Changes, CommandHost};
use super::retry::{after_retried, resume_step};
use super::runkon::item::phases;
use super::store::Stores;
use super::{get_item, QueueItem, QueueState};
use crate::config::Config;
use crate::error::{ConductorError, Result};
use crate::usage::admission::{admit_run_resume, local_time};
use crate::usage::limit::waiter_is_alive;
use crate::usage::parse_time;
use crate::workflow::{
    dismissed_run_refusal, engine_is_gone, final_run_refusal, get_workflow_run, GateKind,
    UsageAdmission, WorkflowRunStatus, ALREADY_RUNNING, RESTART_WITH_STEP,
};

/// runkon's operations on the runs, on the caller's connection.
///
/// The stores open their own transactions, so `conn` must not be in one.
struct PersonOps<'c> {
    // Dropped before the stores, whose connection it uses.
    ops: RunOps,
    /// Conductor's part of the retry a resume of a queued run makes.
    changes: Changes,
    stores: Stores<'c>,
}

fn person_ops(conn: &Connection) -> Result<PersonOps<'_>> {
    let stores = Stores::on(conn)?;
    let shared = stores.shared();
    let queue_stores = runner_stores(&shared)?;
    // A person may overrule the resolver of a `pr_checks` or `pr_approval` gate.
    let answers = ResolverGateAnswers::only([GateKind::PrChecks, GateKind::PrApproval]);
    let runs = RunOps::new(
        Arc::clone(&queue_stores.runs),
        Arc::clone(&queue_stores.pools),
    )
    .with_person_answers(answers)
    .with_planned_resume(UsageResume {
        conn: Arc::clone(&shared),
    });
    let changes = Changes::new(Arc::clone(&shared), false);
    let host = CommandHost::unchecked(shared, changes.clone());
    let queue = QueueOps::new(queue_stores, phases(), host);
    Ok(PersonOps {
        ops: runs.with_queue(queue),
        changes,
        stores,
    })
}

/// Conductor's plan to resume a run that failed on a usage limit once the limit resets: a waiter
/// process, or the queue runner. A cancel of the run drops it.
struct UsageResume {
    conn: Arc<Mutex<Connection>>,
}

impl PlannedResume for UsageResume {
    fn is_planned(
        &self,
        run: &WorkflowRun,
        _: DateTime<Utc>,
    ) -> std::result::Result<bool, OpError> {
        let run = get_workflow_run(&lock(&self.conn), &run.id).map_err(OpError::failed)?;
        Ok(run.is_some_and(|run| {
            run.status == WorkflowRunStatus::Failed && run.usage_limit.is_some()
        }))
    }

    fn drop_plan(&self, run: &WorkflowRun, _: DateTime<Utc>) -> std::result::Result<(), OpError> {
        crate::workflow::drop_usage_resume(&lock(&self.conn), &run.id).map_err(OpError::failed)
    }
}

/// Record `answer` for the gate `step_id` of run `run_id`. The outer error is a store that can't
/// be opened, the inner one runkon's.
pub(super) fn answer_run_gate(
    conn: &Connection,
    run_id: &str,
    step_id: &str,
    answer: &AnswerGate,
    by: &str,
) -> Result<std::result::Result<(), OpError>> {
    let person = person_ops(conn)?;
    Ok(person
        .ops
        .answer_gate(run_id, step_id, answer, by, Utc::now())
        .map(|_| ()))
}

/// Mark run `run_id` `cancelling`, and end it when neither an engine nor a queue runner is left to
/// do that. Its agents are the caller's to stop.
pub(crate) fn cancel_through_ops(conn: &Connection, run_id: &str, reason: &str) -> Result<()> {
    person_ops(conn)?.ops.cancel(run_id, reason, Utc::now())?;
    Ok(())
}

/// How to resume a run. The default goes on from the step that stopped it.
///
/// Serialized, it is what runkon hands on to conductor's hook without reading it; the step
/// travels in `ResumeRun::step` instead.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResumeOptions {
    /// The step to resume from, one of the root run's.
    #[serde(skip)]
    pub step: Option<String>,
    pub model: Option<String>,
    pub runtime: Option<String>,
    /// Run all steps again.
    pub restart: bool,
    /// Resume even if the usage check refuses.
    pub force: bool,
}

impl ResumeOptions {
    fn request(&self) -> Result<ResumeRun> {
        // The queue's runner takes no host value, so a plain resume sends none.
        let host = (*self
            != ResumeOptions {
                step: self.step.clone(),
                ..Default::default()
            })
        .then(|| serde_json::to_value(self))
        .transpose()
        .map_err(|e| {
            ConductorError::Workflow(format!("the resume options can't be stored: {e}"))
        })?;
        Ok(ResumeRun {
            step: self.step.clone(),
            host,
        })
    }
}

/// An allowed resume of a run outside the queue, for the caller to start.
#[derive(Debug, Clone)]
pub struct ResumeStart {
    /// The run to resume: the root of the tree of the run that was asked for.
    pub run_id: String,
    /// The options the resume was asked with; `step` is one of the root run's.
    pub options: ResumeOptions,
    /// What the usage check decided. It isn't asked again.
    pub usage_admission: UsageAdmission,
}

/// Who resumes the run.
#[derive(Debug, Clone)]
pub enum ResumedRun {
    /// The queue runner: the run is a queue item's, which was retried.
    Runner {
        /// The item, as `repo#ticket`.
        item: String,
        /// Whether a runner is running. Without one, the run resumes once one starts.
        runner_live: bool,
    },
    /// The caller, which has to start the run's engine now.
    Caller(Box<ResumeStart>),
}

impl ResumedRun {
    /// The run's start when the caller is to start it. When the queue runner resumes it instead,
    /// what to tell the person.
    pub fn into_caller(self) -> std::result::Result<Box<ResumeStart>, String> {
        match self {
            ResumedRun::Caller(start) => Ok(start),
            ResumedRun::Runner { item, runner_live } => Err(resumed_by_runner(&item, runner_live)),
        }
    }
}

/// What to tell a person when the queue runner resumes the run of the item `item`.
pub fn resumed_by_runner(item: &str, runner_live: bool) -> String {
    let mut message = format!("The run belongs to queue item {item}: the queue runner resumes it.");
    if !runner_live {
        message.push_str(" No queue runner is running; start one with `conductor queue run`.");
    }
    message
}

/// Why a resume was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResumeRefusal {
    /// The run is completed or cancelled.
    Final,
    Dismissed,
    BeingCancelled,
    /// An engine runs it, or is about to.
    Held,
    /// It is a queue item's run, and the queue's rules don't allow it.
    Queued,
    StepNotFound,
    /// It has no worktree, repo or ticket to run in.
    NoTarget,
    NoSnapshot,
    RestartWithStep,
}

/// A resume that didn't start. The run is as it was.
#[derive(Debug)]
pub enum ResumeError {
    Refused {
        reason: ResumeRefusal,
        /// For a person.
        message: String,
    },
    Failed(ConductorError),
}

impl fmt::Display for ResumeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ResumeError::Refused { message, .. } => f.write_str(message),
            ResumeError::Failed(error) => fmt::Display::fmt(error, f),
        }
    }
}

impl std::error::Error for ResumeError {}

impl From<ConductorError> for ResumeError {
    fn from(error: ConductorError) -> Self {
        ResumeError::Failed(error)
    }
}

fn refuse(reason: ResumeRefusal, message: impl Into<String>) -> ResumeError {
    ResumeError::Refused {
        reason,
        message: message.into(),
    }
}

fn not_found(id: &str) -> ResumeError {
    ResumeError::Failed(ConductorError::WorkflowRunNotFound { id: id.into() })
}

/// Resume run `run_id` for a person. The CLI, MCP, API and TUI all come here.
///
/// The root of the run's tree is resumed. When that is the current run of a queue item, the item
/// is retried and the queue runner resumes it. Any other run is only checked, and the caller
/// starts its engine with the [`ResumeStart`], in the way that fits it.
///
/// `conn` must not be in a transaction. The usage check can take a while, so don't call this on a
/// thread that others wait for.
pub fn resume_run(
    conn: &Connection,
    config: &Config,
    run_id: &str,
    options: &ResumeOptions,
) -> std::result::Result<ResumedRun, ResumeError> {
    if options.restart && options.step.is_some() {
        return Err(refuse(ResumeRefusal::RestartWithStep, RESTART_WITH_STEP));
    }
    let PersonOps {
        ops,
        changes,
        stores,
    } = person_ops(conn)?;
    let resumer = Resumer {
        conn: stores.shared(),
        config: config.clone(),
    };
    let allowed = Arc::new(Mutex::new(None));
    let keep = Arc::clone(&allowed);
    let ops = ops.with_resume(move |run, request| {
        let start = resumer.check(run, request).map_err(OpError::failed)?;
        *lock(&keep) = Some(Box::new(start));
        Ok(())
    });
    let resumed = ops.resume(run_id, &options.request()?, Utc::now());
    match resumed {
        Ok(RunResumed::Runner { changed }) => {
            if let Some(made) = changes.made() {
                after_retried(conn, &made)?;
            }
            Ok(ResumedRun::Runner {
                item: get_item(conn, &changed.item.id.to_string())?.label(),
                runner_live: changed.runner_live,
            })
        }
        Ok(RunResumed::Host { run }) => {
            let start = lock(&allowed).take();
            start.map(ResumedRun::Caller).ok_or_else(|| {
                let why = format!("the resume of run {} was allowed without a check", run.id);
                ConductorError::Workflow(why).into()
            })
        }
        Ok(_) => Err(ConductorError::Workflow(format!(
            "the resume of run {run_id} ended in a way this conductor doesn't know"
        ))
        .into()),
        Err(OpError::Refused(refusal)) => Err(in_our_words(conn, run_id, options, refusal)),
        Err(OpError::Failed(source)) => Err(match source.downcast::<ResumeError>() {
            Ok(error) => *error,
            Err(source) => ResumeError::Failed(OpError::Failed(source).into()),
        }),
        Err(other) => Err(ResumeError::Failed(other.into())),
    }
}

/// Conductor's checks before the resume of a run outside the queue.
struct Resumer {
    conn: Arc<Mutex<Connection>>,
    config: Config,
}

impl Resumer {
    /// Check the root run `run`, which runkon allows to be resumed as `request` says.
    fn check(
        &self,
        run: &WorkflowRun,
        request: &ResumeRun,
    ) -> std::result::Result<ResumeStart, ResumeError> {
        if let Some(refusal) = dismissed_run_refusal(run) {
            return Err(refuse(ResumeRefusal::Dismissed, refusal));
        }
        if is_starting(run, Utc::now()) {
            return Err(refuse(ResumeRefusal::Held, ALREADY_RUNNING));
        }
        let mut options: ResumeOptions = match &request.host {
            Some(host) => serde_json::from_value(host.clone()).map_err(|e| {
                ConductorError::Workflow(format!("the resume options can't be read: {e}"))
            })?,
            None => ResumeOptions::default(),
        };
        options.step = request.step.clone();
        let conn = lock(&self.conn);
        let Some(run) = get_workflow_run(&conn, &run.id)? else {
            return Err(not_found(&run.id));
        };
        if run.worktree_id.is_none() && run.repo_id.is_none() && run.ticket_id.is_none() {
            return Err(refuse(
                ResumeRefusal::NoTarget,
                format!(
                    "Workflow run '{}' was an ephemeral PR run with no registered worktree — \
                     cannot resume.",
                    run.id
                ),
            ));
        }
        if run.definition_snapshot.is_none() {
            return Err(refuse(
                ResumeRefusal::NoSnapshot,
                format!(
                    "Workflow run '{}' has no definition snapshot — cannot resume.",
                    run.id
                ),
            ));
        }
        let admission = admit_run_resume(&conn, &self.config, &run, options.force)?;
        Ok(ResumeStart {
            run_id: run.id.clone(),
            options,
            usage_admission: admission
                .map(|decision| UsageAdmission::Admitted(Box::new(decision)))
                .unwrap_or_default(),
        })
    }
}

/// Whether `run` was just started or resumed and its engine hasn't taken it yet. runkon counts it
/// as not held, because it has no owner; conductor marks it `running` under a short lease.
fn is_starting(run: &WorkflowRun, now: DateTime<Utc>) -> bool {
    run.status == WorkflowRunStatus::Running && !engine_is_gone(run, now)
}

/// runkon's refusal to resume `run_id`, as conductor says it.
fn in_our_words(
    conn: &Connection,
    run_id: &str,
    options: &ResumeOptions,
    refusal: Refusal,
) -> ResumeError {
    let named = |kind| refusal.ids.iter().rev().find(|id| id.kind == kind);
    if let Some(item) = named(IdKind::Item) {
        let found = get_item(conn, &item.id).ok();
        let waits = found
            .as_ref()
            .filter(|_| refusal.code == RefusalCode::RunNotResumable)
            .and_then(|item| usage_wait_refusal(conn, item));
        let message = waits.unwrap_or_else(|| {
            let label = found.map_or_else(|| item.id.clone(), |item| item.label());
            queued_refusal(&label, &refusal)
        });
        return refuse(ResumeRefusal::Queued, message);
    }
    // The root is named last.
    let root = named(IdKind::Run).map_or(run_id, |id| id.id.as_str());
    let status = refusal
        .status
        .as_deref()
        .and_then(|status| status.parse::<WorkflowRunStatus>().ok());
    match refusal.code {
        RefusalCode::RunNotFound => not_found(run_id),
        RefusalCode::RunEnded => refuse(
            ResumeRefusal::Final,
            match status.as_ref().and_then(final_run_refusal) {
                Some(words) => words.to_string(),
                None => refusal.message,
            },
        ),
        RefusalCode::RunNotResumable => refuse(
            ResumeRefusal::BeingCancelled,
            format!("Cannot resume workflow run {root}: it is being cancelled."),
        ),
        RefusalCode::RunHeld => refuse(
            ResumeRefusal::Held,
            match status {
                Some(WorkflowRunStatus::Running) | None => ALREADY_RUNNING.to_string(),
                Some(status) => format!(
                    "Cannot resume workflow run {root}: it is {status}, and the process that runs \
                     it is still alive."
                ),
            },
        ),
        RefusalCode::StepNotFound => refuse(
            ResumeRefusal::StepNotFound,
            format!(
                "Step '{}' not found in workflow run '{root}'",
                options.step.as_deref().unwrap_or_default()
            ),
        ),
        _ => ConductorError::from(OpError::Refused(refusal)).into(),
    }
}

/// Why the run of the queue item `label` isn't resumed by hand, and what to do instead.
fn queued_refusal(label: &str, refusal: &Refusal) -> String {
    let why = match refusal.code {
        RefusalCode::InvalidRequest => {
            "the queue runner resumes it, which takes no model, runtime, restart or force"
        }
        RefusalCode::RunNotResumable => {
            "it can only be resumed while the item is failed and offers a resume"
        }
        _ => refusal.message.as_str(),
    };
    format!(
        "Cannot resume this run: it belongs to queue item {label}, and {why}. See `conductor queue \
         status`; a failed item is retried with `conductor queue retry {label}`."
    )
}

/// Why the run of `item` isn't resumed by hand while it waits for a usage reset, and the two
/// commands that get around the wait (#4361). `None` when the item's run doesn't wait for one, or
/// when that can't be read: [`queued_refusal`] says it then.
fn usage_wait_refusal(conn: &Connection, item: &QueueItem) -> Option<String> {
    // Not a ticket's check: cancelling its run would start the ticket unchecked.
    if !matches!(
        item.state,
        QueueState::Running | QueueState::Preparing | QueueState::Merging
    ) {
        return None;
    }
    let run = get_workflow_run(conn, item.own_run_id()?).ok()??;
    let limit = run.usage_limit.as_ref()?;
    let reset = local_time(&parse_time(&limit.resume_after)?);
    let label = item.label();
    let retry = if item.state == QueueState::Running {
        let step = resume_step(conn, item).ok()??;
        format!("`conductor queue retry {label} --from-step {step}`")
    } else {
        // A failed merge is never resumed.
        format!("`conductor queue retry {label}`, which runs the merge again")
    };
    let when = if waiter_is_alive(limit) {
        format!("It resumes by itself after {reset}.")
    } else {
        format!(
            "The usage limit resets at {reset}, but nothing resumes the run by itself, because no \
             waiter is running."
        )
    };
    Some(format!(
        "Cannot resume this run: it belongs to queue item {label} and waits for a usage reset. \
         {when} To go on now, run `conductor workflow cancel {}`, which ends the wait and fails \
         the item at the queue runner's next poll, then {retry}.",
        run.id
    ))
}

#[cfg(test)]
mod tests;
