//! What a person does with a run, through runkon-ops (#4149): answer a gate, cancel it, pause it
//! (#3911), resume it.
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
use rusqlite::{named_params, Connection};
use serde::{Deserialize, Serialize};

use super::ops::{lock, runner_stores, Changes, CommandHost};
use super::retry::{after_retried, resume_step, ResumePoint};
use super::runkon::item::phases;
use super::store::Stores;
use super::{get_item, QueueItem, QueueState};
use crate::config::Config;
use crate::error::{ConductorError, Result};
use crate::usage::admission::{admit_run_resume_at, local_time};
use crate::usage::limit::waiter_is_alive;
use crate::usage::parse_time;
use crate::workflow::RUN_TREE_CTE;
use crate::workflow::{
    dismissed_run_refusal, engine_is_gone, final_run_refusal, get_run_tree_unenriched,
    get_workflow_run, refused_in_tree, GateKind, UsageAdmission, WorkflowRunStatus,
    ALREADY_RUNNING, RESTART_WITH_STEP,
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

/// What [`pause_run`] did (#3911). The CLI, MCP and API answer with it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct RunPause {
    /// The root of the tree that was paused: the pause holds for every run under it.
    pub run_id: String,
    /// Whether the run is paused now: `true` for a run that waited at a gate, for a pool place or
    /// for a usage reset, which pauses at once. `false` while a step runs: the run pauses once it
    /// ends.
    pub in_effect: bool,
    /// Whether a pause had been asked for already. The first one is kept, with its `by`,
    /// `reason` and `since`.
    pub already_requested: bool,
    /// Who asked for the pause in force.
    pub by: String,
    /// Why, when they said.
    pub reason: Option<String>,
    /// When it was asked for (RFC 3339).
    pub since: String,
    /// The step that finishes first when `in_effect` is false; the step the run goes on with
    /// when it is resumed when `in_effect` is true. `None` when none is known.
    pub step: Option<String>,
    /// For a person: what happens now.
    pub message: String,
}

/// Why a pause was refused. Nothing changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PauseRefusal {
    /// The run has ended.
    Ended,
    /// The run is being cancelled.
    BeingCancelled,
}

/// A pause that wasn't made.
#[derive(Debug)]
pub enum PauseError {
    Refused {
        reason: PauseRefusal,
        /// For a person.
        message: String,
    },
    Failed(ConductorError),
}

impl fmt::Display for PauseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PauseError::Refused { message, .. } => f.write_str(message),
            PauseError::Failed(error) => fmt::Display::fmt(error, f),
        }
    }
}

impl std::error::Error for PauseError {}

impl From<ConductorError> for PauseError {
    fn from(error: ConductorError) -> Self {
        PauseError::Failed(error)
    }
}

/// Who a person is on this machine, for a pause or an answer they give from the CLI or MCP:
/// `$USER`, else `fallback`.
pub fn local_person(fallback: &str) -> String {
    std::env::var("USER")
        .ok()
        .filter(|user| !user.trim().is_empty())
        .unwrap_or_else(|| fallback.to_string())
}

/// Pause the tree of run `run_id` at its next step (#3911), for `by` with `reason`. The CLI, MCP
/// and API all come here.
///
/// A step that runs finishes first: an engine that holds a run of the tree pauses it at its next
/// step boundary, and then its process ends. A tree no engine holds (at a gate, waiting for a pool
/// place, for a usage reset, or whose engine is gone) pauses at once. A gate it waits at can still
/// be answered, and the answer counts after the resume. A second pause keeps the first.
/// `conductor workflow resume` takes the pause back before it took effect, or continues the run
/// from the step it paused before.
///
/// `conn` must not be in a transaction.
pub fn pause_run(
    conn: &Connection,
    run_id: &str,
    by: &str,
    reason: Option<&str>,
) -> std::result::Result<RunPause, PauseError> {
    pause_run_at(conn, run_id, by, reason, Utc::now())
}

