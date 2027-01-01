//! Retrying a failed queue item (#3497, #3848): what a retry can do ([`retry_plan`]), what it is
//! refused for, and what it changes of an item. Doing one is in [`super::change`].
//!
//! An item whose run found its ticket already fixed (#3891) is retried the same way: closing it
//! as fixed ([`RetryAction::CloseAsFixed`], which closes the GitHub issue through an
//! [`IssueCloser`] and makes the item `closed`) or starting it over.
//!
//! An item that can't be retried is refused with a [`RetryRefusal`], and nothing is written.
//!
//! An item its check held as not ready (#3872) is retried by checking it again
//! ([`RetryAction::CheckAgain`]): its stored verdict is forgotten and the runner runs the check
//! once more. (`queue approve` starts it anyway instead.) `queue recheck` ([`super::recheck`]) does
//! the same, also to a ticket that passed.
//!
//! An item whose merge stopped at a `human_review` gate a person rejected with a note (#4251) can
//! be retried by fixing the PR from that note ([`RetryAction::FixFromNote`]): the merge runs
//! again with the gate's prompt and the note as inputs, and fixes the PR before its checks. The
//! note is read from the gate step ([`rejected_gate_note`]), so it is stored nowhere new.
//!
//! A retry without options (#4450) resumes a failed ticket run from the step [`retry_plan`]
//! recommends, keeping its finished steps; a run paused at a step boundary (the cost cap) goes on
//! where it paused, with no step (#4561). It is refused with the reason and the `--start-over`
//! command when the run can't be resumed. Starting over is asked for
//! ([`RetryRequest::StartOver`]). An item that failed in its merge runs its merge again, one held
//! as not ready is checked again and one found already fixed starts over, as before.
//!
//! An item parked in its ticket run whose own run completed after the park (#4524), for example
//! after `workflow resume` outside the queue, with its PR open, is taken on from that run's result
//! ([`RetryAction::UseFinishedRun`], the default then): the item goes back to `running` on the
//! completed run, and the runner reads the run's result at its next poll as if the run had ended
//! while the item was running. An approved or accepted review goes on to preparing the merge, any
//! other parks it again. No new run starts. The runner finds such a run and notes it with the PR
//! ([`super::runkon::item::FinishedRun`]), so reading the options asks GitHub nothing; the item
//! stays parked until someone retries it.
//!
//! An item whose merge run ended between the fix after a failed verification and its push (#4766)
//! is retried with the same merge again: when the worktree is still exactly the fix that run
//! recorded, on top of the PR head, the merge again continues it (builds, tests, pushes and
//! reviews it before the checks), and its description says so and names the commits
//! ([`super::interrupted_fix`]). A branch ahead of the PR in any other way is refused as before;
//! then the plan carries a [`HandStep`] (push the commits, or drop them) that `queue show`
//! recommends before the retry, which can't pass until it is done.
//!
//! A retry can also wait for another item to merge first
//! ([`retry_item_after`](super::retry_item_after), #3877): the rules are in [`super::after`]. A
//! retry ends a being-fixed mark.

use std::collections::{HashMap, HashSet};

use rusqlite::{named_params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use super::check;
use super::interrupted_fix::{
    fix_state, named_commits, FixState, InterruptedFix, LocalCommit, HEAD_NOT_PUSHED,
};
use super::ops::RetryMade;
use super::parking::{park_kind, ParkKind};
use super::runkon::mapping::runkon_option;
use super::{clear_park, get_item, list_live_items, ParkedFrom, QueueItem, QueueState};
use crate::error::{ConductorError, Result};
use crate::github::parse_github_remote;
use crate::notify::repo_hooks::shell_quote;
use crate::pipeline::accepted_tests::short;
pub use crate::refusals::{RetryRefusal, RetryRefusalReason};
use crate::workflow::{WaitingOn, WorkflowRunStatus, WorkflowStepStatus, ROOTS_TREE_CTE};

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
    /// Take the item on from its own ticket run, which completed after the item was parked in
    /// it, with its PR open (#4524): the queue reads the run's result and, with an approved or
    /// accepted review, goes on to preparing the merge. Starts no new run.
    UseFinishedRun,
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
            RetryAction::UseFinishedRun => "use_finished_run",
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
            RetryAction::UseFinishedRun,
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
    /// The step `resume` resumes the run from. `null` for a resume of a run paused at a step
    /// boundary, which goes on where it paused (#4561), a paused child run included.
    pub from_step: Option<String>,
    /// What it does, in a sentence for a person.
    pub description: String,
    /// The `option` that `POST /api/queue/{item_id}/retry` takes for it. `null` for
    /// `close_as_fixed`, `fix_from_note` and `use_finished_run`, which have a route each.
    #[cfg_attr(feature = "openapi", schema(schema_with = sent_option_schema))]
    pub option: Option<runkon_queue::RetryOption>,
}

/// `option` refers to runkon's `RetryOption`, which the API's document has as `RunkonRetryOption`:
/// this module's has the plain name.
#[cfg(feature = "openapi")]
fn sent_option_schema() -> utoipa::openapi::schema::Schema {
    use utoipa::openapi::schema::{AnyOfBuilder, ObjectBuilder, Type};
    // `anyOf` with `null`, not `oneOf`: the shape of an optional field a client generator reads.
    let option = AnyOfBuilder::new()
        .item(utoipa::openapi::Ref::from_schema_name("RunkonRetryOption"))
        .item(ObjectBuilder::new().schema_type(Type::Null))
        .description(Some(
            "The `option` that `POST /api/queue/{item_id}/retry` takes for it. `null` for \
             `close_as_fixed`, `fix_from_note` and `use_finished_run`, which have a route each.",
        ));
    option.build().into()
}

impl RetryOption {
    /// `action`, whose [`option`](Self::option) [`retry_plan`] fills in.
    fn new(action: RetryAction, from_step: Option<String>, description: impl Into<String>) -> Self {
        RetryOption {
            action,
            from_step,
            description: description.into(),
            option: None,
        }
    }
}

/// What a retry of a failed item can do.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct RetryPlan {
    /// The recommended one first. Never empty.
    pub options: Vec<RetryOption>,
    /// What a person has to do by hand before the merge again can pass (#4766): its branch has
    /// commits the PR lacks that no retry may push. `queue show` puts it first. Not in the JSON:
    /// the options are the same as without it.
    #[serde(skip)]
    pub hand_step: Option<HandStep>,
}

