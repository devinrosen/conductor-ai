//! Retrying a failed queue item (#3497, #3848): what a retry can do ([`retry_plan`]) and doing
//! it ([`retry_item`] for the CLI and MCP, [`retry_item_by_id`] for the web API).
//!
//! An item that can't be retried is refused with a [`RetryRefusal`], and nothing is written.

use chrono::Utc;
use rusqlite::{named_params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use super::parking::{self, park_kind, ParkKind};
use super::{
    get_item, resolve_item, row_to_item, ParkedFrom, QueueItem, QueueState, CLEAR_PARK_SQL,
    ITEM_SELECT,
};
use crate::db::query_collect;
use crate::error::{ConductorError, Result};
use crate::workflow::WorkflowStepStatus;

/// What a retry does with a failed item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum RetryAction {
    /// Run `verify-and-merge` on the item's PR again.
    MergeAgain,
    /// Resume the item's run from a step.
    Resume,
    /// Start the ticket over with a new run.
    StartOver,
}

impl RetryAction {
    pub fn as_str(self) -> &'static str {
        match self {
            RetryAction::MergeAgain => "merge_again",
            RetryAction::Resume => "resume",
            RetryAction::StartOver => "start_over",
        }
    }
}

/// One thing a retry of an item can do.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct RetryOption {
    pub action: RetryAction,
    /// The step `resume` resumes the run from.
    pub from_step: Option<String>,
    /// What it does, in a sentence for a person.
    pub description: String,
}

/// What a retry of a failed item can do.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct RetryPlan {
    /// The recommended one first. Never empty.
    pub options: Vec<RetryOption>,
}

impl RetryPlan {
    pub fn recommended(&self) -> Option<&RetryOption> {
        self.options.first()
    }

    /// The command that does the recommended option for the item `label`.
    pub fn command(&self, label: &str) -> String {
        let step = self
            .recommended()
            .and_then(|o| o.from_step.as_deref())
            .map(|step| format!(" --from-step {step}"))
            .unwrap_or_default();
        format!("conductor queue retry {label}{step}")
    }
}

/// What a caller asks a retry to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RetryRequest {
    /// `conductor queue retry` without options: run the merge checks again for an item the
    /// merge lane parked, start any other one over.
    Default,
    MergeAgain,
    StartOver,
    /// Resume from this step, or from the recommended one when `None`.
    Resume(Option<String>),
}

impl RetryRequest {
    /// The request that an `action` and a `from_step` describe; the step alone means `resume`.
    /// `Err` says why the two don't fit together.
    pub fn new(
        action: Option<RetryAction>,
        from_step: Option<String>,
    ) -> std::result::Result<Self, String> {
        if from_step.as_deref().is_some_and(|s| s.trim().is_empty()) {
            return Err("from_step is empty".to_string());
        }
        match (action, from_step) {
            (None, None) => Ok(RetryRequest::Default),
            (None | Some(RetryAction::Resume), step) => Ok(RetryRequest::Resume(step)),
            (Some(RetryAction::MergeAgain), None) => Ok(RetryRequest::MergeAgain),
            (Some(RetryAction::StartOver), None) => Ok(RetryRequest::StartOver),
            (Some(other), Some(_)) => Err(format!(
                "from_step applies only to the action resume, not to {}",
                other.as_str()
            )),
        }
    }
}