/// [`pause_run`] at `now`.
pub(crate) fn pause_run_at(
    conn: &Connection,
    run_id: &str,
    by: &str,
    reason: Option<&str>,
    now: DateTime<Utc>,
) -> std::result::Result<RunPause, PauseError> {
    let paused = {
        let person = person_ops(conn)?;
        person.ops.pause(run_id, by, reason, now)
    };
    let paused = match paused {
        Ok(paused) => paused,
        Err(OpError::Refused(refusal)) => return Err(pause_refusal(run_id, refusal)),
        Err(other) => return Err(PauseError::Failed(other.into())),
    };
    let root = paused.run.id.clone();
    let request = paused.run.pause.clone();
    let next = match &paused.run.waiting_on {
        Some(runkon_flow::types::WaitingOn::Paused { step, .. }) if paused.in_effect => {
            Some(step.clone())
        }
        _ => None,
    };
    let step = match next {
        Some(step) => Some(step),
        None if !paused.in_effect => running_step(conn, &root)?,
        None => None,
    };
    let (by, reason, since) = match request {
        Some(request) => (request.by, request.reason, request.requested_at),
        None => (by.to_string(), reason.map(String::from), now.to_rfc3339()),
    };
    let message = pause_message(
        &root,
        paused.in_effect,
        paused.already_requested,
        &by,
        reason.as_deref(),
        &since,
        step.as_deref(),
    );
    Ok(RunPause {
        run_id: root,
        in_effect: paused.in_effect,
        already_requested: paused.already_requested,
        by,
        reason,
        since,
        step,
        message,
    })
}

/// Take back the pause `queue pause --in-flight` asked for the tree of the root run `root`
/// (#3911), through runkon's resume: a request that hasn't taken effect is taken back, and a
/// queue item's paused run is resumed by the queue runner where it paused. Returns whether it was
/// taken back. A run whose request is someone else's, that has none any more, or that ended is
/// left alone ([`TakenBack::NotOurs`]). One that couldn't be resumed stays paused and is reported
/// ([`TakenBack::Failed`]), for the queue to try again.
pub(crate) fn take_back_queue_pause(conn: &Connection, root: &str) -> Result<TakenBack> {
    let Some(run) = get_workflow_run(conn, root)? else {
        return Ok(TakenBack::NotOurs);
    };
    let ours = run
        .pause
        .as_ref()
        .is_some_and(|p| p.by == super::change::QUEUE_PAUSE_BY);
    if !ours || run.status.is_terminal() {
        return Ok(TakenBack::NotOurs);
    }
    let person = person_ops(conn)?;
    match person.ops.resume(root, &ResumeRun::default(), Utc::now()) {
        Ok(RunResumed::PauseTakenBack { .. } | RunResumed::Unpaused { .. }) => {
            Ok(TakenBack::Resumed)
        }
        Ok(_) => Ok(TakenBack::NotOurs),
        Err(e) => {
            tracing::warn!("queue resume: run {root} stays paused: {e}");
            Ok(TakenBack::Failed(e.to_string()))
        }
    }
}

/// Clear the pause request of the root run `root` when `by` asked for it, and return whether it
/// did. The cost cap (#3999) clears its own once it parked the item: the run stays where it paused,
/// for a person's retry to resume from there, and no request is left to pause it again.
pub(crate) fn clear_pause_of(conn: &Connection, root: &str, by: &str) -> Result<bool> {
    let cleared = conn.execute(
        "UPDATE workflow_runs SET pause_requested_by = NULL, pause_reason = NULL, \
         pause_requested_at = NULL WHERE id = :root AND pause_requested_by = :by",
        named_params! { ":root": root, ":by": by },
    )?;
    Ok(cleared > 0)
}

/// What [`take_back_queue_pause`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TakenBack {
    Resumed,
    /// The run isn't paused by the queue pause (any more).
    NotOurs,
    /// The resume failed; the run stays paused.
    Failed(String),
}

/// The step that runs in the tree of `root`, the one that started first. `None` when none runs.
fn running_step(conn: &Connection, root: &str) -> Result<Option<String>> {
    let mut statement = conn.prepare(&format!(
        "{RUN_TREE_CTE}
         SELECT s.step_name FROM workflow_run_steps s JOIN tree t ON s.workflow_run_id = t.id
         WHERE s.status = 'running'
         ORDER BY t.depth DESC, s.started_at, s.id
         LIMIT 1"
    ))?;
    let mut rows =
        statement.query_map(named_params! { ":root": root }, |r| r.get::<_, String>(0))?;
    let first = rows.next().transpose()?;
    Ok(first)
}