/// A command a person runs by hand before a retry (#4766).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HandStep {
    pub command: String,
    /// What it does, in a sentence for a person.
    pub does: String,
}

impl RetryPlan {
    /// The plan of `options`, with no step by hand.
    fn new(options: Vec<RetryOption>) -> Self {
        RetryPlan {
            options,
            hand_step: None,
        }
    }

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
            // The default when it is offered (#4524).
            Some(RetryOption {
                action: RetryAction::UseFinishedRun,
                ..
            }) => String::new(),
            // A retry without options resumes a run that failed (#4450), so starting over is
            // asked for.
            Some(RetryOption {
                action: RetryAction::StartOver,
                ..
            }) => format!(" {START_OVER_FLAG}"),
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
    /// `conductor queue retry` without options (#4450): run the merge checks again for an item
    /// the merge lane parked (continuing a fix its last merge run committed and didn't push,
    /// #4766), check a not-ready one again, start over one whose run found it
    /// already fixed, and resume any other failed run from the recommended step. A run that
    /// can't be resumed is refused with the reason and `--start-over`.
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
    /// Take the item on from its own ticket run, which completed after it was parked (#4524).
    UseFinishedRun,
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
            (Some(RetryAction::UseFinishedRun), None) => Ok(RetryRequest::UseFinishedRun),
            (Some(other), Some(_)) => Err(format!(
                "from_step applies only to the action resume, not to {}",
                other.as_str()
            )),
        }
    }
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

pub(super) fn refusal(reason: RetryRefusalReason, message: String) -> ConductorError {
    ConductorError::QueueRetryRefused(Box::new(RetryRefusal { reason, message }))
}

/// The flag that asks a retry to start over (#4450).
pub(super) const START_OVER_FLAG: &str = "--start-over";

/// The command that starts `label` over: the one text the hints and `queue status` share.
pub(super) fn start_over_command(label: &str) -> String {
    format!("conductor queue retry {label} {START_OVER_FLAG}")
}

/// The command that starts `label` over, for a refused resume (#4450).
pub(super) fn start_over_hint(label: &str) -> String {
    format!("start it over with `{}`", start_over_command(label))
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
    /// The item in `after` is done already: the runner applies the retry at its next poll.
    pub after_done: bool,
    /// The retry resumes a run that still goes on (#4501): a run of its tree hasn't ended and a
    /// live engine holds it. The item is back to `running` on it, and nothing new is started. An
    /// ended run never counts, whatever its lease (#4570).
    pub run_was_live: bool,
    /// The turn limit given to the step the run resumes from (`--max-turns`, #4089), for that step
    /// of that run only.
    pub max_turns: Option<u32>,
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
            (RetryAction::Resume, Some(step)) => match self.max_turns {
                Some(n) => format!(
                    "its run resumes from step {step}, with a limit of {n} turns for that step"
                ),
                None => format!("its run resumes from step {step}"),
            },
            (RetryAction::Resume, None) => "its run resumes".to_string(),
            (RetryAction::StartOver, _) => {
                "it starts a new run once its blockers are done".to_string()
            }
            (RetryAction::CloseAsFixed, _) => unreachable!("handled above"),
            (RetryAction::CheckAgain, _) => {
                "its ticket is checked again before it starts".to_string()
            }
            (RetryAction::UseFinishedRun, _) => {
                let run = match self.item.workflow_run_id.as_deref() {
                    Some(run) => format!("its run {run}"),
                    None => "its run".to_string(),
                };
                format!(
                    "the queue takes on {run}, which completed, and reads its result: with an \
                     approved or accepted review it goes on to preparing the merge. No new run \
                     starts"
                )
            }
        };
        let label = self.item.label();
        if self.run_was_live && self.after.is_none() {
            let run = match self.item.workflow_run_id.as_deref() {
                Some(run) => format!("its run {run}"),
                None => "its run".to_string(),
            };
            let follow_up = self.follow_up(runner_running, " once it merges", Some("it"));
            return format!(
                "Retrying {label}: {run} was still going, so {label} goes back to running on it \
                 and nothing new is started.{follow_up}"
            );
        }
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
            return format!(
                "Retrying {label} at the queue runner's next poll, since {after} is done \
                 already: {what}.{base_sync}{follow_up}"
            );
        }
        format!(
            "{label} is pending and waits for {after} to merge, then {what}.{base_sync} If \
             {after} fails or leaves the queue, {label} is failed again.{follow_up}"
        )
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
        if let Some(what) = picks_up {
            out.push_str(&picked_up(what, runner_running));
        }
        out
    }
}

/// The sentence, with a leading space, that says when the runner picks `what` up, or that there is
/// no runner.
pub(super) fn picked_up(what: &str, runner_running: bool) -> String {
    if runner_running {
        format!(" The queue runner picks {what} up at its next poll.")
    } else {
        " The queue runner isn't running; start it on the Mac with `conductor queue run`."
            .to_string()
    }
}

/// The lane that parked the item; a row from before lanes were recorded counts as its run's.
fn lane(item: &QueueItem) -> ParkedFrom {
    item.parked_from.unwrap_or(ParkedFrom::Run)
}

/// What a retry of `item` can do, or `None` unless the item failed or its run found it already
/// fixed. Only reads.
pub fn retry_plan(conn: &Connection, item: &QueueItem) -> Result<Option<RetryPlan>> {
    Ok(retry_plans(conn, &[item], None)?.remove(&item.id).flatten())
}

/// [`retry_plan`] of each of `items`, read in a fixed number of queries however many items there
/// are: item ID → plan.
pub(super) fn retry_plans(
    conn: &Connection,
    items: &[&QueueItem],
    runs: Option<&HashMap<String, crate::workflow::ConductorWorkflowRun>>,
) -> Result<HashMap<String, Option<RetryPlan>>> {
    let mut facts = retry_facts(conn, items, runs)?;
    Ok(items
        .iter()
        .map(|item| {
            let facts = facts.remove(&item.id).unwrap_or_default();
            (item.id.clone(), options_of(item, plan_of(item, &facts)))
        })
        .collect())
}