/// Declares [`RetryRefusalReason`] with each reason's code, so that
/// [`RetryRefusalReason::ALL`] can't miss one.
macro_rules! refusal_reasons {
    ($($(#[$doc:meta])* $reason:ident => $code:literal,)+) => {
        /// Why a retry was refused.
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum RetryRefusalReason {
            $($(#[$doc])* $reason,)+
        }

        impl RetryRefusalReason {
            pub const ALL: &'static [Self] = &[$(Self::$reason),+];

            /// Stable code for API clients.
            pub fn code(self) -> &'static str {
                match self {
                    $(Self::$reason => $code,)+
                }
            }
        }
    };
}

refusal_reasons! {
    /// No queue item has the ID.
    NotFound => "queue_item_not_found",
    /// The item is in another state than failed.
    NotFailed => "queue_item_not_failed",
    /// The item waits behind another one.
    Waiting => "queue_item_waiting",
    NeedsSignOff => "queue_item_needs_sign_off",
    /// The action or step doesn't apply to the item, or its run can't be resumed.
    Unavailable => "queue_retry_unavailable",
    /// Someone else moved the item between the read and the write.
    Changed => "queue_item_changed",
}

/// A refused retry. Nothing was changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetryRefusal {
    pub reason: RetryRefusalReason,
    /// The sentence to show a person.
    pub message: String,
}

fn refusal(reason: RetryRefusalReason, message: String) -> ConductorError {
    ConductorError::QueueRetryRefused(Box::new(RetryRefusal { reason, message }))
}

fn unavailable(message: String) -> ConductorError {
    refusal(RetryRefusalReason::Unavailable, message)
}

/// What a retry did.
#[derive(Debug, Clone)]
pub struct RetryOutcome {
    /// The item after the retry.
    pub item: QueueItem,
    pub action: RetryAction,
    /// The labels of the dependents parked behind it that go back to `pending`.
    pub unparked: Vec<String>,
    /// The step the item's run resumes from, when the retry resumes it.
    pub resume_from_step: Option<String>,
}

impl RetryOutcome {
    /// What happens now, in words for a person. The CLI, MCP and the web API all show it.
    pub fn message(&self, runner_running: bool) -> String {
        let what = match (self.action, &self.resume_from_step) {
            (RetryAction::MergeAgain, _) => "verify-and-merge runs again".to_string(),
            (RetryAction::Resume, Some(step)) => format!("its run resumes from step {step}"),
            (RetryAction::Resume, None) => "its run resumes".to_string(),
            (RetryAction::StartOver, _) => {
                "it starts a new run once its blockers are done".to_string()
            }
        };
        let dependents = if self.unparked.is_empty() {
            String::new()
        } else {
            format!(
                " {} go back to pending and become ready once it merges.",
                self.unparked.join(", ")
            )
        };
        let next = if runner_running {
            "The queue runner picks it up at its next poll."
        } else {
            "The queue runner isn't running; start it on the Mac with `conductor queue run`."
        };
        format!("Retrying {}: {what}.{dependents} {next}", self.item.label())
    }
}

/// The lane that parked the item; a row from before lanes were recorded counts as its run's.
fn lane(item: &QueueItem) -> ParkedFrom {
    item.parked_from.unwrap_or(ParkedFrom::Run)
}

/// What a retry of `item` can do, or `None` unless the item failed. Only reads.
pub fn retry_plan(conn: &Connection, item: &QueueItem) -> Result<Option<RetryPlan>> {
    if park_kind(item) != Some(ParkKind::Failed) {
        return Ok(None);
    }
    if lane(item) == ParkedFrom::Merge {
        return Ok(Some(RetryPlan {
            options: vec![RetryOption {
                action: RetryAction::MergeAgain,
                from_step: None,
                description: "Runs the merge checks again and merges the PR if they pass."
                    .to_string(),
            }],
        }));
    }
    let mut options = Vec::new();
    if item.state == QueueState::Parked {
        if let Some(step) = resume_step(conn, item)? {
            options.push(RetryOption {
                action: RetryAction::Resume,
                description: format!(
                    "Resumes the run from step {step}. Earlier finished steps are kept."
                ),
                from_step: Some(step),
            });
        }
    }
    options.push(RetryOption {
        action: RetryAction::StartOver,
        from_step: None,
        description: if has_worktree(conn, item)? {
            "Starts the ticket over with a new run in the same worktree.".to_string()
        } else {
            "Starts the ticket over with a new run.".to_string()
        },
    });
    Ok(Some(RetryPlan { options }))
}

/// [`retry_plan`] for a status or a wait, which a failed lookup must not fail: it is logged and
/// gives `None`.
pub(super) fn retry_plan_or_none(conn: &Connection, item: &QueueItem) -> Option<RetryPlan> {
    retry_plan(conn, item).unwrap_or_else(|e| {
        tracing::warn!("retry lookup failed for queue item {}: {e}", item.label());
        None
    })
}

/// The step to resume the item's run from: the one it failed at, or the newest unfinished one
/// when the process died before it could mark its step. `None` when the run can't be resumed.
///
/// Always a step of the item's own run, because a resume takes no other: for a failure in a
/// child run it is the `workflow:<name>` step that called it.
fn resume_step(conn: &Connection, item: &QueueItem) -> Result<Option<String>> {
    let run_id = match resumable_run(conn, item) {
        Ok(run_id) => run_id,
        Err(ConductorError::QueueRetryRefused(_)) => return Ok(None),
        Err(e) => return Err(e),
    };
    if let Some(step) = crate::workflow::manager::queries::get_last_failed_step(conn, run_id)? {
        return Ok(Some(step.step_name));
    }
    let steps = crate::workflow::get_workflow_steps(conn, run_id)?;
    Ok(steps
        .into_iter()
        .filter(|s| {
            !matches!(
                s.status,
                WorkflowStepStatus::Completed | WorkflowStepStatus::Skipped
            )
        })
        .max_by(|a, b| (&a.started_at, a.position).cmp(&(&b.started_at, b.position)))
        .map(|s| s.step_name))
}

/// The item's recorded run, when the runner could resume it: the run exists, its status allows
/// a resume and the item's worktree is still recorded. Otherwise a refusal, because the runner
/// would only park the item again.
fn resumable_run<'a>(conn: &Connection, item: &'a QueueItem) -> Result<&'a str> {
    let label = item.label();
    let run_id = item.workflow_run_id.as_deref().ok_or_else(|| {
        unavailable(format!(
            "{label} has no run to resume; start the ticket over instead"
        ))
    })?;
    let run = crate::workflow::get_workflow_run(conn, run_id)?.ok_or_else(|| {
        unavailable(format!(
            "{label}'s run {run_id} no longer exists; start the ticket over instead"
        ))
    })?;
    if crate::workflow::validate_resume_preconditions(&run.status, false, None).is_err() {
        return Err(unavailable(format!(
            "{label}'s run {run_id} is {} and can't be resumed; start the ticket over instead",
            run.status
        )));
    }
    if !has_worktree(conn, item)? {
        return Err(unavailable(format!(
            "{label} has no worktree to resume its run in; start the ticket over instead"
        )));
    }
    Ok(run_id)
}