/// What a person is told about a pause.
fn pause_message(
    root: &str,
    in_effect: bool,
    already_requested: bool,
    by: &str,
    reason: Option<&str>,
    since: &str,
    step: Option<&str>,
) -> String {
    let why = reason.map(|r| format!(": {r}")).unwrap_or_default();
    let mut message = if already_requested {
        format!("Run {root} already had a pause, asked for by {by} at {since}{why}; it is kept. ")
    } else {
        String::new()
    };
    match (in_effect, step) {
        (true, Some(step)) => message.push_str(&format!(
            "Run {root} is paused before step '{step}'. `conductor workflow resume {root}` goes \
             on from there."
        )),
        (true, None) => message.push_str(&format!(
            "Run {root} is paused. `conductor workflow resume {root}` goes on from where it \
             paused."
        )),
        (false, Some(step)) => message.push_str(&format!(
            "Run {root} pauses after its step '{step}' ends (an agent step can take a while), \
             and then its process ends. `conductor workflow resume {root}` takes the pause back \
             before then, or goes on with the next step after it."
        )),
        (false, None) => message.push_str(&format!(
            "Run {root} pauses at its next step, and then its process ends. `conductor workflow \
             resume {root}` takes the pause back before then, or goes on after it."
        )),
    }
    message
}

/// runkon's refusal to pause `run_id`, as conductor says it.
fn pause_refusal(run_id: &str, refusal: Refusal) -> PauseError {
    let root = refusal
        .ids
        .iter()
        .rev()
        .find(|id| id.kind == IdKind::Run)
        .map_or(run_id, |id| id.id.as_str())
        .to_string();
    match refusal.code {
        RefusalCode::RunNotFound => {
            PauseError::Failed(ConductorError::WorkflowRunNotFound { id: run_id.into() })
        }
        RefusalCode::RunEnded => PauseError::Refused {
            reason: PauseRefusal::Ended,
            message: format!(
                "Cannot pause workflow run {root}: it has ended ({}). Only a run that is \
                 pending, running or waiting can be paused.",
                refusal.status.as_deref().unwrap_or("ended")
            ),
        },
        RefusalCode::RunCancelling => PauseError::Refused {
            reason: PauseRefusal::BeingCancelled,
            message: format!("Cannot pause workflow run {root}: it is being cancelled."),
        },
        _ => PauseError::Failed(OpError::Refused(refusal).into()),
    }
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
    /// The turn limit of the step the run resumes from (`--max-turns`, #4089), for each of its
    /// attempts in this run: it needs `step`, which must be an agent step, and at least 1. A
    /// resume without it gives the run's steps their usual limits again. A queue item's run takes
    /// none: `queue retry --max-turns` gives it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_turns: Option<u32>,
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
    /// The run's pause hadn't taken effect yet, so it was taken back (#3911): the run goes on
    /// in the engine that holds it, and nothing is started.
    PauseTakenBack {
        /// The root of the run's tree.
        run_id: String,
    },
}