/// `plan` with each option's runkon option.
fn options_of(item: &QueueItem, mut plan: Option<RetryPlan>) -> Option<RetryPlan> {
    let run = item.workflow_run_id.as_deref();
    for o in plan.iter_mut().flat_map(|plan| &mut plan.options) {
        o.option = match o.action {
            RetryAction::CloseAsFixed | RetryAction::FixFromNote | RetryAction::UseFinishedRun => {
                None
            }
            action => Some(runkon_option(action, o.from_step.as_deref(), run)),
        };
    }
    plan
}

/// What [`plan_of`] reads about an item besides the item itself.
#[derive(Debug, Clone, Default)]
struct RetryFacts {
    /// Its ticket's source, for an item found already fixed: `None` when the ticket row is gone.
    ticket_source_type: Option<String>,
    /// Whether the merge lane parked it for a rejection at [`NOTE_GATE`] with a note.
    gate_note: bool,
    /// Where a resume of its run goes on from ([`resume_step`]).
    resume_step: Option<ResumePoint>,
    /// Whether its recorded worktree is still in the database.
    has_worktree: bool,
    /// Whether [`finished_run_offered`] offers its finished run.
    finished_run: bool,
    /// For an item the merge lane parked: what a merge again finds of local commits the PR lacks
    /// (#4766).
    merge_fix: Option<MergeFix>,
}

/// What a merge again of a merge-lane item finds of local commits the PR lacks (#4766).
#[derive(Debug, Clone)]
enum MergeFix {
    /// The fix its last merge run committed and didn't push, which the merge again continues.
    Continue {
        fix: InterruptedFix,
        commits: Vec<LocalCommit>,
    },
    /// Commits a merge again would refuse until a person pushes or drops them: a recorded fix
    /// that can't be continued (`fix` and `reason`), or the last merge refused a branch that isn't
    /// the PR head ([`HEAD_NOT_PUSHED`]).
    Refused {
        fix: Option<(InterruptedFix, String)>,
        commits: Vec<LocalCommit>,
        worktree: WorktreeAt,
    },
}

/// Where an item's worktree is, for a step by hand.
#[derive(Debug, Clone)]
struct WorktreeAt {
    path: String,
    branch: String,
}

/// The [`RetryFacts`] of each of `items` that has a plan, by item ID, in a fixed number of
/// queries.
fn retry_facts(
    conn: &Connection,
    items: &[&QueueItem],
    runs: Option<&HashMap<String, crate::workflow::ConductorWorkflowRun>>,
) -> Result<HashMap<String, RetryFacts>> {
    let mut tickets = Vec::new();
    let mut notes = Vec::new();
    let mut run_lane = Vec::new();
    let mut resumes = Vec::new();
    for item in items {
        match park_kind(item) {
            Some(ParkKind::Failed | ParkKind::BeingFixed | ParkKind::TransientRetry) => {
                if lane(item) == ParkedFrom::Merge {
                    if let Some(run_id) = note_tree_run(item) {
                        notes.push(run_id);
                    }
                } else {
                    run_lane.push(*item);
                    if item.state == QueueState::Parked {
                        resumes.push(*item);
                    }
                }
            }
            Some(ParkKind::AlreadyFixed) => tickets.push(item.ticket_id.as_str()),
            _ => {}
        }
    }
    let source_types = ticket_source_types(conn, &tickets)?;
    let gate_notes = gate_notes_in(conn, &notes)?;
    let merge_fixes = merge_fixes(conn, items)?;
    let worktrees = existing_worktrees(
        conn,
        &run_lane
            .iter()
            .filter_map(|item| item.worktree_id.as_deref())
            .collect::<Vec<_>>(),
    )?;
    let mut resume = resume_steps_with(conn, &resumes, &worktrees, runs)?;
    let now = chrono::Utc::now();
    let candidates: Vec<(&str, &str)> = run_lane
        .iter()
        .filter_map(|item| Some((item.id.as_str(), finished_run_candidate(item, now)?)))
        .collect();
    let read;
    let candidate_runs = match runs {
        Some(runs) if candidates.iter().all(|(_, run)| runs.contains_key(*run)) => runs,
        _ => {
            read = crate::workflow::get_workflow_runs_unenriched(
                conn,
                &candidates.iter().map(|(_, run)| *run).collect::<Vec<_>>(),
            )?;
            &read
        }
    };
    let finished: HashSet<&str> = candidates
        .iter()
        .filter(|(_, run)| {
            candidate_runs
                .get(*run)
                .is_some_and(|r| r.status == WorkflowRunStatus::Completed)
        })
        .map(|(item, _)| *item)
        .collect();
    Ok(items
        .iter()
        .map(|item| {
            let facts = RetryFacts {
                ticket_source_type: source_types.get(&item.ticket_id).cloned(),
                gate_note: note_tree_run(item).is_some_and(|run| gate_notes.contains_key(run)),
                resume_step: resume.remove(&item.id).flatten(),
                has_worktree: item
                    .worktree_id
                    .as_deref()
                    .is_some_and(|id| worktrees.contains(id)),
                finished_run: finished.contains(item.id.as_str()),
                merge_fix: merge_fixes.get(&item.id).cloned(),
            };
            (item.id.clone(), facts)
        })
        .collect())
}

