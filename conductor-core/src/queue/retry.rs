//! Retrying a failed queue item (#3497, #3848): what a retry can do ([`retry_plan`]) and doing
//! it ([`retry_item`] for the CLI and MCP, [`retry_item_by_id`] for the web API).
//!
//! An item whose run found its ticket already fixed (#3891) is retried the same way: closing it
//! as fixed ([`RetryAction::CloseAsFixed`], which closes the GitHub issue through an
//! [`IssueCloser`] and makes the item `closed`) or starting it over.
//!
//! An item that can't be retried is refused with a [`RetryRefusal`], and nothing is written.
//!
//! An item its check held as not ready (#3872) is retried by checking it again
//! ([`RetryAction::CheckAgain`]): its stored verdict is forgotten and the runner runs the check
//! once more. (`queue approve` starts it anyway instead.)
//!
//! An item whose merge stopped at a `human_review` gate a person rejected with a note (#4251) can
//! be retried by fixing the PR from that note ([`RetryAction::FixFromNote`]): the merge runs
//! again with the gate's prompt and the note as inputs, and fixes the PR before its checks. The
//! note is read from the gate step ([`rejected_gate_note`]), so it is stored nowhere new.
//!
//! A retry can also wait for another item to merge first ([`retry_item_after`], #3877): the
//! checks and the wait are in [`super::after`]. A retry ends a being-fixed mark.

use chrono::Utc;
use rusqlite::{named_params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use super::check::CheckState;
use super::parking::{self, park_kind, ParkKind};
use super::store::Stores;
use super::{
    clear_park, find_item, get_item, list_live_items, resolve_item, ParkedFrom, QueueItem,
    QueueState,
};
use crate::error::{ConductorError, Result};
use crate::github::parse_github_remote;
use crate::workflow::WorkflowStepStatus;

/// What a retry does with a failed item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum RetryAction {
    /// Run the merge of the item's PR again: `prepare-merge` (#4217), or `verify-and-merge` in a
    /// repo without `merge-prepared`.
    MergeAgain,
    /// Resume the item's run from a step.
    Resume,
    /// Start the ticket over with a new run.
    StartOver,
    /// Close the ticket as already fixed (#3891): closes the GitHub issue with a link to the
    /// evidence and finishes the item (`closed`).
    CloseAsFixed,
    /// Check a ticket held as not ready again (#3872), even if it didn't change.
    CheckAgain,
    /// Fix the PR from the note of the `human_review` gate a person rejected (#4251), then run
    /// the merge again as [`RetryAction::MergeAgain`] does. Offered only when the rejection has
    /// a note.
    FixFromNote,
}

impl RetryAction {
    /// Whether the action continues the merge lane as `merge_again` does (#4251): the item goes
    /// back to `approved` on its own worktree, which needs no base sync first.
    pub fn continues_merge(self) -> bool {
        matches!(self, RetryAction::MergeAgain | RetryAction::FixFromNote)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            RetryAction::MergeAgain => "merge_again",
            RetryAction::Resume => "resume",
            RetryAction::StartOver => "start_over",
            RetryAction::CloseAsFixed => "close_as_fixed",
            RetryAction::CheckAgain => "check_again",
            RetryAction::FixFromNote => "fix_from_note",
        }
    }
}

impl std::str::FromStr for RetryAction {
    type Err = String;