impl ResumedRun {
    /// The run's start when the caller is to start it. When the queue runner resumes it instead,
    /// what to tell the person.
    pub fn into_caller(self) -> std::result::Result<Box<ResumeStart>, String> {
        match self {
            ResumedRun::Caller(start) => Ok(start),
            ResumedRun::Runner { item, runner_live } => Err(resumed_by_runner(&item, runner_live)),
            ResumedRun::PauseTakenBack { run_id } => Err(format!(
                "The pause of run {run_id} hadn't taken effect yet, so it was taken back: the run \
                 goes on."
            )),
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
    /// The run, or the root of its tree, was refused on purpose (#4077): a resume would refuse
    /// again.
    Refused,
    /// The queue replaced the run with a newer run of its item (#4799): its `replaced_by`.
    Replaced,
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
    resume_run_at(conn, config, run_id, options, Utc::now())
}

/// [`resume_run`] at `now`, which its checks and the resume use.
pub fn resume_run_at(
    conn: &Connection,
    config: &Config,
    run_id: &str,
    options: &ResumeOptions,
    now: DateTime<Utc>,
) -> std::result::Result<ResumedRun, ResumeError> {
    if options.restart && options.step.is_some() {
        return Err(refuse(ResumeRefusal::RestartWithStep, RESTART_WITH_STEP));
    }
    // A limit that can't hold for a step is refused before anything else (#4089).
    if let Some(n) = options.max_turns {
        if options.restart {
            return Err(invalid_max_turns(
                "--max-turns goes with a resume from a step (--from-step), not with --restart",
            ));
        }
        crate::workflow::turn_limit::check_max_turns(None, options.step.as_deref(), n)
            .map_err(invalid_max_turns)?;
    }
    // A queue item's run and any other alike, and a restart too: each would refuse again (#4077).
    // A run that doesn't exist is reported by the resume itself.
    if let Some(run) = get_workflow_run(conn, run_id)? {
        if let Some(refusal) = refused_in_tree(conn, &run)? {
            return Err(refuse(ResumeRefusal::Refused, refusal));
        }
    }
    let PersonOps {
        ops,
        changes,
        stores,
    } = person_ops(conn)?;
    let resumer = Resumer {
        conn: stores.shared(),
        config: config.clone(),
        now,
    };
    let allowed = Arc::new(Mutex::new(None));
    let keep = Arc::clone(&allowed);
    let ops = ops.with_resume(move |run, request| {
        let start = resumer.check(run, request).map_err(OpError::failed)?;
        *lock(&keep) = Some(Box::new(start));
        Ok(())
    });
    let resumed = ops.resume(run_id, &options.request()?, now);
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
            let start = start.ok_or_else(|| {
                let why = format!("the resume of run {} was allowed without a check", run.id);
                ResumeError::from(ConductorError::Workflow(why))
            })?;
            give_turn_limit(conn, &start, now)?;
            Ok(ResumedRun::Caller(start))
        }
        Ok(RunResumed::PauseTakenBack { run }) => Ok(ResumedRun::PauseTakenBack { run_id: run.id }),
        // A queue item's paused run: its request is cleared, and the runner resumes it where it
        // paused (#3911).
        Ok(RunResumed::Unpaused { item, .. }) => Ok(ResumedRun::Runner {
            item: get_item(conn, &item)?.label(),
            runner_live: super::runner::runner_status(conn)?.running,
        }),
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

/// A refused `--max-turns` (#4089), as invalid input.
fn invalid_max_turns(message: impl Into<String>) -> ResumeError {
    ResumeError::Failed(ConductorError::InvalidInput(message.into()))
}

/// Before the caller starts the resumed run of `start` (#4089): refuse a `--max-turns` for a step
/// that isn't an agent step of the run, then give the step its limit, or, without one, give the
/// run's steps their usual limits again.
fn give_turn_limit(
    conn: &Connection,
    start: &ResumeStart,
    now: DateTime<Utc>,
) -> std::result::Result<(), ResumeError> {
    use crate::workflow::turn_limit;

    let step = start.options.step.as_deref();
    let limit = match start.options.max_turns {
        Some(n) => {
            turn_limit::check_max_turns_for_run(conn, &start.run_id, step, n)?
                .map_err(invalid_max_turns)?;
            step.map(|step| (step, n))
        }
        None => None,
    };
    turn_limit::replace_step_turn_limit(
        conn,
        &start.run_id,
        limit,
        turn_limit::SET_BY_PERSON,
        now,
    )?;
    Ok(())
}

/// Conductor's checks before the resume of a run outside the queue.
struct Resumer {
    conn: Arc<Mutex<Connection>>,
    config: Config,
    /// The time of the resume.
    now: DateTime<Utc>,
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
        if is_starting(run, self.now) {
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
        // Read again here rather than taken from the run's `replaced_by`, whose read failing
        // leaves `null`: a failed read is an error, not a yes (#4799).
        if let Some(replacement) = super::replaced::replacement_of(&conn, &run)? {
            return Err(refuse(
                ResumeRefusal::Replaced,
                format!(
                    "Cannot resume workflow run {}: run {} of queue item {} replaced it.",
                    run.id, replacement.run_id, replacement.item_label
                ),
            ));
        }
        if let Some((reason, message)) = cannot_resume(&run) {
            return Err(refuse(reason, message));
        }
        let admission = admit_run_resume_at(&conn, &self.config, &run, options.force, self.now)?;
        Ok(ResumeStart {
            run_id: run.id.clone(),
            options,
            usage_admission: admission
                .map(|decision| UsageAdmission::Admitted(Box::new(decision)))
                .unwrap_or_default(),
        })
    }
}

/// Why the run `run` can never be resumed, whatever its status: it has nowhere to run, or no
/// snapshot of its workflow. `None` for a run that can. What a failed run offers (#4637) asks here
/// too, so the offer and the resume agree.
pub(crate) fn cannot_resume(
    run: &crate::workflow::ConductorWorkflowRun,
) -> Option<(ResumeRefusal, String)> {
    if run.worktree_id.is_none() && run.repo_id.is_none() && run.ticket_id.is_none() {
        return Some((
            ResumeRefusal::NoTarget,
            format!(
                "Workflow run '{}' was an ephemeral PR run with no registered worktree — \
                 cannot resume.",
                run.id
            ),
        ));
    }
    if run.definition_snapshot.is_none() {
        return Some((
            ResumeRefusal::NoSnapshot,
            format!(
                "Workflow run '{}' has no definition snapshot — cannot resume.",
                run.id
            ),
        ));
    }
    None
}

/// Whether `run` was just started or resumed and its engine hasn't taken it yet. runkon counts it
/// as not held, because it has no owner; conductor marks it `running` under a short lease.
fn is_starting(run: &WorkflowRun, now: DateTime<Utc>) -> bool {
    run.status == WorkflowRunStatus::Running && !engine_is_gone(run, now)
}

/// How long after a run's `ended_at` its engine may still be at work while its lease is live: it
/// stops and joins its lease-refresh thread, and conductor writes the driver run
/// (`finalize_driver`) and any usage limit it hit, each of which can wait out the busy timeout. A
/// retry of a tree with such a run waits for it ([`TreeHold::Finishing`]) instead of resuming
/// under an engine that hasn't let go yet (#4570).
pub(crate) const ENDED_ENGINE_SETTLE_SECS: i64 = 30;

/// Who holds the run tree of a root run, as [`tree_hold`] reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TreeHold {
    /// A run of the tree hasn't ended and a live engine holds it, or it is starting (#4501).
    Live,
    /// No run is live, but `run` ended less than [`ENDED_ENGINE_SETTLE_SECS`] ago and its engine
    /// still holds its lease: the engine may still be finishing its work.
    Finishing { run: String },
    /// Nothing holds the tree.
    Free,
}

/// Who holds the run tree of the root run `root`. A run that hasn't ended is [`TreeHold::Live`]
/// when it has an owner whose lease hasn't run out ([`runkon_queue::cancel::is_held`]), or is
/// `running` under the grace lease of a start or a resume ([`is_starting`]). A run that has ended
/// (completed, failed, cancelled or stopped) never is, whatever its lease says, since runkon gives
/// an engine's lease back only when a run suspends (#4570). Such a run whose lease is live and
/// that ended less than [`ENDED_ENGINE_SETTLE_SECS`] before `now` makes the tree
/// [`TreeHold::Finishing`]. A live run anywhere in the tree wins over that. The whole tree is
/// read, as a child step's engine may renew only the child's lease.
pub(crate) fn tree_hold(conn: &Connection, root: &str, now: DateTime<Utc>) -> Result<TreeHold> {
    let runs = get_run_tree_unenriched(conn, root)?;
    let mut finishing = None;
    for run in runs {
        if !run.status.is_terminal() {
            if runkon_queue::cancel::is_held(&run, now) || is_starting(&run, now) {
                return Ok(TreeHold::Live);
            }
        } else if finishing.is_none() && ended_engine_is_finishing(&run, now) {
            finishing = Some(run.id.clone());
        }
    }
    Ok(finishing.map_or(TreeHold::Free, |run| TreeHold::Finishing { run }))
}

/// Whether the ended `run`'s engine may still be finishing: it has an owner whose lease hasn't run
/// out, and an `ended_at` less than [`ENDED_ENGINE_SETTLE_SECS`] before `now`. An `ended_at` that
/// is missing or can't be read gives no wait.
fn ended_engine_is_finishing(run: &WorkflowRun, now: DateTime<Utc>) -> bool {
    run.owner_token.is_some()
        && runkon_queue::cancel::is_held(run, now)
        && run
            .ended_at
            .as_deref()
            .and_then(WorkflowRun::parse_stored_time)
            .is_some_and(|ended| now < ended + chrono::Duration::seconds(ENDED_ENGINE_SETTLE_SECS))
}

/// Whether a live engine holds the run tree of the root run `root` (#4501): [`tree_hold`] says
/// [`TreeHold::Live`]. A run that has ended doesn't count, whatever its lease (#4570). A pause
/// such a tree shows is one it has gone on from, and a resume of it would start a second engine.
pub(crate) fn tree_is_held(conn: &Connection, root: &str, now: DateTime<Utc>) -> Result<bool> {
    Ok(matches!(tree_hold(conn, root, now)?, TreeHold::Live))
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
        RefusalCode::InvalidRequest if refusal.message.contains("paused") => {
            "it is paused, and the queue runner goes on with it where it paused, which takes no \
             step, model, runtime, max turns, restart or force"
        }
        RefusalCode::InvalidRequest => {
            "the queue runner resumes it, which takes no model, runtime, max turns, restart or \
             force (a retry takes `--max-turns`: `conductor queue retry <ticket> --from-step \
             <step> --max-turns N`)"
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
        match resume_step(conn, item).ok()?? {
            ResumePoint::Step(step) => {
                format!("`conductor queue retry {label} --from-step {step}`")
            }
            // A paused run goes on where it paused (#4561).
            ResumePoint::Paused { .. } => format!("`conductor queue retry {label}`"),
        }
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