/// Whether the item's recorded worktree is still in the database.
fn has_worktree(conn: &Connection, item: &QueueItem) -> Result<bool> {
    let Some(id) = item.worktree_id.as_deref() else {
        return Ok(false);
    };
    Ok(conn
        .query_row(
            "SELECT 1 FROM worktrees WHERE id = :id",
            named_params! { ":id": id },
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

/// Refuse a resume from `step` that the runner couldn't do: see [`resumable_run`], and the run
/// must have a step with that name.
fn check_resumable(conn: &Connection, item: &QueueItem, step: &str) -> Result<()> {
    let run_id = resumable_run(conn, item)?;
    let steps = crate::workflow::get_workflow_steps(conn, run_id)?;
    if !steps.iter().any(|s| s.step_name == step) {
        return Err(unavailable(format!(
            "step '{step}' not found in {}'s run {run_id}",
            item.label()
        )));
    }
    Ok(())
}

/// Re-queue the failed item that `spec` names (`conductor queue retry` and
/// `conductor_queue_retry`).
///
/// - An item its run parked (or a legacy `failed` one) starts a fresh run (`pending`; readiness
///   makes it `ready`), or with `from_step` resumes the parked run from that step (`ready`, the
///   runner does the resume through its admission check and cap).
/// - An item the merge lane parked reruns `verify-and-merge` (`approved`). `from_step` doesn't
///   apply to it.
/// - An item that waits behind another one is refused (retry that one), and so is one that
///   needs a sign-off (`queue approve`).
///
/// The item's dependents parked behind it go back to `pending` and become `ready` once it
/// merges.
pub fn retry_item(conn: &Connection, spec: &str, from_step: Option<&str>) -> Result<RetryOutcome> {
    let item = resolve_item(conn, spec)?;
    let request = match from_step {
        Some(step) => RetryRequest::Resume(Some(step.to_string())),
        None => RetryRequest::Default,
    };
    retry_loaded(conn, &item, &request)
}

/// [`retry_item`] for the item whose ID is exactly `item_id`. A named action is refused when it
/// doesn't apply to the item (any more), so it never does something else than was asked.
pub fn retry_item_by_id(
    conn: &Connection,
    item_id: &str,
    request: &RetryRequest,
) -> Result<RetryOutcome> {
    let item = conn
        .query_row(
            &format!("{ITEM_SELECT} WHERE q.id = :id"),
            named_params! { ":id": item_id },
            row_to_item,
        )
        .optional()?
        .ok_or_else(|| {
            refusal(
                RetryRefusalReason::NotFound,
                format!("queue item {item_id} not found; it may have been removed from the queue"),
            )
        })?;
    retry_loaded(conn, &item, request)
}

/// Refuse an item that didn't fail.
fn check_failed(conn: &Connection, item: &QueueItem) -> Result<()> {
    let label = item.label();
    match park_kind(item) {
        Some(ParkKind::Failed) => Ok(()),
        Some(ParkKind::SignOff) => Err(refusal(
            RetryRefusalReason::NeedsSignOff,
            format!("{label} is waiting for a sign-off; run `conductor queue approve {label}`"),
        )),
        Some(ParkKind::Waiting) => {
            let root = item
                .parked_on
                .as_deref()
                .and_then(|id| get_item(conn, id).ok());
            let message = match root {
                Some(root) if park_kind(&root) == Some(ParkKind::SignOff) => {
                    let root = root.label();
                    format!(
                        "{label} waits on {root}, which needs a sign-off; run \
                         `conductor queue approve {root}`"
                    )
                }
                Some(root) => format!("{label} waits on {}; retry that instead", root.label()),
                None => format!(
                    "{label} waits on another item; it is released at the runner's next poll"
                ),
            };
            Err(refusal(RetryRefusalReason::Waiting, message))
        }
        None => Err(refusal(
            RetryRefusalReason::NotFailed,
            format!(
                "{label} is {}, not failed; only a failed item can be retried",
                item.state
            ),
        )),
    }
}

/// The action `request` asks for, with the step to resume from. A refusal when it doesn't apply
/// to the failed `item`.
fn choose_action(
    conn: &Connection,
    item: &QueueItem,
    request: &RetryRequest,
) -> Result<(RetryAction, Option<String>)> {
    let label = item.label();
    let in_merge = lane(item) == ParkedFrom::Merge;
    match request {
        RetryRequest::Default if in_merge => Ok((RetryAction::MergeAgain, None)),
        RetryRequest::Default => Ok((RetryAction::StartOver, None)),
        RetryRequest::MergeAgain if in_merge => Ok((RetryAction::MergeAgain, None)),
        RetryRequest::MergeAgain => Err(unavailable(format!(
            "{label} didn't fail in verify-and-merge, so there is no merge to run again"
        ))),
        RetryRequest::StartOver if !in_merge => Ok((RetryAction::StartOver, None)),
        RetryRequest::StartOver => Err(unavailable(format!(
            "{label} failed in verify-and-merge, and a retry runs only that again"
        ))),
        RetryRequest::Resume(_) if in_merge => Err(unavailable(format!(
            "{label} failed in verify-and-merge, which reruns from the start; only a ticket run \
             can resume from a step"
        ))),
        RetryRequest::Resume(Some(step)) => {
            check_resumable(conn, item, step)?;
            Ok((RetryAction::Resume, Some(step.clone())))
        }
        RetryRequest::Resume(None) => {
            // For its message: the plan only leaves the option out.
            resumable_run(conn, item)?;
            let step = resume_step(conn, item)?.ok_or_else(|| {
                unavailable(format!(
                    "{label}'s run has no unfinished step to resume from; start the ticket over \
                     instead"
                ))
            })?;
            Ok((RetryAction::Resume, Some(step)))
        }
    }
}

/// Retry `item` as it was read. Refused when it changed since.
pub(super) fn retry_loaded(
    conn: &Connection,
    item: &QueueItem,
    request: &RetryRequest,
) -> Result<RetryOutcome> {
    check_failed(conn, item)?;
    let (action, step) = choose_action(conn, item, request)?;
    let unparked: Vec<String> = query_collect(
        conn,
        &format!("{ITEM_SELECT} WHERE q.parked_on = :id AND q.state = 'parked'"),
        named_params! { ":id": item.id },
        row_to_item,
    )?
    .iter()
    .map(QueueItem::label)
    .collect();

    let assignments = match action {
        RetryAction::MergeAgain => "state = 'approved', merge_run_id = NULL",
        RetryAction::StartOver => {
            "state = 'pending', workflow_run_id = NULL, resume_from_step = NULL"
        }
        RetryAction::Resume => "state = 'ready', resume_from_step = :step",
    };
    // The UPDATE rechecks the item, so of two retries, or a retry and the runner, only the first
    // takes effect. `updated_at` also tells apart an item that was retried and failed again.
    let sql = format!(
        "UPDATE queue_items SET {assignments}, {CLEAR_PARK_SQL}, updated_at = :now \
         WHERE id = :id AND state IN ('parked', 'failed') AND updated_at = :seen"
    );
    let now = Utc::now().to_rfc3339();
    let mut params: Vec<(&str, &dyn rusqlite::ToSql)> = vec![
        (":now", &now),
        (":id", &item.id),
        (":seen", &item.updated_at),
    ];
    if action == RetryAction::Resume {
        params.push((":step", &step));
    }
    if conn.execute(&sql, params.as_slice())? == 0 {
        return Err(refusal(
            RetryRefusalReason::Changed,
            format!(
                "{} changed while it was being retried; check the queue again",
                item.label()
            ),
        ));
    }
    // The retry is recorded. The runner reconciles on every poll too, so a busy database here
    // must not report it as failed.
    if let Err(e) = parking::reconcile_parked(conn) {
        tracing::warn!("releasing the items behind {}: {e}", item.label());
    }
    Ok(RetryOutcome {
        item: get_item(conn, &item.id)?,
        action,
        unparked,
        resume_from_step: step,
    })
}