    fn from_str(s: &str) -> std::result::Result<Self, String> {
        [
            RetryAction::MergeAgain,
            RetryAction::Resume,
            RetryAction::StartOver,
            RetryAction::CloseAsFixed,
            RetryAction::CheckAgain,
            RetryAction::FixFromNote,
        ]
        .into_iter()
        .find(|a| a.as_str() == s)
        .ok_or_else(|| format!("unknown retry action: {s}"))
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
        let flag = match self.recommended() {
            Some(RetryOption {
                action: RetryAction::CloseAsFixed,
                ..
            }) => " --close-as-fixed".to_string(),
            Some(RetryOption {
                action: RetryAction::FixFromNote,
                ..
            }) => " --fix-from-note".to_string(),
            Some(RetryOption {
                from_step: Some(step),
                ..
            }) => format!(" --from-step {step}"),
            _ => String::new(),
        };
        format!("conductor queue retry {label}{flag}")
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
    /// Close an item whose run found its ticket already fixed (#3891).
    CloseAsFixed,
    /// Check an item held as not ready again (#3872).
    CheckAgain,
    /// Fix the PR from a rejected person gate's note, then merge again (#4251).
    FixFromNote,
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
            (Some(RetryAction::CloseAsFixed), None) => Ok(RetryRequest::CloseAsFixed),
            (Some(RetryAction::CheckAgain), None) => Ok(RetryRequest::CheckAgain),
            (Some(RetryAction::FixFromNote), None) => Ok(RetryRequest::FixFromNote),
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
    /// The item is in another state than failed (or already fixed).
    NotFailed => "queue_item_not_failed",
    /// The item waits behind another one.
    Waiting => "queue_item_waiting",
    NeedsSignOff => "queue_item_needs_sign_off",
    /// The action or step doesn't apply to the item, or its run can't be resumed.
    Unavailable => "queue_retry_unavailable",
    /// Someone else moved the item between the read and the write.
    Changed => "queue_item_changed",
}

/// Closes a ticket's GitHub issue for [`RetryAction::CloseAsFixed`]. A trait so tests close
/// nothing.
pub trait IssueCloser {
    /// Close issue `issue` of the repo whose remote is `remote_url` as completed, with `comment`.
    fn close_issue(&self, remote_url: &str, issue: &str, comment: &str) -> Result<()>;
}

/// [`IssueCloser`] backed by `gh issue close --reason completed --comment`.
#[derive(Debug, Clone, Copy, Default)]
pub struct GhIssueCloser;

impl IssueCloser for GhIssueCloser {
    fn close_issue(&self, remote_url: &str, issue: &str, comment: &str) -> Result<()> {
        let (owner, repo) = parse_github_remote(remote_url).ok_or_else(|| {
            ConductorError::InvalidInput(format!("{remote_url} is not a GitHub remote"))
        })?;
        crate::github::close_issue_with_comment(&owner, &repo, issue, comment)
    }
}

/// A refused retry. Nothing was changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetryRefusal {
    pub reason: RetryRefusalReason,
    /// The sentence to show a person.
    pub message: String,
}

pub(super) fn refusal(reason: RetryRefusalReason, message: String) -> ConductorError {
    ConductorError::QueueRetryRefused(Box::new(RetryRefusal { reason, message }))
}

pub(super) fn unavailable(message: String) -> ConductorError {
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
    /// [`RetryAction::CloseAsFixed`] closed the ticket's GitHub issue. False for a ticket of
    /// another tracker, which a person closes there.
    pub issue_closed: bool,
    /// The label of the item the retry waits for (`queue retry --after`, #3877). The retry is
    /// recorded, and the runner applies it once that item merges.
    pub after: Option<String>,
    /// That item had already merged: the runner applies the retry at its next poll.
    pub after_done: bool,
}

impl RetryOutcome {
    /// What happens now, in words for a person. The CLI, MCP and the web API all show it.
    pub fn message(&self, runner_running: bool) -> String {
        if self.action == RetryAction::CloseAsFixed {
            return self.closed_message(runner_running);
        }
        let what = match (self.action, &self.resume_from_step) {
            (RetryAction::MergeAgain, _) => format!("{} runs again", rerun_workflow(&self.item)),
            (RetryAction::FixFromNote, _) => format!(
                "{} runs again and first has an agent make the change the person's note asks \
                 for",
                rerun_workflow(&self.item)
            ),
            (RetryAction::Resume, Some(step)) => format!("its run resumes from step {step}"),
            (RetryAction::Resume, None) => "its run resumes".to_string(),
            (RetryAction::StartOver, _) => {
                "it starts a new run once its blockers are done".to_string()
            }
            (RetryAction::CloseAsFixed, _) => unreachable!("handled above"),
            (RetryAction::CheckAgain, _) => {
                "its ticket is checked again before it starts".to_string()
            }
        };
        let label = self.item.label();
        let follow_up = self.follow_up(runner_running, " once it merges", Some("it"));
        let Some(after) = &self.after else {
            return format!("Retrying {label}: {what}.{follow_up}");
        };
        let base_sync = if self.action.continues_merge() {
            ""
        } else {
            " Its worktree gets the new base first."
        };
        if self.after_done {
            format!(
                "{after} already merged, so {label} is retried at the runner's next poll: \
                 {what}.{base_sync}{follow_up}"
            )
        } else {
            format!(
                "{label} is pending and waits for {after} to merge, then {what}.{base_sync} If \
                 {after} fails or leaves the queue, {label} is failed again.{follow_up}"
            )
        }
    }