/// The plan of `item`, given what [`retry_facts`] read of it.
fn plan_of(item: &QueueItem, facts: &RetryFacts) -> Option<RetryPlan> {
    match park_kind(item) {
        // A retry of an item being fixed ends the mark (#3877). One the runner retries itself
        // (#4265) runs its merge again at once.
        Some(ParkKind::Failed | ParkKind::BeingFixed | ParkKind::TransientRetry) => {}
        Some(ParkKind::AlreadyFixed) => return Some(already_fixed_plan(facts)),
        // A settling item (#4220) is checked again at once, as a not-ready one.
        Some(ParkKind::NotReady | ParkKind::Settling) => {
            return Some(RetryPlan::new(vec![RetryOption::new(
                RetryAction::CheckAgain,
                None,
                "Checks the ticket again, even if it didn't change. Editing or commenting on the \
                 ticket checks it again too, and `conductor queue approve` starts it anyway.",
            )]))
        }
        _ => return None,
    }
    if lane(item) == ParkedFrom::Merge {
        let mut options = Vec::new();
        if facts.gate_note {
            options.push(RetryOption::new(
                RetryAction::FixFromNote,
                None,
                "Has an agent make the change the person's note at the gate asks for, then \
                 builds, tests, pushes and reviews it, runs the merge checks again and asks at \
                 the gate again if needed.",
            ));
        }
        let (again, hand_step) = merge_again_of(facts.merge_fix.as_ref());
        options.push(RetryOption::new(RetryAction::MergeAgain, None, again));
        return Some(RetryPlan { options, hand_step });
    }
    let mut options = Vec::new();
    // A run that completed after the park is taken on first (#4524).
    if facts.finished_run {
        options.push(RetryOption::new(
            RetryAction::UseFinishedRun,
            None,
            "Takes on its run, which completed after the item was parked: reads its result and, \
             with an approved or accepted review, goes on to preparing the merge. Starts no new \
             run.",
        ));
    }
    if item.state == QueueState::Parked {
        match &facts.resume_step {
            Some(ResumePoint::Step(step)) => {
                let what =
                    format!("Resumes the run from step {step}. Earlier finished steps are kept.");
                options.push(RetryOption::new(
                    RetryAction::Resume,
                    Some(step.clone()),
                    what,
                ));
            }
            // A paused run goes on where it paused, with no step (#4561).
            Some(ResumePoint::Paused { after }) => {
                let what = match after {
                    Some(step) => format!("Goes on where it paused, after step {step}."),
                    None => "Goes on where it paused.".to_string(),
                };
                options.push(RetryOption::new(RetryAction::Resume, None, what));
            }
            None => {}
        }
    }
    options.push(RetryOption::new(
        RetryAction::StartOver,
        None,
        if facts.has_worktree {
            "Starts the ticket over with a new run in the same worktree."
        } else {
            "Starts the ticket over with a new run."
        },
    ));
    Some(RetryPlan::new(options))
}

/// The description of a merge again, and the step a person takes by hand first when the merge
/// checks would refuse (#4766).
fn merge_again_of(found: Option<&MergeFix>) -> (String, Option<HandStep>) {
    match found {
        None => (
            "Runs the merge checks again and merges the PR if they pass.".to_string(),
            None,
        ),
        Some(MergeFix::Continue { fix, commits }) => (
            format!(
                "Continues the fix that run {} committed and didn't push: builds and tests its \
                 unpushed commits {}, pushes them, reviews them, runs the merge checks again and \
                 merges the PR if they pass.",
                fix.run_id,
                named_commits(commits)
            ),
            None,
        ),
        Some(MergeFix::Refused {
            fix,
            commits,
            worktree,
        }) => {
            let why = match fix {
                Some((fix, reason)) => format!(
                    "the fix that run {} committed can't be continued ({reason}), and the local \
                     branch has commits the PR lacks: {}",
                    fix.run_id,
                    named_commits(commits)
                ),
                None if commits.is_empty() => {
                    "the local branch has commits the PR lacks, which the last refusal names"
                        .to_string()
                }
                None => format!(
                    "the local branch has commits the PR lacks: {}",
                    named_commits(commits)
                ),
            };
            let to_drop = match fix {
                Some((fix, _)) => format!(
                    "`git -C {} {RESET_ARGS} {}`",
                    shell_quote(&worktree.path),
                    short(&fix.head_sha)
                ),
                None => "a reset of the worktree to the PR head".to_string(),
            };
            (
                format!(
                    "Runs the merge checks again, which refuse until the local branch is the PR \
                     head: {why}. Push them or drop them by hand first, then this merges the PR \
                     if the checks pass."
                ),
                Some(HandStep {
                    command: format!(
                        "git -C {} {PUSH_ARGS}{}",
                        shell_quote(&worktree.path),
                        shell_quote(&worktree.branch)
                    ),
                    does: format!(
                        "Pushes the local commits the PR lacks, so the merge checks can pass; \
                         then retry. To drop them instead: {to_drop}."
                    ),
                }),
            )
        }
    }
}

/// The arguments of the push and the reset this module advises for a branch that isn't the PR
/// head. `pr-ready-rules.py` advises the same in its refusal; `advice_agrees_with_the_refusal`
/// keeps the two alike.
const PUSH_ARGS: &str = "push origin HEAD:";
const RESET_ARGS: &str = "reset --hard";

/// [`MergeFix`] of each of `items` the merge lane parked that has one, by item ID. Git runs only
/// for an item whose last merge run recorded a fix it didn't push, or whose park reason is the
/// refusal of a branch that isn't the PR head.
fn merge_fixes(conn: &Connection, items: &[&QueueItem]) -> Result<HashMap<String, MergeFix>> {
    let merge_lane: Vec<&QueueItem> = items
        .iter()
        .copied()
        .filter(|&item| {
            lane(item) == ParkedFrom::Merge
                && matches!(
                    park_kind(item),
                    Some(ParkKind::Failed | ParkKind::BeingFixed | ParkKind::TransientRetry)
                )
        })
        .collect();
    if merge_lane.is_empty() {
        return Ok(HashMap::new());
    }
    let roots: Vec<&str> = merge_lane
        .iter()
        .copied()
        .filter_map(gate_tree_run)
        .collect();
    let fixes = super::interrupted_fix::recorded_fixes(conn, &roots)?;
    fn head_not_pushed(item: &QueueItem) -> bool {
        item.parked_reason
            .as_deref()
            .is_some_and(|r| r.contains(HEAD_NOT_PUSHED))
    }
    let asks: Vec<&QueueItem> = merge_lane
        .into_iter()
        .filter(|&item| {
            gate_tree_run(item).is_some_and(|run| fixes.contains_key(run)) || head_not_pushed(item)
        })
        .collect();
    let worktrees = worktree_places(
        conn,
        &asks
            .iter()
            .filter_map(|item| item.worktree_id.as_deref())
            .collect::<Vec<_>>(),
    )?;
    let mut out = HashMap::new();
    for item in asks {
        let Some(worktree) = item.worktree_id.as_deref().and_then(|id| worktrees.get(id)) else {
            continue;
        };
        let path = std::path::Path::new(&worktree.path);
        let fix = gate_tree_run(item).and_then(|run| fixes.get(run));
        let found = match fix.and_then(|fix| Some((fix, fix_state(path, fix)?))) {
            Some((fix, FixState::Continuable { commits })) => Some(MergeFix::Continue {
                fix: fix.clone(),
                commits,
            }),
            Some((fix, FixState::NotContinuable { reason, commits })) => Some(MergeFix::Refused {
                fix: Some((fix.clone(), reason)),
                commits,
                worktree: worktree.clone(),
            }),
            // Pushed or dropped by hand since, as far as the worktree saw: a plain merge again.
            None if !head_not_pushed(item)
                || super::interrupted_fix::branch_matches_origin(path, &worktree.branch) =>
            {
                None
            }
            None => Some(MergeFix::Refused {
                fix: None,
                commits: Vec::new(),
                worktree: worktree.clone(),
            }),
        };
        if let Some(found) = found {
            out.insert(item.id.clone(), found);
        }
    }
    Ok(out)
}