    /// [`Self::message`] for [`RetryAction::CloseAsFixed`].
    fn closed_message(&self, runner_running: bool) -> String {
        let issue = if self.issue_closed {
            "its issue is closed as completed"
        } else {
            "its ticket isn't on GitHub, so close it in its tracker"
        };
        // The closed item itself is finished: the runner has only its dependents to pick up.
        let follow_up = self.follow_up(
            runner_running,
            "",
            (!self.unparked.is_empty()).then_some("them"),
        );
        format!(
            "Closed {} as already fixed: {issue}, and the item is finished.{follow_up}",
            self.item.label()
        )
    }

    /// The sentences after what a retry did, each with a leading space: the dependents that go
    /// back to `pending` (ready `ready_when`), and, when the runner has something to pick up
    /// (`picks_up`), what the runner does about it.
    fn follow_up(&self, runner_running: bool, ready_when: &str, picks_up: Option<&str>) -> String {
        let mut out = String::new();
        if !self.unparked.is_empty() {
            out.push_str(&format!(
                " {} go back to pending and become ready{ready_when}.",
                self.unparked.join(", ")
            ));
        }
        match picks_up {
            Some(what) if runner_running => out.push_str(&format!(
                " The queue runner picks {what} up at its next poll."
            )),
            Some(_) => out.push_str(
                " The queue runner isn't running; start it on the Mac with `conductor queue run`.",
            ),
            None => {}
        }
        out
    }
}

/// The lane that parked the item; a row from before lanes were recorded counts as its run's.
fn lane(item: &QueueItem) -> ParkedFrom {
    item.parked_from.unwrap_or(ParkedFrom::Run)
}