/// The path and branch of each of the worktrees `ids` still in the database, in one query.
fn worktree_places(conn: &Connection, ids: &[&str]) -> Result<HashMap<String, WorktreeAt>> {
    let rows: Vec<(String, WorktreeAt)> = crate::db::query_by_ids(
        conn,
        "SELECT id, path, branch FROM worktrees WHERE id IN (SELECT value FROM json_each(:ids))",
        ids,
        |r| {
            Ok((
                r.get(0)?,
                WorktreeAt {
                    path: r.get(1)?,
                    branch: r.get(2)?,
                },
            ))
        },
    )?;
    Ok(rows.into_iter().collect())
}

/// Whether `item` is parked as failed (or being fixed) in its own ticket run, not a hand-off's,
/// the merge lane's or a dependency's (#4524). The one rule both the runner, which looks for a
/// completed run, and [`finished_run_offered`] build on.
pub(crate) fn parked_in_own_run(item: &QueueItem, now: chrono::DateTime<chrono::Utc>) -> bool {
    item.state == QueueState::Parked
        && lane(item) == ParkedFrom::Run
        && matches!(
            super::parking::park_kind_at(item, now),
            Some(ParkKind::Failed | ParkKind::BeingFixed)
        )
}

/// The run [`finished_run_offered`] checks for `item`, before reading it: the runner found it
/// completed, and it is still the item's recorded run.
fn finished_run_candidate(item: &QueueItem, now: chrono::DateTime<chrono::Utc>) -> Option<&str> {
    if !parked_in_own_run(item, now) {
        return None;
    }
    let run_id = item.finished_run.as_ref()?.run_id.as_str();
    // The runner notes only a run of the `run` phase, so a hand-off's run is never one.
    (item.workflow_run_id.as_deref() == Some(run_id)).then_some(run_id)
}

/// The run [`RetryAction::UseFinishedRun`] takes `item` on from (#4524), when it applies: the item
/// is parked as failed in its ticket run, the runner found its own run completed after the park
/// with its PR open ([`QueueItem::finished_run`]), and that run is still the item's recorded run
/// and still completed. Only reads, and asks GitHub nothing.
pub(super) fn finished_run_offered(conn: &Connection, item: &QueueItem) -> Result<Option<String>> {
    let Some(run_id) = finished_run_candidate(item, chrono::Utc::now()) else {
        return Ok(None);
    };
    let completed = crate::workflow::get_workflow_run(conn, run_id)?
        .is_some_and(|run| run.status == WorkflowRunStatus::Completed);
    Ok(completed.then(|| run_id.to_string()))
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

/// The run whose tree holds the `human_review` gate a person rejected in `item`'s last merge
/// run, when the merge lane parked it for that rejection.
fn note_tree_run(item: &QueueItem) -> Option<&str> {
    if lane(item) != ParkedFrom::Merge
        || !item
            .parked_reason
            .as_deref()
            .is_some_and(|r| r.contains(&format!("rejected at {NOTE_GATE}")))
    {
        return None;
    }
    // The gate is in `prepare-merge`; a repo without it has it under `verify-and-merge`.
    gate_tree_run(item)
}

/// The note of the `human_review` gate a person rejected in `item`'s last merge run, when the
/// merge lane parked it for that rejection and the note isn't blank. Only reads.
pub fn rejected_gate_note(conn: &Connection, item: &QueueItem) -> Result<Option<GateNote>> {
    let Some(run_id) = note_tree_run(item) else {
        return Ok(None);
    };
    gate_note_in(conn, run_id)
}

/// The newest `human_review` gate a person rejected with a note that isn't blank, in the run
/// tree of `run_id`. `None` when there is none, or the run is gone.
pub fn gate_note_in(conn: &Connection, run_id: &str) -> Result<Option<GateNote>> {
    Ok(gate_notes_in(conn, &[run_id])?.remove(run_id))
}

/// [`gate_note_in`] for the trees of many runs, in one query: run ID → its note. A run with
/// none is absent.
fn gate_notes_in(conn: &Connection, run_ids: &[&str]) -> Result<HashMap<String, GateNote>> {
    let roots = crate::db::unique_ids(run_ids.iter().copied());
    if roots.is_empty() {
        return Ok(HashMap::new());
    }
    let roots = crate::db::json_ids(&roots)?;
    // Each tree keeps its root. The steps are looked up by run, the tree's runs first (`CROSS
    // JOIN` keeps that order), not by status, name or gate type (#4339).
    let rows: Vec<(String, Option<String>, Option<String>)> = crate::db::query_collect(
        conn,
        &format!(
            "{ROOTS_TREE_CTE}
         SELECT t.root, s.gate_prompt, s.gate_feedback FROM tree t
         CROSS JOIN workflow_run_steps s
         WHERE s.workflow_run_id = t.id \
           AND +s.step_name = :gate AND +s.gate_type = :gate AND +s.status = 'failed' \
           AND s.gate_approved_by IS NOT NULL \
         ORDER BY datetime(s.started_at) DESC, s.position DESC, s.id DESC"
        ),
        named_params! { ":roots": roots, ":gate": NOTE_GATE },
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    let mut newest: HashMap<String, (Option<String>, Option<String>)> = HashMap::new();
    for (root, prompt, note) in rows {
        // The newest gate of each tree decides.
        newest.entry(root).or_insert((prompt, note));
    }
    // An empty or blank note is no note, as `record-gate-answer.sh` has it.
    Ok(newest
        .into_iter()
        .filter_map(|(run_id, (prompt, note))| {
            let note = note.filter(|n| !n.trim().is_empty())?;
            let gate = GateNote {
                run_id: run_id.clone(),
                prompt: prompt.unwrap_or_default(),
                note,
            };
            Some((run_id, gate))
        })
        .collect())
}

/// The options for an item whose run found its ticket already fixed (#3891): close it, or start
/// it over for a person who disagrees. Its run completed, so there is nothing to resume.
fn already_fixed_plan(facts: &RetryFacts) -> RetryPlan {
    let close = if facts.ticket_source_type.as_deref() == Some("github") {
        "Closes the issue as completed with a link to the evidence, and finishes the item; the \
         items waiting on it become ready."
    } else {
        "Finishes the item; close the ticket in its tracker yourself. The items waiting on it \
         become ready."
    };
    RetryPlan::new(vec![
        RetryOption::new(RetryAction::CloseAsFixed, None, close),
        RetryOption::new(
            RetryAction::StartOver,
            None,
            "Starts the ticket over with a new run, for when it isn't fixed.",
        ),
    ])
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

/// The source of each of the tickets `ids`, in one query: ticket ID → source. A ticket whose
/// row is gone is absent.
pub(super) fn ticket_source_types(
    conn: &Connection,
    ids: &[&str],
) -> Result<HashMap<String, String>> {
    let rows: Vec<(String, String)> = crate::db::query_by_ids(
        conn,
        "SELECT id, source_type FROM tickets WHERE id IN (SELECT value FROM json_each(:ids))",
        ids,
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    Ok(rows.into_iter().collect())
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

/// Where a resume of an item's run goes on from (#4561).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ResumePoint {
    /// From this step of the item's own run, which runs again.
    Step(String),
    /// Where the run tree paused at a step boundary (the cost cap, or any pause), with no step:
    /// the root resumes, and a paused child run is resumed in place. `after` is the last step
    /// the run that paused finished, `None` when it finished none.
    Paused { after: Option<String> },
}

impl ResumePoint {
    /// The step a resume names: `None` for a paused run, which goes on where it paused.
    pub(crate) fn into_step(self) -> Option<String> {
        match self {
            ResumePoint::Step(step) => Some(step),
            ResumePoint::Paused { .. } => None,
        }
    }
}

/// Where a resume of the item's run goes on from: where it paused, for a run paused at a step
/// boundary (#4561); else the step it failed at, or the newest unfinished one when the process
/// died before it could mark its step. `None` when the run can't be resumed.
///
/// A step is always one of the item's own run, because a resume takes no other: for a failure
/// in a child run it is the `workflow:<name>` step that called it. A run paused in a child goes
/// on without a step, so that the paused child is resumed in place, not ended for a fresh one.
pub(super) fn resume_step(conn: &Connection, item: &QueueItem) -> Result<Option<ResumePoint>> {
    let worktrees = existing_worktrees(
        conn,
        &item.worktree_id.as_deref().into_iter().collect::<Vec<_>>(),
    )?;
    Ok(resume_steps_with(conn, &[item], &worktrees, None)?
        .remove(&item.id)
        .flatten())
}

/// [`resume_step`] of each of `items`, whose existing worktrees are `worktrees`, in a fixed
/// number of queries: item ID → where it resumes.
fn resume_steps_with(
    conn: &Connection,
    items: &[&QueueItem],
    worktrees: &HashSet<String>,
    known_runs: Option<&HashMap<String, crate::workflow::ConductorWorkflowRun>>,
) -> Result<HashMap<String, Option<ResumePoint>>> {
    let mut out: HashMap<String, Option<ResumePoint>> =
        items.iter().map(|item| (item.id.clone(), None)).collect();
    let run_ids: Vec<&str> = items
        .iter()
        .filter_map(|item| item.workflow_run_id.as_deref())
        .collect();
    if run_ids.is_empty() {
        return Ok(out);
    }
    // The runs the caller read already, with each of the items' own, or one read for them all.
    let read;
    let runs = match known_runs {
        Some(runs) => runs,
        None => {
            read = crate::workflow::get_workflow_runs_unenriched(conn, &run_ids)?;
            &read
        }
    };
    // The run of each item that a resume can take, as [`resumable_run`] checks it.
    let resumable: Vec<(&QueueItem, &crate::workflow::ConductorWorkflowRun)> = items
        .iter()
        .filter_map(|item| {
            let run = runs.get(item.workflow_run_id.as_deref()?)?;
            let resumes =
                crate::workflow::validate_resume_preconditions(&run.status, false, None).is_ok();
            let worktree = item
                .worktree_id
                .as_deref()
                .is_some_and(|id| worktrees.contains(id));
            (resumes && worktree).then_some((*item, run))
        })
        .collect();
    let of_runs: Vec<_> = resumable.iter().map(|(_, run)| *run).collect();
    let points = resume_points(conn, &of_runs)?;
    for (item, run) in resumable {
        out.insert(item.id.clone(), points.get(&run.id).cloned());
    }
    Ok(out)
}

/// Where a resume of each of `runs` goes on from, by run ID, in a fixed number of queries: the
/// one rule for a queue item's run and for a run outside the queue (#4637). It doesn't ask
/// whether the run can be resumed. A run with no step to name isn't in the map.
pub(crate) fn resume_points(
    conn: &Connection,
    runs: &[&crate::workflow::ConductorWorkflowRun],
) -> Result<HashMap<String, ResumePoint>> {
    let mut out = HashMap::new();
    let mut ids: Vec<String> = runs.iter().map(|run| run.id.clone()).collect();
    ids.sort_unstable();
    ids.dedup();
    let failed = crate::workflow::get_last_failed_steps(conn, &ids)?;
    // A run paused at a step boundary (the cost cap, #3999) goes on where it paused, with no
    // step (#4561): the step it paused before has no row yet, may be no step at all (an `if`),
    // or is in a child run, which a resume from the root's `workflow:<name>` step would end.
    // Asked first, so that a failed row of an earlier attempt doesn't win.
    let mut paused: Vec<(&str, &str)> = Vec::new();
    let mut rest: Vec<&str> = Vec::new();
    for run in runs {
        if let Some(at) = paused_at(run) {
            paused.push((run.id.as_str(), at));
        } else if let Some(step) = failed.get(&run.id) {
            let point = ResumePoint::Step(step.step_name.clone());
            out.insert(run.id.clone(), point);
        } else {
            rest.push(run.id.as_str());
        }
    }
    // The steps of the unfinished runs and of the runs that paused, in one read.
    let step_runs: Vec<&str> = rest
        .iter()
        .copied()
        .chain(paused.iter().map(|(_, at)| *at))
        .collect();
    let steps = crate::workflow::get_steps_for_runs(conn, &step_runs)?;
    for (run_id, at) in paused {
        // The last step the run that paused finished: the child's, for a pause in a child.
        let after = last_step_name(
            &steps,
            at,
            |s| s.status == WorkflowStepStatus::Completed,
            |s| &s.ended_at,
        );
        out.insert(run_id.to_string(), ResumePoint::Paused { after });
    }
    for run_id in rest {
        let step = last_step_name(
            &steps,
            run_id,
            |s| {
                !matches!(
                    s.status,
                    WorkflowStepStatus::Completed | WorkflowStepStatus::Skipped
                )
            },
            |s| &s.started_at,
        );
        if let Some(step) = step {
            out.insert(run_id.to_string(), ResumePoint::Step(step));
        }
    }
    Ok(out)
}

/// The name of the last step of `run_id` that `keep` accepts: the one with the latest `when`
/// time, the later position breaking a tie. The one rule that picks a run's last step.
fn last_step_name<'a, T: Ord>(
    steps: &'a std::collections::HashMap<String, Vec<crate::workflow::WorkflowRunStep>>,
    run_id: &str,
    keep: impl Fn(&crate::workflow::WorkflowRunStep) -> bool,
    when: impl Fn(&'a crate::workflow::WorkflowRunStep) -> T,
) -> Option<String> {
    steps
        .get(run_id)
        .into_iter()
        .flatten()
        .filter(|s| keep(s))
        .max_by(|a, b| (when(a), a.position).cmp(&(when(b), b.position)))
        .map(|s| s.step_name.clone())
}

/// The run where the tree of `run` paused, when it waits paused: `run` itself, or the
/// descendant whose pause took effect.
fn paused_at(run: &crate::workflow::ConductorWorkflowRun) -> Option<&str> {
    if run.status != WorkflowRunStatus::Waiting {
        return None;
    }
    match &run.waiting_on {
        Some(WaitingOn::Paused { run_id: at, .. }) if !at.is_empty() => Some(at.as_str()),
        _ => None,
    }
}

/// The item's recorded run, when the runner could resume it: the run exists, its status allows
/// a resume and the item's worktree is still recorded. Otherwise a refusal, because the runner
/// would only park the item again.
fn resumable_run<'a>(conn: &Connection, item: &'a QueueItem) -> Result<&'a str> {
    let label = item.label();
    let hint = start_over_hint(&label);
    let run_id = item
        .workflow_run_id
        .as_deref()
        .ok_or_else(|| unavailable(format!("{label} has no run to resume; {hint}")))?;
    let run = crate::workflow::get_workflow_run(conn, run_id)?
        .ok_or_else(|| unavailable(format!("{label}'s run {run_id} no longer exists; {hint}")))?;
    if crate::workflow::validate_resume_preconditions(&run.status, false, None).is_err() {
        return Err(unavailable(format!(
            "{label}'s run {run_id} is {} and can't be resumed; {hint}",
            run.status
        )));
    }
    if !has_worktree(conn, item)? {
        return Err(unavailable(format!(
            "{label} has no worktree to resume its run in; {hint}"
        )));
    }
    Ok(run_id)
}

/// Whether `run_id` is the ticket run a live item is on: the run that a retry of the item can
/// resume once it failed. False for a check, a `prepare-merge` and a merge run.
pub(crate) fn is_current_ticket_run(conn: &Connection, run_id: &str) -> Result<bool> {
    let run = Some(run_id);
    Ok(list_live_items(conn)?
        .iter()
        .any(|item| item.workflow_run_id.as_deref() == run && item.own_run_id() == run))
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

/// Which of the worktrees `ids` are still in the database, in one query.
fn existing_worktrees(conn: &Connection, ids: &[&str]) -> Result<HashSet<String>> {
    let rows: Vec<String> = crate::db::query_by_ids(
        conn,
        "SELECT id FROM worktrees WHERE id IN (SELECT value FROM json_each(:ids))",
        ids,
        |r| r.get(0),
    )?;
    Ok(rows.into_iter().collect())
}

/// Refuse a resume from `step` that the runner couldn't do: see [`resumable_run`], and the run
/// must have a step with that name.
pub(super) fn check_resumable(conn: &Connection, item: &QueueItem, step: &str) -> Result<()> {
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

/// Refuse an item that didn't fail (or wasn't found already fixed).
pub(super) fn check_failed(conn: &Connection, item: &QueueItem) -> Result<()> {
    let label = item.label();
    // Nothing failed: its queue work is done, and a person merges its PR (#4076).
    if item.state == QueueState::HandedOff {
        return Err(refusal(
            RetryRefusalReason::NotFailed,
            format!(
                "{label} is handed off: a person merges its PR ({}); it becomes merged when the \
                 PR merges, and fails if the PR is closed without merging",
                item.handed_off.as_deref().unwrap_or("no reason given")
            ),
        ));
    }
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
        // Nothing started (#4600): the label comes off, or a person approves it.
        Some(ParkKind::StartHeld) => Err(refusal(
            RetryRefusalReason::NotFailed,
            format!(
                "{label} wasn't started: {}; {}",
                super::start_hold::reason(&item.start_holds)
                    .unwrap_or_default()
                    .trim_start_matches(super::check::NOT_READY_PREFIX),
                start_hold_next(&label, item)
            ),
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

/// What ends the start hold of `item` (#4600), in words, for a refusal.
pub(super) fn start_hold_next(label: &str, item: &QueueItem) -> String {
    use super::start_hold::HoldEnd;
    match super::start_hold::hold_end(label, &item.ticket_source_id, &item.start_holds) {
        Some(HoldEnd::TakeLabelOff(command)) => {
            format!("take the label off once you have read it: `{command}`")
        }
        Some(HoldEnd::Approve(command)) => {
            format!("start it once you have read it: `{command}`")
        }
        None => String::new(),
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
pub(super) fn choose_action(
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
                "{label} wasn't started: its check found the ticket not ready. It can only \
                 be checked again (`conductor queue recheck {label}`); edit or comment on the \
                 ticket to answer its questions, or run `conductor queue approve {label}` to \
                 start it anyway"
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
        RetryRequest::Default if already_fixed => Ok((RetryAction::StartOver, None)),
        // A run that completed after the park is taken on (#4524).
        RetryRequest::Default if finished_run_offered(conn, item)?.is_some() => {
            Ok((RetryAction::UseFinishedRun, None))
        }
        RetryRequest::UseFinishedRun => match finished_run_offered(conn, item)? {
            Some(_) => Ok((RetryAction::UseFinishedRun, None)),
            None => Err(unavailable(format!(
                "{label} has no finished run to take on: that needs it parked as failed in its \
                 ticket run, its own run completed after the park, and its PR open when the \
                 queue runner last looked; {}",
                start_over_hint(&label)
            ))),
        },
        // A failed run resumes, keeping its finished steps (#4450): starting over is asked for.
        RetryRequest::Default => Ok((RetryAction::Resume, recommended_resume(conn, item)?)),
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
        RetryRequest::Resume(None) => Ok((RetryAction::Resume, recommended_resume(conn, item)?)),
    }
}

/// The step the recommended resume of the run-lane `item` resumes from: the `resume` option of
/// [`retry_plan`], exactly. `None` for a run paused at a step boundary, which goes on where it
/// paused (#4561). A refusal that says why there is none and names `--start-over`.
fn recommended_resume(conn: &Connection, item: &QueueItem) -> Result<Option<String>> {
    let label = item.label();
    if item.state != QueueState::Parked {
        return Err(unavailable(format!(
            "{label} is {} and its run can't be resumed; {}",
            item.state,
            start_over_hint(&label)
        )));
    }
    // For its message: the plan only leaves the option out.
    resumable_run(conn, item)?;
    let point = resume_step(conn, item)?.ok_or_else(|| {
        unavailable(format!(
            "{label}'s run has no unfinished step to resume from; {}",
            start_over_hint(&label)
        ))
    })?;
    Ok(point.into_step())
}

/// Why a retry without options of the item `item_id` is refused because its run can't be
/// resumed (#4450), or `None` when it isn't: the item is missing, can't be retried for another
/// reason, didn't fail in its run, was found already fixed, or its run resumes. Only reads. The
/// API server asks before it forwards a retry without an option to runkon, whose own checks
/// answer every other case, so that the web route has the CLI's default.
pub fn default_retry_refusal(conn: &Connection, item_id: &str) -> Result<Option<RetryRefusal>> {
    let Some(item) = super::store::find_item(conn, item_id)? else {
        return Ok(None);
    };
    if check_failed(conn, &item).is_err()
        || lane(&item) == ParkedFrom::Merge
        || !matches!(
            park_kind(&item),
            Some(ParkKind::Failed | ParkKind::BeingFixed)
        )
    {
        return Ok(None);
    }
    // The web's plain retry keeps its answer for a run that completed (#4524): it can't be
    // resumed, and the item's own route takes it on.
    if finished_run_offered(conn, &item)?.is_some() {
        let label = item.label();
        let run = item.workflow_run_id.as_deref().unwrap_or_default();
        return Ok(Some(RetryRefusal {
            reason: RetryRefusalReason::Unavailable,
            message: format!(
                "{label}'s run {run} is completed and can't be resumed; take the item on from \
                 its result with `POST /api/queue/{}/use-finished-run`, or {}",
                item.id,
                start_over_hint(&label)
            ),
        }));
    }
    match choose_action(conn, &item, &RetryRequest::Default) {
        Ok(_) => Ok(None),
        Err(ConductorError::QueueRetryRefused(r))
            if r.reason == RetryRefusalReason::Unavailable =>
        {
            Ok(Some(*r))
        }
        Err(ConductorError::QueueRetryRefused(_)) => Ok(None),
        Err(e) => Err(e),
    }
}

/// Apply `action` to `item`: the state it goes to and the runs it forgets. `step` is what a
/// resume resumes from.
pub(super) fn apply_action(item: &mut QueueItem, action: RetryAction, step: Option<&str>) {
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
        // Back to `running` on its completed run, which the runner then finds over and reads
        // as for any run that ends (#4524).
        RetryAction::UseFinishedRun => {
            item.state = QueueState::Running;
            item.resume_from_step = None;
            item.already_fixed = None;
        }
        // `already_fixed` stays: it is the closed item's record of why.
        RetryAction::CloseAsFixed => item.state = QueueState::Closed,
        RetryAction::CheckAgain => check::make_due(item),
    }
    clear_park(item);
}

/// Finish a person's retry once runkon stored it, which conductor's part of the write can't do,
/// since that has to write nothing else ([`super::ops::Changes`]): forget the verdict a check runs
/// again for, which would only hold the ticket again, and release the items parked behind the
/// item. The runner releases them at every poll too, so a failure of that is only logged.
pub(super) fn after_retried(conn: &Connection, made: &RetryMade) -> Result<()> {
    if made.action == RetryAction::CheckAgain {
        super::check::delete_verdict(conn, &made.ticket_id)?;
    }
    // A retry without `--max-turns` has the usual turn limits again (#4089). A caller that gives
    // a limit, or clears them, writes that before the retry, so the step never runs with the old
    // ones: it is left as it is.
    if let (Some(run), false) = (made.run_id.as_deref(), made.turn_limit_kept) {
        crate::workflow::turn_limit::clear_step_turn_limits(conn, run)?;
    }
    if let Err(e) = super::parking::reconcile_parked(conn) {
        tracing::warn!(
            "queue: releasing the items behind ticket {}: {e}",
            made.ticket_id
        );
    }
    Ok(())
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

#[cfg(test)]
mod advice_tests {
    use super::{merge_again_of, MergeFix, WorktreeAt, PUSH_ARGS, RESET_ARGS};

    /// A branch name or path with shell characters is one quoted word in the push command.
    #[test]
    fn push_advice_quotes_the_branch_and_the_path_4766() {
        let found = MergeFix::Refused {
            fix: None,
            commits: Vec::new(),
            worktree: WorktreeAt {
                path: "/w/it's here".to_string(),
                branch: "feat/x;touch$IFS/tmp/y".to_string(),
            },
        };
        let (_, step) = merge_again_of(Some(&found));
        assert_eq!(
            step.unwrap().command,
            format!("git -C '/w/it'\\''s here' {PUSH_ARGS}'feat/x;touch$IFS/tmp/y'")
        );
    }

    /// The refusal of `pr-ready-rules.py` and `queue show` give the same push and reset (#4766).
    #[test]
    fn advice_agrees_with_the_refusal() {
        let rules = include_str!("../../../.conductor/scripts/pr-ready-rules.py");
        assert!(
            rules.contains(&format!("git {PUSH_ARGS}")),
            "push advice differs"
        );
        assert!(
            rules.contains(&format!("git {RESET_ARGS}")),
            "reset advice differs"
        );
    }
}