/// What a retry of `item` can do, or `None` unless the item failed or its run found it already
/// fixed. Only reads.
pub fn retry_plan(conn: &Connection, item: &QueueItem) -> Result<Option<RetryPlan>> {
    match park_kind(item) {
        // A retry of an item being fixed ends the mark (#3877). One the runner retries itself
        // (#4265) runs its merge again at once.
        Some(ParkKind::Failed | ParkKind::BeingFixed | ParkKind::TransientRetry) => {}
        Some(ParkKind::AlreadyFixed) => return already_fixed_plan(conn, item).map(Some),
        // A settling item (#4220) is checked again at once, as a not-ready one.
        Some(ParkKind::NotReady | ParkKind::Settling) => {
            return Ok(Some(RetryPlan {
                options: vec![RetryOption {
                    action: RetryAction::CheckAgain,
                    from_step: None,
                    description: "Checks the ticket again, even if it didn't change. Editing or \
                                  commenting on the ticket checks it again too, and `conductor \
                                  queue approve` starts it anyway."
                        .to_string(),
                }],
            }))
        }
        _ => return Ok(None),
    }
    if lane(item) == ParkedFrom::Merge {
        let mut options = Vec::new();
        if rejected_gate_note(conn, item)?.is_some() {
            options.push(RetryOption {
                action: RetryAction::FixFromNote,
                from_step: None,
                description: "Has an agent make the change the person's note at the gate asks \
                              for, then builds, tests, pushes and reviews it, runs the merge \
                              checks again and asks at the gate again if needed."
                    .to_string(),
            });
        }
        options.push(RetryOption {
            action: RetryAction::MergeAgain,
            from_step: None,
            description: "Runs the merge checks again and merges the PR if they pass.".to_string(),
        });
        return Ok(Some(RetryPlan { options }));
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

/// The gate whose rejection [`RetryAction::FixFromNote`] fixes from (#4251).
pub const NOTE_GATE: &str = "human_review";

/// A `human_review` gate a person rejected with a note (#4251).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GateNote {
    /// The merge run whose tree holds the gate: the item's `prepare-merge` run, or its
    /// `verify-and-merge` run, whose gate is in a child `prepare-merge` run.
    pub run_id: String,
    /// The gate's prompt: the criterion and what was tried.
    pub prompt: String,
    /// The person's note. Never blank.
    pub note: String,
}

/// The run whose tree holds `item`'s rejected gate: its `prepare-merge` run, or a repo without
/// that, its `verify-and-merge` run.
fn gate_tree_run(item: &QueueItem) -> Option<&str> {
    item.prepare_run_id
        .as_deref()
        .or(item.merge_run_id.as_deref())
}

/// The note of the `human_review` gate a person rejected in `item`'s last merge run, when the
/// merge lane parked it for that rejection and the note isn't blank. Only reads.
pub fn rejected_gate_note(conn: &Connection, item: &QueueItem) -> Result<Option<GateNote>> {
    if lane(item) != ParkedFrom::Merge
        || !item
            .parked_reason
            .as_deref()
            .is_some_and(|r| r.contains(&format!("rejected at {NOTE_GATE}")))
    {
        return Ok(None);
    }
    // The gate is in `prepare-merge`; a repo without it has it under `verify-and-merge`.
    let Some(run_id) = gate_tree_run(item) else {
        return Ok(None);
    };
    gate_note_in(conn, run_id)
}

/// The newest `human_review` gate a person rejected with a note that isn't blank, in the run
/// tree of `run_id`. `None` when there is none, or the run is gone.
pub fn gate_note_in(conn: &Connection, run_id: &str) -> Result<Option<GateNote>> {
    // `+s.status`: look the steps up by run, not by status (#4339).
    let found: Option<(Option<String>, Option<String>)> = conn
        .query_row(
            &format!(
                "{cte}
                 SELECT s.gate_prompt, s.gate_feedback FROM workflow_run_steps s \
                 WHERE s.workflow_run_id IN (SELECT id FROM tree) \
                   AND s.step_name = :gate AND s.gate_type = :gate AND +s.status = 'failed' \
                   AND s.gate_approved_by IS NOT NULL \
                 ORDER BY datetime(s.started_at) DESC, s.position DESC, s.id DESC LIMIT 1",
                cte = crate::workflow::RUN_TREE_CTE,
            ),
            named_params! { ":root": run_id, ":gate": NOTE_GATE },
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    // An empty or blank note is no note, as `record-gate-answer.sh` has it.
    Ok(found.and_then(|(prompt, note)| {
        let note = note.filter(|n| !n.trim().is_empty())?;
        Some(GateNote {
            run_id: run_id.to_string(),
            prompt: prompt.unwrap_or_default(),
            note,
        })
    }))
}

/// The options for an item whose run found its ticket already fixed (#3891): close it, or start
/// it over for a person who disagrees. Its run completed, so there is nothing to resume.
fn already_fixed_plan(conn: &Connection, item: &QueueItem) -> Result<RetryPlan> {
    let close = if ticket_source_type(conn, item)?.as_deref() == Some("github") {
        "Closes the issue as completed with a link to the evidence, and finishes the item; the \
         items waiting on it become ready."
    } else {
        "Finishes the item; close the ticket in its tracker yourself. The items waiting on it \
         become ready."
    };
    Ok(RetryPlan {
        options: vec![
            RetryOption {
                action: RetryAction::CloseAsFixed,
                from_step: None,
                description: close.to_string(),
            },
            RetryOption {
                action: RetryAction::StartOver,
                from_step: None,
                description: "Starts the ticket over with a new run, for when it isn't fixed."
                    .to_string(),
            },
        ],
    })
}

/// The item's ticket source (`github`, `jira`, ...), `None` when the ticket row is gone.
pub(super) fn ticket_source_type(conn: &Connection, item: &QueueItem) -> Result<Option<String>> {
    Ok(conn
        .query_row(
            "SELECT source_type FROM tickets WHERE id = :id",
            named_params! { ":id": item.ticket_id },
            |r| r.get(0),
        )
        .optional()?)
}

/// The remote URL of the item's repo.
fn repo_remote(conn: &Connection, item: &QueueItem) -> Result<String> {
    Ok(conn.query_row(
        "SELECT remote_url FROM repos WHERE id = :id",
        named_params! { ":id": item.repo_id },
        |r| r.get(0),
    )?)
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
/// `conductor_queue_retry`), doing what `request` asks.
///
/// - An item its run parked (or a legacy `failed` one) starts a fresh run (`pending`; readiness
///   makes it `ready`), or with `from_step` resumes the parked run from that step (`ready`, the
///   runner does the resume through its admission check and cap).
/// - An item the merge lane parked goes back to `approved`: it prepares its PR again with
///   `prepare-merge` (#4217), or reruns `verify-and-merge` in a repo without `merge-prepared`.
///   `from_step` doesn't apply to it.
/// - An item whose run found its ticket already fixed (#3891) is closed as fixed with
///   [`RetryRequest::CloseAsFixed`]: `closer` closes its GitHub issue, then it becomes `closed`.
///   Without that request it starts over.
/// - An item that waits behind another one is refused (retry that one), and so is one that
///   needs a sign-off (`queue approve`).
///
/// The item's dependents parked behind it go back to `pending` and become `ready` once it
/// merges, or at once when it is closed as fixed.
pub fn retry_item(
    conn: &Connection,
    spec: &str,
    request: &RetryRequest,
    closer: &dyn IssueCloser,
) -> Result<RetryOutcome> {
    retry_item_after(conn, spec, request, closer, None)
}

/// [`retry_item`], or with `after` (`queue retry --after`, #3877) a retry that waits for the
/// queue item `after` names to merge: the item becomes `pending`, and the runner applies the
/// retry once that item is done ([`super::after`]).
pub fn retry_item_after(
    conn: &Connection,
    spec: &str,
    request: &RetryRequest,
    closer: &dyn IssueCloser,
    after: Option<&str>,
) -> Result<RetryOutcome> {
    let item = resolve_item(conn, spec)?;
    check_failed(conn, &item)?;
    let (action, step) = choose_action(conn, &item, request)?;
    match after {
        Some(after) => super::after::retry_after(conn, &item, action, step, after),
        None => retry_chosen(conn, &item, action, step, closer),
    }
}

/// [`retry_item`] for the item whose ID is exactly `item_id`. A named action is refused when it
/// doesn't apply to the item (any more), so it never does something else than was asked.
pub fn retry_item_by_id(
    conn: &Connection,
    item_id: &str,
    request: &RetryRequest,
    closer: &dyn IssueCloser,
) -> Result<RetryOutcome> {
    let item = find_item(conn, item_id)?.ok_or_else(|| {
        refusal(
            RetryRefusalReason::NotFound,
            format!("queue item {item_id} not found; it may have been removed from the queue"),
        )
    })?;
    retry_loaded(conn, &item, request, closer)
}

/// Refuse an item that didn't fail (or wasn't found already fixed).
fn check_failed(conn: &Connection, item: &QueueItem) -> Result<()> {
    let label = item.label();
    match park_kind(item) {
        Some(
            ParkKind::Failed
            | ParkKind::AlreadyFixed
            | ParkKind::BeingFixed
            | ParkKind::NotReady
            | ParkKind::Settling
            | ParkKind::TransientRetry,
        ) => Ok(()),
        Some(ParkKind::SignOff) => Err(refusal(
            RetryRefusalReason::NeedsSignOff,
            format!("{label} is waiting for a sign-off; run `conductor queue approve {label}`"),
        )),
        // Nothing failed: a person merges its PR (#3920).
        Some(ParkKind::Held) => Err(refusal(
            RetryRefusalReason::NotFailed,
            format!(
                "{label} is held for a person to merge its PR ({}); it leaves the queue when \
                 the PR merges or closes",
                super::hold_reason(item).unwrap_or("no reason given")
            ),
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
                Some(root) if park_kind(&root) == Some(ParkKind::BeingFixed) => {
                    let note = root.being_fixed.as_ref().map_or("", |b| b.note.as_str());
                    format!(
                        "{label} waits on {}, which is being fixed ({note}); it is released \
                         when that is retried",
                        root.label()
                    )
                }
                Some(root) => format!("{label} waits on {}; retry that instead", root.label()),
                None => format!(
                    "{label} waits on another item; it is released at the runner's next poll"
                ),
            };
            Err(refusal(RetryRefusalReason::Waiting, message))
        }
        None => {
            let message = match super::after::waiting_after(conn, item).filter(|a| !a.hold) {
                Some(after) => format!(
                    "{label} already waits for {} to merge, then retries; remove it from the \
                     queue to drop the retry",
                    after.label()
                ),
                None => format!(
                    "{label} is {}, not failed; only a failed item can be retried",
                    item.state
                ),
            };
            Err(refusal(RetryRefusalReason::NotFailed, message))
        }
    }
}

/// The workflow a parked `item` failed in, of those of its merge: `merge-prepared` once it has a
/// merge run after a `prepare-merge` one, `prepare-merge` before that (#4217), else the one-run
/// `verify-and-merge`.
fn failed_workflow(item: &QueueItem) -> &'static str {
    super::runner::finish_workflow(item.prepare_run_id.is_some(), item.merge_run_id.is_some())
}

/// The workflow a merge again of `item` runs: `prepare-merge` for an item that prepares its PR
/// (#4217), else `verify-and-merge`.
fn rerun_workflow(item: &QueueItem) -> &'static str {
    super::runner::finish_workflow(item.prepare_run_id.is_some(), false)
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
    let already_fixed = park_kind(item) == Some(ParkKind::AlreadyFixed);
    if matches!(
        park_kind(item),
        Some(ParkKind::NotReady | ParkKind::Settling)
    ) {
        return match request {
            RetryRequest::Default | RetryRequest::CheckAgain => Ok((RetryAction::CheckAgain, None)),
            _ => Err(unavailable(format!(
                "{label} wasn't started: its check found the ticket not ready. Retrying it only \
                 checks it again (`conductor queue retry {label}`); edit or comment on the ticket \
                 to answer its questions, or run `conductor queue approve {label}` to start it \
                 anyway"
            ))),
        };
    }
    match request {
        RetryRequest::CloseAsFixed if already_fixed => Ok((RetryAction::CloseAsFixed, None)),
        RetryRequest::CloseAsFixed => Err(unavailable(format!(
            "{label}'s run didn't find it already fixed, so there is nothing to close it as"
        ))),
        RetryRequest::CheckAgain => Err(unavailable(format!(
            "{label} wasn't held by its check, so there is nothing to check again"
        ))),
        RetryRequest::Default if in_merge => Ok((RetryAction::MergeAgain, None)),
        RetryRequest::Default => Ok((RetryAction::StartOver, None)),
        RetryRequest::MergeAgain if in_merge => Ok((RetryAction::MergeAgain, None)),
        RetryRequest::MergeAgain => Err(unavailable(format!(
            "{label} didn't fail in its merge, so there is no merge to run again"
        ))),
        RetryRequest::FixFromNote if !in_merge => Err(unavailable(format!(
            "{label} didn't fail in its merge, so there is no gate note to fix from"
        ))),
        RetryRequest::FixFromNote => match rejected_gate_note(conn, item)? {
            Some(_) => Ok((RetryAction::FixFromNote, None)),
            None => Err(unavailable(format!(
                "{label}: the rejection has no note to fix from"
            ))),
        },
        RetryRequest::StartOver if !in_merge => Ok((RetryAction::StartOver, None)),
        RetryRequest::StartOver => Err(unavailable(format!(
            "{label} failed in {}, and a retry runs only its merge again",
            failed_workflow(item)
        ))),
        RetryRequest::Resume(_) if in_merge => Err(unavailable(format!(
            "{label} failed in {}, which reruns from the start; only a ticket run \
             can resume from a step",
            failed_workflow(item)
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

/// Apply `action` to `item`: the state it goes to and the runs it forgets. `step` is what a
/// resume resumes from.
fn apply_action(item: &mut QueueItem, action: RetryAction, step: Option<&str>) {
    // Only the retry that asks for it fixes from a note.
    item.fix_from_note = None;
    match action {
        RetryAction::MergeAgain => {
            item.state = QueueState::Approved;
            item.merge_run_id = None;
        }
        RetryAction::FixFromNote => {
            // The run whose tree holds the gate, read before the merge run is forgotten.
            item.fix_from_note = gate_tree_run(item).map(|run_id| super::FixFromNote {
                run_id: run_id.to_string(),
            });
            item.state = QueueState::Approved;
            item.merge_run_id = None;
        }
        RetryAction::StartOver => {
            item.state = QueueState::Pending;
            item.workflow_run_id = None;
            item.resume_from_step = None;
            item.already_fixed = None;
        }
        RetryAction::Resume => {
            item.state = QueueState::Ready;
            item.resume_from_step = step.map(str::to_string);
            item.already_fixed = None;
        }
        // `already_fixed` stays: it is the closed item's record of why.
        RetryAction::CloseAsFixed => item.state = QueueState::Closed,
        RetryAction::CheckAgain => {
            item.state = QueueState::Pending;
            if let Some(check) = &mut item.check {
                check.state = CheckState::Due;
                check.run_id = None;
                check.note = None;
            }
        }
    }
    clear_park(item);
}

/// Whether `item` is still the parked one that was read as `seen`. `updated_at` also tells apart
/// an item that was retried and failed again.
pub(super) fn still_parked(item: &QueueItem, seen: &QueueItem) -> bool {
    matches!(item.state, QueueState::Parked | QueueState::Failed)
        && item.updated_at == seen.updated_at
}

/// Do the retry `action` (from [`choose_action`]) on `item` as it was read.
fn retry_chosen(
    conn: &Connection,
    item: &QueueItem,
    action: RetryAction,
    step: Option<String>,
    closer: &dyn IssueCloser,
) -> Result<RetryOutcome> {
    let issue_closed = if action == RetryAction::CloseAsFixed {
        close_issue(conn, item, closer)?
    } else {
        false
    };
    let unparked = unparked_labels(conn, item)?;
    // Forgotten first: a verdict that still matched would only hold the ticket again.
    if action == RetryAction::CheckAgain {
        super::check::delete_verdict(conn, &item.ticket_id)?;
    }
    // Of two retries, or a retry and the runner, only the first takes effect.
    Stores::on(conn)?.update_view(conn, &item.id, Utc::now(), |now| {
        if !still_parked(now, item) {
            let closed = if issue_closed {
                " Its issue was closed on GitHub, but the item wasn't; remove it with \
                 `conductor queue remove` if it is done."
            } else {
                ""
            };
            return Err(refusal(
                RetryRefusalReason::Changed,
                format!(
                    "{} changed while it was being retried; check the queue again.{closed}",
                    item.label()
                ),
            ));
        }
        apply_action(now, action, step.as_deref());
        Ok(())
    })?;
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
        issue_closed,
        after: None,
        after_done: false,
    })
}

/// The labels of the items parked behind `item`, which go back to `pending` when it is retried.
pub(super) fn unparked_labels(conn: &Connection, item: &QueueItem) -> Result<Vec<String>> {
    Ok(list_live_items(conn)?
        .iter()
        .filter(|i| {
            i.state == QueueState::Parked && i.parked_on.as_deref() == Some(item.id.as_str())
        })
        .map(QueueItem::label)
        .collect())
}

/// Retry `item` as it was read. Refused when it changed since.
///
/// [`RetryAction::CloseAsFixed`] closes the GitHub issue first, so a failed close writes
/// nothing; the item is then closed by the same guarded write as any retry.
pub(super) fn retry_loaded(
    conn: &Connection,
    item: &QueueItem,
    request: &RetryRequest,
    closer: &dyn IssueCloser,
) -> Result<RetryOutcome> {
    check_failed(conn, item)?;
    let (action, step) = choose_action(conn, item, request)?;
    retry_chosen(conn, item, action, step, closer)
}

/// Close the item's GitHub issue as completed, with a comment linking the evidence. True when
/// it closed one; false for a ticket of another tracker, which a person closes there.
pub(super) fn close_issue(
    conn: &Connection,
    item: &QueueItem,
    closer: &dyn IssueCloser,
) -> Result<bool> {
    if ticket_source_type(conn, item)?.as_deref() != Some("github") {
        return Ok(false);
    }
    let found = item.already_fixed.as_ref().ok_or_else(|| {
        unavailable(format!(
            "{}'s run didn't find it already fixed, so there is nothing to close it as",
            item.label()
        ))
    })?;
    let remote = repo_remote(conn, item)?;
    closer
        .close_issue(
            &remote,
            &item.ticket_source_id,
            &found.close_comment(&item.ticket_url),
        )
        .map_err(|e| {
            ConductorError::TicketSync(format!(
                "closing {}'s issue failed, so the item is unchanged: {e}",
                item.label()
            ))
        })?;
    Ok(true)
}
