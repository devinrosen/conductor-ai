//! Read-only walk from a failed (or stopped) run down to the step that actually failed
//! (or stopped it).
//!
//! runkon-flow records `Sub-workflow 'X' failed` on a failed `call workflow` step and
//! stores the child run ID in `child_run_id`. The real cause sits one or more levels
//! down. [`run_failure_chain`] and [`child_failure_chain`] follow `child_run_id`
//! through failed `workflow:` steps and return one [`FailureLink`] per level, outermost
//! first, ending at the leaf failing step.

use std::collections::{HashMap, HashSet};

use rusqlite::Connection;

use crate::error::Result;
use crate::text_util::cap_with_suffix;
use crate::workflow::{
    ConductorWorkflowRun, FailedOrStopped, WorkflowRun, WorkflowRunStatus, WorkflowRunStep,
    WorkflowStepStatus,
};

use super::queries::{
    get_last_failed_steps, get_steps_for_runs, get_workflow_run_unenriched,
    get_workflow_runs_unenriched,
};

/// Maximum number of levels followed before the walk stops.
const MAX_DEPTH: usize = 8;
/// Maximum length in bytes of an error in the one-line forms.
const MAX_ERROR_LEN: usize = 300;
/// Persisted `role` of `call workflow` steps.
const WORKFLOW_ROLE: &str = "workflow";
const NO_ERROR: &str = "(no error recorded)";
/// The step name of a link for a run that ended without a failed step, such as a cancelled one.
pub(crate) const NO_STEP: &str = "(run)";

/// One level of a failure chain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FailureLink {
    /// The run this step belongs to.
    pub run_id: String,
    pub workflow_name: String,
    pub step_name: String,
    /// Child workflow run for `call workflow` steps that were followed.
    pub child_run_id: Option<String>,
    /// `step_error`, else `result_text`, else `(no error recorded)`; collapsed to one line.
    pub error: String,
}

/// True when the step is a `call workflow` step (its `child_run_id` is a workflow run ID).
pub fn is_workflow_call_step(step: &WorkflowRunStep) -> bool {
    step.role == WORKFLOW_ROLE
}

/// Reason recorded for a stopped run or step that carries none.
pub(super) const DEFAULT_STOP_REASON: &str = "stopped";

/// The first candidate that is not blank, trimmed. The one place the stop-reason fallback
/// chains (run list, failure chain, `workflow wait`) decide what counts as a reason; each
/// caller supplies its own default.
pub(super) fn first_nonempty<'a>(
    candidates: impl IntoIterator<Item = Option<&'a str>>,
) -> Option<&'a str> {
    candidates
        .into_iter()
        .flatten()
        .map(str::trim)
        .find(|r| !r.is_empty())
}

fn one_line(text: &str) -> String {
    let joined = text.split_whitespace().collect::<Vec<_>>().join(" ");
    cap_with_suffix(&joined, MAX_ERROR_LEN, "…")
}

/// The error `step` recorded, in one line: its `step_error`, else its `result_text`.
fn recorded_error(step: &WorkflowRunStep) -> Option<String> {
    first_nonempty([step.step_error.as_deref(), step.result_text.as_deref()]).map(one_line)
}

fn step_error_text(step: &WorkflowRunStep) -> String {
    recorded_error(step).unwrap_or_else(|| NO_ERROR.to_string())
}

/// Follow the last failed or stopped step of `run_id` and, through `call workflow` steps, of
/// its child runs, calling `visit` once per run with that step (`None` when it has none). Stops at a leaf, a run already in `seen`, or after `MAX_DEPTH` runs.
///
/// The single traversal behind [`run_failure_chain`] and [`run_stop_reason`], so their
/// depth limit and cycle guard cannot drift.
fn descend_failed_steps(
    conn: &Connection,
    run_id: String,
    seen: &mut HashSet<String>,
    mut visit: impl FnMut(&str, Option<&WorkflowRunStep>) -> Result<()>,
) -> Result<()> {
    descend_many(
        conn,
        vec![run_id],
        std::slice::from_mut(seen),
        |_, run_id, step| visit(run_id, step),
    )
}

/// [`descend_failed_steps`] for several walks at once, one query for each level of them all.
/// Walk `i` starts at `starts[i]` and keeps its cycle guard in `seen[i]`; `visit` gets `i`.
fn descend_many(
    conn: &Connection,
    starts: Vec<String>,
    seen: &mut [HashSet<String>],
    mut visit: impl FnMut(usize, &str, Option<&WorkflowRunStep>) -> Result<()>,
) -> Result<()> {
    let mut at: Vec<Option<String>> = starts.into_iter().map(Some).collect();
    for _ in 0..MAX_DEPTH {
        let mut open = Vec::new();
        for (i, run) in at.iter_mut().enumerate() {
            if let Some(id) = run.take() {
                if seen[i].insert(id.clone()) {
                    open.push((i, id));
                }
            }
        }
        if open.is_empty() {
            break;
        }
        let ids: Vec<String> = open.iter().map(|(_, id)| id.clone()).collect();
        let mut steps = get_last_failed_steps(conn, &ids)?;
        for (i, id) in open {
            let step = steps.remove(&id);
            visit(i, &id, step.as_ref())?;
            at[i] = step
                .filter(is_workflow_call_step)
                .and_then(|s| s.child_run_id);
        }
    }
    Ok(())
}

/// The step at the end of the failure chain of each of the runs `roots`, by run ID: what
/// [`run_failure_chain`] ends at, for many runs with one query for each level. A run whose chain
/// ends in a run that ended without a failed step, with an error of its own, has none.
pub(crate) fn run_failure_leaves(
    conn: &Connection,
    roots: &[String],
) -> Result<HashMap<String, WorkflowRunStep>> {
    let mut leaves: Vec<Option<WorkflowRunStep>> = vec![None; roots.len()];
    let mut seen = vec![HashSet::new(); roots.len()];
    descend_many(conn, roots.to_vec(), &mut seen, |i, run_id, step| {
        match step {
            Some(step) => leaves[i] = Some(step.clone()),
            None => {
                // A run that ended without a failed step has no link of its own unless it
                // recorded an error: the step above it is the end then.
                if let Some(run) = get_workflow_run_unenriched(conn, run_id)? {
                    if first_nonempty([run.error.as_deref(), run.result_summary.as_deref()])
                        .is_some()
                    {
                        leaves[i] = None;
                    }
                }
            }
        }
        Ok(())
    })?;
    Ok(roots
        .iter()
        .cloned()
        .zip(leaves)
        .filter_map(|(id, leaf)| Some((id, leaf?)))
        .collect())
}

/// The name of the deepest failed or stopped step in the failure chain of each of the runs
/// `roots`, by run ID: the last link of [`run_failure_chain`] that names a step, for many runs
/// with one query for each level. A run whose chain names no step has none.
pub(crate) fn run_failure_deepest_steps(
    conn: &Connection,
    roots: &[String],
) -> Result<HashMap<String, String>> {
    let mut deepest: Vec<Option<String>> = vec![None; roots.len()];
    let mut seen = vec![HashSet::new(); roots.len()];
    descend_many(conn, roots.to_vec(), &mut seen, |i, _, step| {
        if let Some(step) = step.filter(|step| step.step_name != NO_STEP) {
            deepest[i] = Some(step.step_name.clone());
        }
        Ok(())
    })?;
    Ok(roots
        .iter()
        .cloned()
        .zip(deepest)
        .filter_map(|(id, step)| Some((id, step?)))
        .collect())
}

fn walk(
    conn: &Connection,
    run_id: String,
    chain: &mut Vec<FailureLink>,
    seen: &mut HashSet<String>,
) -> Result<()> {
    descend_failed_steps(conn, run_id, seen, |run_id, step| {
        let Some(run) = get_workflow_run_unenriched(conn, run_id)? else {
            return Ok(());
        };
        // The first link is the run the walk started at.
        let root = chain.is_empty();
        let link = match step {
            Some(step) => FailureLink {
                run_id: run_id.to_string(),
                workflow_name: run.workflow_name.clone(),
                step_name: step.step_name.clone(),
                child_run_id: step
                    .child_run_id
                    .clone()
                    .filter(|_| is_workflow_call_step(step)),
                error: turn_limit_error(conn, step, root.then_some(run_id))
                    .unwrap_or_else(|| step_error_text(step)),
            },
            // Cancelled or reaped runs have no failed step; use the run's own error.
            None => {
                let Some(msg) = run
                    .error
                    .as_deref()
                    .or(run.result_summary.as_deref())
                    .filter(|s| !s.trim().is_empty())
                else {
                    return Ok(());
                };
                FailureLink {
                    run_id: run_id.to_string(),
                    workflow_name: run.workflow_name.clone(),
                    step_name: NO_STEP.to_string(),
                    child_run_id: None,
                    error: one_line(msg),
                }
            }
        };
        chain.push(link);
        Ok(())
    })
}

/// The error of `step` when it failed at its agent's turn limit (#4089): the step, the turns,
/// the limit and what changed since the last stop. For a step of the run `root` (the run a person
/// resumes), the `workflow resume` that goes on with more turns follows; a child run's step can't
/// be given more turns.
fn turn_limit_error(
    conn: &Connection,
    step: &WorkflowRunStep,
    root: Option<&str>,
) -> Option<String> {
    let text = crate::workflow::turn_limit::describe_step(conn, step)?;
    let (_, limit) = crate::workflow::turn_limit::turn_limit_cause(step)?;
    Some(match root {
        Some(run) => crate::workflow::turn_limit::with_more_turns(
            &text,
            &crate::workflow::turn_limit::workflow_resume_command(run, &step.step_name, limit),
        ),
        None => text,
    })
}

/// Prefix of the stderr line older pipeline bases' scripts write to stop a run on purpose
/// (#3611): the legacy form of runkon's `FLOW_STOP:` (`runkon_flow::constants::STOP_MARKER`).
///
/// runkon doesn't know this prefix, so a script that writes it still fails its step and the
/// run ends `failed`. conductor reads the marker on such runs to show them as stopped, with
/// the text after the prefix as the reason, because repos pinned to a pipeline base older
/// than 0.28.0 still write it. It is never translated into a real `stopped` status (#3747).
pub const LEGACY_STOP_MARKER: &str = "conductor-stop: ";

/// Prefix of a stop reason that marks a run *refused* (#4077): a decision, such as a verify
/// recipe's rule that verify-and-merge must not merge the PR, not a failure. Reserved: a
/// `stopped` run whose stop reason begins with it gets the `refused` field, can't be resumed,
/// and hands its queue item off instead of parking it.
pub const REFUSED_PREFIX: &str = "refused: ";

/// The reason of a refusal, when `stop_reason` begins with [`REFUSED_PREFIX`] and has a
/// non-blank reason after it.
pub fn refusal_in(stop_reason: &str) -> Option<String> {
    stop_reason
        .trim_start()
        .strip_prefix(REFUSED_PREFIX)
        .map(str::trim)
        .filter(|r| !r.is_empty())
        .map(String::from)
}

/// The reason on the last non-empty line of `text`, when that line starts with
/// [`LEGACY_STOP_MARKER`].
///
/// A failed script step's text is the engine's `Script '…' exited with code N` line
/// followed by the stderr tail, so the marker sits on a line of its own. A marker line
/// anywhere else is ignored: scripts embed command output in their error text, and a
/// line of that output must not turn a real failure into a deliberate stop.
pub fn stop_reason_in(text: &str) -> Option<String> {
    text.lines()
        .rev()
        .map(str::trim)
        .find(|line| !line.is_empty())?
        .strip_prefix(LEGACY_STOP_MARKER)
        .map(str::trim)
        .filter(|r| !r.is_empty())
        .map(String::from)
}

/// Why the deepest failed or stopped step of a run was a deliberate stop, or `None` when
/// the run ended on an error.
///
/// Follows `call workflow` steps into child runs like [`run_failure_chain`], then reads the
/// leaf step:
/// - a `stopped` step (runkon's `FLOW_STOP:` or a stopped child) gives its recorded reason;
/// - a failed script step whose error has a legacy `conductor-stop:` line gives that
///   line's reason;
/// - a gate step a person rejected gives `rejected at <gate>: <feedback>`, or
///   `rejected at <gate>` with no feedback.
///
/// Lookup errors are logged and yield `None`.
pub fn run_stop_reason(conn: &Connection, run_id: &str) -> Option<String> {
    match find_stop_reason(conn, run_id) {
        Ok(reason) => reason,
        Err(e) => {
            tracing::warn!(run_id, error = %e, "stop reason lookup failed");
            None
        }
    }
}

/// [`run_stop_reason`] of each of the runs `run_ids`, by run ID, with one query for each level of
/// their failure chains together (#4495). A run without a reason isn't in the map. A failed
/// lookup is logged and gives no reasons.
pub(crate) fn run_stop_reasons(conn: &Connection, run_ids: &[String]) -> HashMap<String, String> {
    let ends = match chain_ends(conn, run_ids) {
        Ok(ends) => ends,
        Err(e) => {
            tracing::warn!(error = %e, "stop reason lookup failed");
            return HashMap::new();
        }
    };
    ends.into_iter()
        .filter_map(|(id, end)| {
            let reason = end.stopping_step().and_then(step_stop_reason)?;
            Some((id, reason))
        })
        .collect()
}

/// Where the walk down from a run ended.
#[derive(Debug, Default)]
struct ChainEnd {
    /// The deepest failed or stopped step the walk found.
    step: Option<WorkflowRunStep>,
    /// The run below `step` that the walk ended in, when that run has no failed or stopped step.
    stepless_run: Option<String>,
}

impl ChainEnd {
    /// The step that ended the run. `None` when the walk ended in a run without one, or at a
    /// `call workflow` step it couldn't follow.
    fn stopping_step(&self) -> Option<&WorkflowRunStep> {
        self.step
            .as_ref()
            .filter(|step| self.stepless_run.is_none() && !is_workflow_call_step(step))
    }
}

/// The [`ChainEnd`] of each of the runs `run_ids`, by run ID, with one query for each level of
/// their failure chains together.
fn chain_ends(conn: &Connection, run_ids: &[String]) -> Result<HashMap<String, ChainEnd>> {
    // One walk for each run: two walks of one run would look its step up once in a level.
    let mut unique = HashSet::new();
    let run_ids: Vec<String> = run_ids
        .iter()
        .filter(|id| unique.insert(id.as_str()))
        .cloned()
        .collect();
    let mut ends: Vec<ChainEnd> = run_ids.iter().map(|_| ChainEnd::default()).collect();
    let mut seen = vec![HashSet::new(); run_ids.len()];
    descend_many(conn, run_ids.clone(), &mut seen, |i, run_id, step| {
        match step {
            Some(step) => ends[i].step = Some(step.clone()),
            None => ends[i].stepless_run = Some(run_id.to_string()),
        }
        Ok(())
    })?;
    Ok(run_ids.into_iter().zip(ends).collect())
}

/// Why each of `runs` failed, in one line, by run ID (#4637). A run that didn't fail, stop or need
/// a resume isn't in the map, nor is one that gave no reason.
///
/// A stopped run gives its own error, else the reason of the step that stopped it; a failed one
/// the error of the deepest step that failed (or of the child run that ended without one), else
/// its own; one that needs a resume its own. The failure chains are walked together, so the number
/// of queries depends on their depth and not on the number of runs.
pub(crate) fn run_errors(
    conn: &Connection,
    runs: &[&ConductorWorkflowRun],
) -> Result<HashMap<String, String>> {
    let chained: Vec<String> = runs
        .iter()
        .filter(|run| match run.status {
            WorkflowRunStatus::Failed => true,
            WorkflowRunStatus::Stopped => first_nonempty([run.error.as_deref()]).is_none(),
            _ => false,
        })
        .map(|run| run.id.clone())
        .collect();
    let ends = chain_ends(conn, &chained)?;
    // The child runs that ended without a failed step, such as a cancelled one. A chain that ends
    // in the run itself needs no read: that run is here.
    let children: Vec<&str> = ends
        .iter()
        .filter_map(|(id, end)| end.stepless_run.as_deref().filter(|run| run != id))
        .collect();
    let children = get_workflow_runs_unenriched(conn, &children)?;
    let error_below = |run: &ConductorWorkflowRun| -> Option<String> {
        let end = ends.get(&run.id)?;
        end.stepless_run
            .as_ref()
            .and_then(|id| children.get(id))
            .and_then(own_error)
            .or_else(|| {
                let step = end.step.as_ref()?;
                // The bare default of a stop without a reason is none.
                match step.status {
                    WorkflowStepStatus::Stopped => recorded_error(step),
                    _ => step_stop_reason(step).or_else(|| recorded_error(step)),
                }
            })
    };
    Ok(runs
        .iter()
        .filter_map(|run| {
            let error = match run.status {
                WorkflowRunStatus::Failed => error_below(run).or_else(|| own_error(run)),
                WorkflowRunStatus::Stopped => first_nonempty([run.error.as_deref()])
                    .map(one_line)
                    .or_else(|| error_below(run)),
                WorkflowRunStatus::NeedsResume => own_error(run),
                _ => None,
            }?;
            Some((run.id.clone(), error))
        })
        .collect())
}

/// The error a run itself recorded, in one line: its `error`, else its `result_summary`.
fn own_error(run: &ConductorWorkflowRun) -> Option<String> {
    first_nonempty([run.error.as_deref(), run.result_summary.as_deref()]).map(one_line)
}

/// Which of the runs `run_ids` ended because a person rejected a gate (#4637). Either the step
/// that ended the run is that gate, or it is a deliberate stop right after one: with
/// `on_reject = continue` the gate completes, and a script records the rejection and stops the
/// run. A run that did other work after the rejection and failed there isn't one.
///
/// Read from the steps, never from the text of an error, in one query more than the walk of the
/// failure chains takes.
pub(crate) fn runs_stopped_by_a_rejection(
    conn: &Connection,
    run_ids: &[String],
) -> Result<HashSet<String>> {
    let ends = chain_ends(conn, run_ids)?;
    let mut rejected = HashSet::new();
    // The runs a step other than a gate stopped on purpose, with that step.
    let mut stopped: Vec<(&String, &WorkflowRunStep)> = Vec::new();
    for (id, end) in &ends {
        let Some(step) = end.stopping_step() else {
            continue;
        };
        if step.gate_type.is_some() {
            if person_who_answered(step).is_some() {
                rejected.insert(id.clone());
            }
        } else if step_stop_reason(step).is_some() {
            stopped.push((id, step));
        }
    }
    let of_runs = crate::db::unique_ids(stopped.iter().map(|(_, s)| s.workflow_run_id.as_str()));
    let steps = get_steps_for_runs(conn, &of_runs)?;
    fn order(s: &WorkflowRunStep) -> (Option<String>, i64) {
        (s.started_at.clone(), s.position)
    }
    for (id, step) in stopped {
        let before = steps
            .get(&step.workflow_run_id)
            .into_iter()
            .flatten()
            .filter(|s| s.status != WorkflowStepStatus::Skipped && s.id != step.id)
            .filter(|s| order(s) <= order(step))
            .max_by_key(|s| order(s));
        if before.is_some_and(is_continued_rejection) {
            rejected.insert(id.clone());
        }
    }
    Ok(rejected)
}

/// Whether `step` is a gate with `on_reject = continue` that a person rejected: it completed, and
/// only an approval has a `gate_approved_at`.
fn is_continued_rejection(step: &WorkflowRunStep) -> bool {
    step.gate_type.is_some()
        && step.status == WorkflowStepStatus::Completed
        && step.gate_approved_at.is_none()
        && person_who_answered(step).is_some()
}

/// The person who answered the gate `step`. `None` for one a resolver decided, which records
/// `gate_resolver:<type>`, and for one nobody answered.
fn person_who_answered(step: &WorkflowRunStep) -> Option<&str> {
    step.gate_approved_by
        .as_deref()
        .filter(|by| !by.starts_with(runkon_flow::executors::gate::GATE_RESOLVER_ACTOR_PREFIX))
}

fn find_stop_reason(conn: &Connection, run_id: &str) -> Result<Option<String>> {
    let mut leaf = None;
    descend_failed_steps(conn, run_id.to_string(), &mut HashSet::new(), |_, step| {
        leaf = step.cloned();
        Ok(())
    })?;
    Ok(leaf
        .filter(|step| !is_workflow_call_step(step))
        .and_then(|step| step_stop_reason(&step)))
}

fn step_stop_reason(step: &WorkflowRunStep) -> Option<String> {
    if step.status == WorkflowStepStatus::Stopped {
        // runkon records the stop reason as the step's error (and result text).
        return Some(
            first_nonempty([step.step_error.as_deref(), step.result_text.as_deref()])
                .map(one_line)
                .unwrap_or_else(|| DEFAULT_STOP_REASON.to_string()),
        );
    }
    if step.gate_type.is_some() {
        // runkon records a rejection as a failed gate step with the rejecter in
        // `gate_approved_by`; a timed-out or cancelled gate has none. Only a person's
        // rejection is a stop: a resolver deciding the gate (`pr_checks` on red CI,
        // `pr_approval` with changes requested) records `gate_resolver:<type>` and the
        // run stays failed.
        person_who_answered(step)?;
        let feedback = step
            .gate_feedback
            .as_deref()
            .map(one_line)
            .filter(|f| !f.is_empty());
        return Some(match feedback {
            Some(f) => format!("rejected at {}: {f}", step.step_name),
            None => format!("rejected at {}", step.step_name),
        });
    }
    [step.step_error.as_deref(), step.result_text.as_deref()]
        .into_iter()
        .flatten()
        .find_map(stop_reason_in)
}

/// Chain starting from a run: its failing step, then down into its child runs.
///
/// Empty when the run doesn't exist or has nothing to report.
pub fn run_failure_chain(conn: &Connection, run_id: &str) -> Result<Vec<FailureLink>> {
    let mut chain = Vec::new();
    let mut seen = HashSet::new();
    walk(conn, run_id.to_string(), &mut chain, &mut seen)?;
    Ok(chain)
}

/// For a failed `call workflow` step, follow `child_run_id` into the child run and return
/// the chain of failing steps below it, outermost first, ending at the leaf.
///
/// Empty for any other kind of step, so an agent run ID is never looked up as a workflow run.
pub fn child_failure_chain(conn: &Connection, step: &WorkflowRunStep) -> Result<Vec<FailureLink>> {
    let mut chain = Vec::new();
    if !is_workflow_call_step(step) {
        return Ok(chain);
    }
    let Some(child) = step.child_run_id.as_ref() else {
        return Ok(chain);
    };
    let mut seen = HashSet::new();
    seen.insert(step.workflow_run_id.clone());
    walk(conn, child.clone(), &mut chain, &mut seen)?;
    Ok(chain)
}

/// Chain below a failed or stopped `call workflow` step, reusing `known` (the chain already
/// walked from the step's own run) when its first link is this step, so a render walks
/// each child run once.
///
/// Empty for steps that are not failed or stopped `call workflow` steps.
pub fn failed_call_step_chain(
    conn: &Connection,
    step: &WorkflowRunStep,
    known: &[FailureLink],
) -> Result<Vec<FailureLink>> {
    if !step.status.is_failed_or_stopped() || !is_workflow_call_step(step) {
        return Ok(Vec::new());
    }
    if let (Some(first), Some(child)) = (known.first(), step.child_run_id.as_deref()) {
        if first.run_id == step.workflow_run_id && first.child_run_id.as_deref() == Some(child) {
            return Ok(known[1..].to_vec());
        }
    }
    child_failure_chain(conn, step)
}

/// Unwrap a failure-chain lookup for display, logging a failure instead of hiding it.
///
/// A broken lookup must not block run-show, run detail, wait or notification output, but
/// it should not look the same as "no nested cause" either.
pub fn chain_or_empty(run_id: &str, chain: Result<Vec<FailureLink>>) -> Vec<FailureLink> {
    chain.unwrap_or_else(|e| {
        tracing::warn!(run_id, error = %e, "failure chain lookup failed");
        Vec::new()
    })
}

/// Chain for a run, empty unless the run is `Failed` or `Stopped` (a stopped run's chain
/// leads to the step that stopped it). Lookup errors are logged.
pub fn run_chain_if_failed(conn: &Connection, run: &WorkflowRun) -> Vec<FailureLink> {
    if !run.status.is_failed_or_stopped() {
        return Vec::new();
    }
    chain_or_empty(&run.id, run_failure_chain(conn, &run.id))
}

/// One-line cause of a failed run, or `None` when the chain is empty. Lookup errors are
/// logged and yield `None`.
pub fn run_failure_cause(conn: &Connection, run_id: &str) -> Option<String> {
    format_failure_cause(&chain_or_empty(run_id, run_failure_chain(conn, run_id)))
}

/// Indented tree of the failure chain below a step (see [`failed_call_step_chain`]),
/// empty for steps that are not failed `call workflow` steps. Lookup errors are logged.
pub fn render_step_failure_tree(
    conn: &Connection,
    step: &WorkflowRunStep,
    known: &[FailureLink],
    indent: usize,
) -> String {
    let below = chain_or_empty(
        &step.workflow_run_id,
        failed_call_step_chain(conn, step, known),
    );
    render_failure_tree(&below, indent)
}

/// Render a chain as an indented tree, one line per level, each ending in a newline.
///
/// Levels that were followed into a child run show `(child <id>)`; the leaf shows its error.
pub fn render_failure_tree(chain: &[FailureLink], indent: usize) -> String {
    let mut out = String::new();
    for (depth, link) in chain.iter().enumerate() {
        let pad = " ".repeat(indent + depth * 2);
        match &link.child_run_id {
            Some(child) => out.push_str(&format!(
                "{pad}└ [FAIL] {} (child {child})\n",
                link.step_name
            )),
            None => out.push_str(&format!(
                "{pad}└ [FAIL] {}: {}\n",
                link.step_name, link.error
            )),
        }
    }
    out
}

/// One-line rendering: `submit-review: exited 1: …`, or `review-pr › submit-review: …`
/// for multi-level chains (intermediate levels shown by step name).
pub fn format_failure_cause(chain: &[FailureLink]) -> Option<String> {
    let (leaf, rest) = chain.split_last()?;
    let mut parts: Vec<&str> = rest.iter().map(|l| l.step_name.as_str()).collect();
    parts.push(leaf.step_name.as_str());
    Some(format!("{}: {}", parts.join(" › "), leaf.error))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workflow::{get_workflow_run, get_workflow_steps};

    #[test]
    fn first_nonempty_trims_and_skips_blank_candidates() {
        assert_eq!(
            first_nonempty([None, Some("  \n"), Some("  why \n"), Some("later")]),
            Some("why")
        );
        assert_eq!(first_nonempty([None, Some(" ")]), None);
        assert_eq!(first_nonempty([]), None);
    }

    #[test]
    fn failed_or_stopped_covers_exactly_failed_and_stopped() {
        use crate::workflow::{FailedOrStopped, WorkflowRunStatus as R};
        assert!(R::Failed.is_failed_or_stopped());
        assert!(R::Stopped.is_failed_or_stopped());
        assert!(!R::Completed.is_failed_or_stopped());
        assert!(!R::Cancelled.is_failed_or_stopped());
        assert!(WorkflowStepStatus::Failed.is_failed_or_stopped());
        assert!(WorkflowStepStatus::Stopped.is_failed_or_stopped());
        assert!(!WorkflowStepStatus::Completed.is_failed_or_stopped());
    }

    fn setup() -> Connection {
        let conn = crate::test_helpers::setup_db();
        conn.execute_batch("PRAGMA foreign_keys = OFF;").unwrap();
        conn
    }

    fn insert_run(conn: &Connection, id: &str, name: &str, status: &str, error: Option<&str>) {
        crate::test_helpers::insert_test_wf_run(conn, id, name, status, error);
    }

    #[allow(clippy::too_many_arguments)]
    fn insert_step(
        conn: &Connection,
        id: &str,
        run: &str,
        name: &str,
        role: &str,
        position: i64,
        started: &str,
        child: Option<&str>,
        error: Option<&str>,
    ) {
        crate::test_helpers::insert_test_wf_step(
            conn, id, run, name, role, "failed", position, started, child, error,
        );
    }

    fn top_step(conn: &Connection, run: &str) -> WorkflowRunStep {
        get_workflow_steps(conn, run).unwrap().remove(0)
    }

    #[test]
    fn walks_three_levels_to_leaf() {
        let conn = setup();
        insert_run(&conn, "r1", "iterate-pr", "failed", None);
        insert_run(&conn, "r2", "review-pr", "failed", None);
        insert_run(&conn, "r3", "submit", "failed", None);
        insert_step(
            &conn,
            "s1",
            "r1",
            "workflow:review-pr",
            "workflow",
            0,
            "2026-01-01T00:00:01Z",
            Some("r2"),
            Some("Sub-workflow 'review-pr' failed"),
        );
        insert_step(
            &conn,
            "s2",
            "r2",
            "workflow:submit",
            "workflow",
            0,
            "2026-01-01T00:00:02Z",
            Some("r3"),
            Some("Sub-workflow 'submit' failed"),
        );
        insert_step(
            &conn,
            "s3",
            "r3",
            "submit-review",
            "script",
            0,
            "2026-01-01T00:00:03Z",
            None,
            Some("exited 1: mktemp: File exists"),
        );

        let chain = run_failure_chain(&conn, "r1").unwrap();
        let names: Vec<_> = chain.iter().map(|l| l.step_name.as_str()).collect();
        assert_eq!(
            names,
            ["workflow:review-pr", "workflow:submit", "submit-review"]
        );
        assert_eq!(chain[0].child_run_id.as_deref(), Some("r2"));
        assert_eq!(chain[2].error, "exited 1: mktemp: File exists");

        let below = child_failure_chain(&conn, &top_step(&conn, "r1")).unwrap();
        assert_eq!(below.len(), 2);
        assert_eq!(below[0].workflow_name, "review-pr");
        assert_eq!(
            format_failure_cause(&below).unwrap(),
            "workflow:submit › submit-review: exited 1: mktemp: File exists"
        );
    }

    #[test]
    fn agent_child_is_not_followed() {
        let conn = setup();
        insert_run(&conn, "r1", "wf", "failed", None);
        insert_run(&conn, "agent-child", "other", "failed", None);
        insert_step(
            &conn,
            "s1",
            "r1",
            "build",
            "actor",
            0,
            "2026-01-01T00:00:01Z",
            Some("agent-child"),
            Some("boom"),
        );
        let chain = run_failure_chain(&conn, "r1").unwrap();
        assert_eq!(chain.len(), 1);
        assert_eq!(chain[0].child_run_id, None);
        assert!(child_failure_chain(&conn, &top_step(&conn, "r1"))
            .unwrap()
            .is_empty());
    }

    #[test]
    fn latest_retry_attempt_wins() {
        let conn = setup();
        insert_run(&conn, "r1", "wf", "failed", None);
        insert_step(
            &conn,
            "s1",
            "r1",
            "flaky",
            "actor",
            0,
            "2026-01-01T00:00:01Z",
            None,
            Some("first"),
        );
        insert_step(
            &conn,
            "s2",
            "r1",
            "flaky",
            "actor",
            1,
            "2026-01-01T00:00:05Z",
            None,
            Some("second"),
        );
        let chain = run_failure_chain(&conn, "r1").unwrap();
        assert_eq!(chain[0].error, "second");
    }

    #[test]
    fn child_without_failed_step_uses_run_error() {
        let conn = setup();
        insert_run(&conn, "r1", "wf", "failed", None);
        insert_run(&conn, "r2", "child", "failed", Some("reaped: engine died"));
        insert_step(
            &conn,
            "s1",
            "r1",
            "workflow:child",
            "workflow",
            0,
            "2026-01-01T00:00:01Z",
            Some("r2"),
            Some("Sub-workflow 'child' failed"),
        );
        let chain = run_failure_chain(&conn, "r1").unwrap();
        assert_eq!(chain.len(), 2);
        assert_eq!(chain[1].error, "reaped: engine died");
    }

    #[test]
    fn missing_child_run_ends_chain() {
        let conn = setup();
        insert_run(&conn, "r1", "wf", "failed", None);
        insert_step(
            &conn,
            "s1",
            "r1",
            "workflow:gone",
            "workflow",
            0,
            "2026-01-01T00:00:01Z",
            Some("purged"),
            None,
        );
        let chain = run_failure_chain(&conn, "r1").unwrap();
        assert_eq!(chain.len(), 1);
        assert_eq!(chain[0].error, NO_ERROR);
        assert!(run_failure_chain(&conn, "nope").unwrap().is_empty());
    }

    #[test]
    fn cycle_and_depth_are_bounded() {
        let conn = setup();
        insert_run(&conn, "a", "wf", "failed", None);
        insert_run(&conn, "b", "wf", "failed", None);
        insert_step(
            &conn,
            "s1",
            "a",
            "workflow:b",
            "workflow",
            0,
            "2026-01-01T00:00:01Z",
            Some("b"),
            Some("x"),
        );
        insert_step(
            &conn,
            "s2",
            "b",
            "workflow:a",
            "workflow",
            0,
            "2026-01-01T00:00:01Z",
            Some("a"),
            Some("y"),
        );
        assert_eq!(run_failure_chain(&conn, "a").unwrap().len(), 2);

        for i in 0..12 {
            let id = format!("d{i}");
            insert_run(&conn, &id, "wf", "failed", None);
            insert_step(
                &conn,
                &format!("ds{i}"),
                &id,
                "workflow:n",
                "workflow",
                0,
                "2026-01-01T00:00:01Z",
                Some(&format!("d{}", i + 1)),
                Some("x"),
            );
        }
        assert_eq!(run_failure_chain(&conn, "d0").unwrap().len(), MAX_DEPTH);
    }

    #[test]
    fn errors_are_one_line_and_capped() {
        let conn = setup();
        insert_run(&conn, "r1", "wf", "failed", None);
        let long = format!("line1\nline2 {}", "x".repeat(500));
        insert_step(
            &conn,
            "s1",
            "r1",
            "s",
            "actor",
            0,
            "2026-01-01T00:00:01Z",
            None,
            Some(&long),
        );
        let chain = run_failure_chain(&conn, "r1").unwrap();
        assert!(!chain[0].error.contains('\n'));
        assert!(chain[0].error.starts_with("line1 line2 "));
        assert!(chain[0].error.len() <= MAX_ERROR_LEN + "…".len());
    }

    #[test]
    fn failed_call_step_chain_reuses_known_chain() {
        let conn = setup();
        insert_run(&conn, "r1", "parent", "failed", None);
        insert_run(&conn, "r2", "child", "failed", None);
        insert_step(
            &conn,
            "s1",
            "r1",
            "workflow:child",
            "workflow",
            0,
            "2026-01-01T00:00:01Z",
            Some("r2"),
            Some("Sub-workflow 'child' failed"),
        );
        insert_step(
            &conn,
            "s2",
            "r2",
            "leaf",
            "script",
            0,
            "2026-01-01T00:00:02Z",
            None,
            Some("boom"),
        );
        let step = top_step(&conn, "r1");
        let known = run_failure_chain(&conn, "r1").unwrap();
        let below = failed_call_step_chain(&conn, &step, &known).unwrap();
        assert_eq!(below, known[1..].to_vec());
        // Without a known chain the walk is done from the DB and agrees.
        assert_eq!(failed_call_step_chain(&conn, &step, &[]).unwrap(), below);
        assert_eq!(
            run_failure_cause(&conn, "r1").as_deref(),
            Some("workflow:child › leaf: boom")
        );
    }

    #[test]
    fn failed_call_step_chain_empty_for_non_failed_or_non_call() {
        let conn = setup();
        insert_run(&conn, "r1", "parent", "failed", None);
        insert_run(&conn, "r2", "child", "failed", None);
        insert_step(
            &conn,
            "s1",
            "r1",
            "agent-step",
            "actor",
            0,
            "2026-01-01T00:00:01Z",
            Some("r2"),
            Some("x"),
        );
        insert_step(
            &conn,
            "s2",
            "r2",
            "leaf",
            "script",
            0,
            "2026-01-01T00:00:02Z",
            None,
            Some("boom"),
        );
        let mut step = top_step(&conn, "r1");
        assert!(failed_call_step_chain(&conn, &step, &[])
            .unwrap()
            .is_empty());
        step.role = "workflow".into();
        step.status = WorkflowStepStatus::Completed;
        assert!(failed_call_step_chain(&conn, &step, &[])
            .unwrap()
            .is_empty());
    }

    #[test]
    fn render_failure_tree_nests_levels() {
        let link = |step: &str, child: Option<&str>, error: &str| FailureLink {
            run_id: "r".into(),
            workflow_name: "wf".into(),
            step_name: step.into(),
            child_run_id: child.map(Into::into),
            error: error.into(),
        };
        let chain = vec![
            link("workflow:submit", Some("C2"), "Sub-workflow failed"),
            link("submit-review", None, "exited 1: mktemp failed"),
        ];
        assert_eq!(
            render_failure_tree(&chain, 8),
            "        └ [FAIL] workflow:submit (child C2)\n          └ [FAIL] submit-review: exited 1: mktemp failed\n"
        );
        assert_eq!(render_failure_tree(&[], 8), "");
    }

    fn get_run(conn: &Connection, id: &str) -> crate::workflow::ConductorWorkflowRun {
        get_workflow_run(conn, id).unwrap().unwrap()
    }

    #[test]
    fn run_chain_if_failed_empty_for_non_failed_run() {
        let conn = setup();
        insert_run(&conn, "r1", "wf", "completed", None);
        insert_step(
            &conn,
            "s1",
            "r1",
            "leaf",
            "script",
            0,
            "2026-01-01T00:00:01Z",
            None,
            Some("boom"),
        );
        assert!(run_chain_if_failed(&conn, &get_run(&conn, "r1")).is_empty());
    }

    #[test]
    fn run_chain_if_failed_matches_run_failure_chain() {
        let conn = setup();
        insert_run(&conn, "r1", "parent", "failed", None);
        insert_run(&conn, "r2", "child", "failed", None);
        insert_step(
            &conn,
            "s1",
            "r1",
            "workflow:child",
            "workflow",
            0,
            "2026-01-01T00:00:01Z",
            Some("r2"),
            Some("Sub-workflow 'child' failed"),
        );
        insert_step(
            &conn,
            "s2",
            "r2",
            "leaf",
            "script",
            0,
            "2026-01-01T00:00:02Z",
            None,
            Some("boom"),
        );
        let chain = run_chain_if_failed(&conn, &get_run(&conn, "r1"));
        assert_eq!(chain.len(), 2);
        assert_eq!(chain, run_failure_chain(&conn, "r1").unwrap());
    }

    #[test]
    fn chain_or_empty_returns_empty_on_err() {
        let err = Err(crate::error::ConductorError::Workflow("db down".into()));
        assert!(chain_or_empty("r1", err).is_empty());
    }

    #[test]
    fn chain_or_empty_passes_ok_through() {
        let link = FailureLink {
            run_id: "r".into(),
            workflow_name: "wf".into(),
            step_name: "s".into(),
            child_run_id: None,
            error: "e".into(),
        };
        assert_eq!(chain_or_empty("r", Ok(vec![link.clone()])), vec![link]);
    }

    #[test]
    fn run_failure_cause_none_for_unknown_run() {
        let conn = setup();
        assert_eq!(run_failure_cause(&conn, "missing"), None);
    }

    #[test]
    fn stop_reason_in_takes_the_last_marker_line() {
        assert_eq!(
            stop_reason_in(
                "Script 'x' exited with code 1\nwarn\nconductor-stop: not merged: stale\n"
            )
            .as_deref(),
            Some("not merged: stale")
        );
        assert_eq!(
            stop_reason_in("conductor-stop: first\nconductor-stop: second").as_deref(),
            Some("second")
        );
        assert_eq!(stop_reason_in("exited 1: boom"), None);
        assert_eq!(stop_reason_in("conductor-stop:   "), None);
        // A marker line that is not the last non-empty line is embedded output, not a stop.
        assert_eq!(
            stop_reason_in("conductor-stop: spoofed\nreal error follows\n"),
            None
        );
    }

    #[test]
    fn run_stop_reason_reads_the_marker_of_a_failed_script_step() {
        let conn = setup();
        insert_run(&conn, "r1", "verify-and-merge", "failed", None);
        insert_step(
            &conn,
            "s1",
            "r1",
            "check-pr-ready",
            "script",
            0,
            "2026-01-01T00:00:01Z",
            None,
            Some("Script 'x' exited with code 1\nconductor-stop: not merged: review is stale"),
        );
        assert_eq!(
            run_stop_reason(&conn, "r1").as_deref(),
            Some("not merged: review is stale")
        );
        assert_eq!(
            get_run(&conn, "r1").stop_reason.as_deref(),
            Some("not merged: review is stale")
        );
    }

    #[test]
    fn run_stop_reason_is_none_without_a_marker() {
        let conn = setup();
        insert_run(&conn, "r1", "wf", "failed", None);
        insert_step(
            &conn,
            "s1",
            "r1",
            "leaf",
            "script",
            0,
            "2026-01-01T00:00:01Z",
            None,
            Some("Script 'x' exited with code 1\nverify-and-merge: gh failed"),
        );
        assert_eq!(run_stop_reason(&conn, "r1"), None);
        assert_eq!(get_run(&conn, "r1").stop_reason, None);
    }

    #[test]
    fn run_stop_reason_is_none_for_a_run_that_did_not_fail() {
        let conn = setup();
        insert_run(&conn, "r1", "wf", "completed", None);
        insert_step(
            &conn,
            "s1",
            "r1",
            "leaf",
            "script",
            0,
            "2026-01-01T00:00:01Z",
            None,
            Some("conductor-stop: x"),
        );
        assert_eq!(get_run(&conn, "r1").stop_reason, None);
    }

    #[test]
    fn run_stop_reason_follows_a_child_run() {
        let conn = setup();
        insert_run(&conn, "r1", "parent", "failed", None);
        insert_run(&conn, "r2", "child", "failed", None);
        insert_step(
            &conn,
            "s1",
            "r1",
            "workflow:child",
            "workflow",
            0,
            "2026-01-01T00:00:01Z",
            Some("r2"),
            Some("Sub-workflow 'child' failed"),
        );
        insert_step(
            &conn,
            "s2",
            "r2",
            "leaf",
            "script",
            0,
            "2026-01-01T00:00:02Z",
            None,
            Some("conductor-stop: not merged: check failing"),
        );
        assert_eq!(
            run_stop_reason(&conn, "r1").as_deref(),
            Some("not merged: check failing")
        );
    }

    #[test]
    fn a_stopped_run_follows_its_stopped_call_step_to_the_stopping_step() {
        // runkon 0.15: the stopping step and the parent's call step are `stopped` (#3747).
        let conn = setup();
        insert_run(&conn, "r1", "parent", "stopped", Some("not merged: stale"));
        insert_run(&conn, "r2", "child", "stopped", Some("not merged: stale"));
        crate::test_helpers::insert_test_wf_step(
            &conn,
            "s1",
            "r1",
            "workflow:child",
            "workflow",
            "stopped",
            0,
            "2026-01-01T00:00:01Z",
            Some("r2"),
            Some("not merged: stale"),
        );
        crate::test_helpers::insert_test_wf_step(
            &conn,
            "s2",
            "r2",
            "check-pr-ready",
            "script",
            "stopped",
            0,
            "2026-01-01T00:00:02Z",
            None,
            Some("not merged: stale"),
        );
        assert_eq!(
            run_stop_reason(&conn, "r1").as_deref(),
            Some("not merged: stale")
        );
        assert_eq!(
            get_run(&conn, "r1").stop_reason.as_deref(),
            Some("not merged: stale")
        );
        let chain = run_chain_if_failed(&conn, &get_run(&conn, "r1"));
        assert_eq!(
            chain
                .iter()
                .map(|l| l.step_name.as_str())
                .collect::<Vec<_>>(),
            vec!["workflow:child", "check-pr-ready"]
        );
        let call = top_step(&conn, "r1");
        assert_eq!(failed_call_step_chain(&conn, &call, &[]).unwrap().len(), 1);
    }

    #[test]
    fn a_stopped_run_without_a_step_uses_its_error() {
        // A DSL `stop` records no step row.
        let conn = setup();
        insert_run(&conn, "r1", "wf", "stopped", Some("nothing to merge"));
        assert_eq!(
            get_run(&conn, "r1").stop_reason.as_deref(),
            Some("nothing to merge")
        );
    }

    #[test]
    fn run_stop_reason_reports_a_rejected_gate() {
        let conn = setup();
        insert_run(&conn, "r1", "wf", "failed", None);
        insert_step(
            &conn,
            "g1",
            "r1",
            "confirm",
            "gate",
            0,
            "2026-01-01T00:00:01Z",
            None,
            None,
        );
        conn.execute(
            "UPDATE workflow_run_steps SET gate_type = 'human_review', gate_approved_by = 'me', \
             gate_feedback = 'not now' WHERE id = 'g1'",
            [],
        )
        .unwrap();
        assert_eq!(
            run_stop_reason(&conn, "r1").as_deref(),
            Some("rejected at confirm: not now")
        );
        conn.execute(
            "UPDATE workflow_run_steps SET gate_feedback = NULL WHERE id = 'g1'",
            [],
        )
        .unwrap();
        assert_eq!(
            run_stop_reason(&conn, "r1").as_deref(),
            Some("rejected at confirm")
        );
        // A gate that timed out has no rejecter.
        conn.execute(
            "UPDATE workflow_run_steps SET gate_approved_by = NULL WHERE id = 'g1'",
            [],
        )
        .unwrap();
        assert_eq!(run_stop_reason(&conn, "r1"), None);
        // A resolver's rejection (red CI at pr_checks) is a failure, not a stop.
        conn.execute(
            "UPDATE workflow_run_steps SET gate_type = 'pr_checks', \
             gate_approved_by = 'gate_resolver:pr_checks', gate_feedback = 'CI failed' \
             WHERE id = 'g1'",
            [],
        )
        .unwrap();
        assert_eq!(run_stop_reason(&conn, "r1"), None);
    }

    /// The stop reasons of many runs, read one level at a time for them all (#4495), are those
    /// each run's own lookup finds: a marker, a child's marker, a stopped step, a rejected gate,
    /// none, and a run that isn't there.
    #[test]
    fn run_stop_reasons_match_each_runs_own_lookup() {
        let conn = setup();
        insert_run(&conn, "marker", "wf", "failed", None);
        insert_step(
            &conn,
            "m1",
            "marker",
            "check",
            "script",
            0,
            "2026-01-01T00:00:01Z",
            None,
            Some("exited 1\nconductor-stop: not merged: review is stale"),
        );
        insert_run(&conn, "parent", "parent", "failed", None);
        insert_run(&conn, "child", "child", "failed", None);
        insert_run(&conn, "grandchild", "grandchild", "failed", None);
        insert_step(
            &conn,
            "p1",
            "parent",
            "workflow:child",
            "workflow",
            0,
            "2026-01-01T00:00:01Z",
            Some("child"),
            Some("Sub-workflow 'child' failed"),
        );
        insert_step(
            &conn,
            "c1",
            "child",
            "workflow:grandchild",
            "workflow",
            0,
            "2026-01-01T00:00:02Z",
            Some("grandchild"),
            Some("Sub-workflow 'grandchild' failed"),
        );
        insert_step(
            &conn,
            "g1",
            "grandchild",
            "leaf",
            "script",
            0,
            "2026-01-01T00:00:03Z",
            None,
            Some("conductor-stop: not merged: check failing"),
        );
        insert_run(&conn, "stopped", "wf", "stopped", None);
        crate::test_helpers::insert_test_wf_step(
            &conn,
            "st1",
            "stopped",
            "check-pr-ready",
            "script",
            "stopped",
            0,
            "2026-01-01T00:00:02Z",
            None,
            Some("refused: QA merges release PRs"),
        );
        insert_run(&conn, "rejected", "wf", "failed", None);
        insert_step(
            &conn,
            "r1",
            "rejected",
            "confirm",
            "gate",
            0,
            "2026-01-01T00:00:01Z",
            None,
            None,
        );
        conn.execute(
            "UPDATE workflow_run_steps SET gate_type = 'human_review', gate_approved_by = 'me', \
             gate_feedback = 'not now' WHERE id = 'r1'",
            [],
        )
        .unwrap();
        insert_run(&conn, "plain", "wf", "failed", None);
        insert_step(
            &conn,
            "pl1",
            "plain",
            "leaf",
            "script",
            0,
            "2026-01-01T00:00:01Z",
            None,
            Some("exited 1"),
        );
        let ids: Vec<String> = [
            "marker", "parent", "child", "stopped", "rejected", "plain", "missing", "marker",
        ]
        .map(String::from)
        .to_vec();
        let reasons = run_stop_reasons(&conn, &ids);
        for id in &ids {
            assert_eq!(reasons.get(id).cloned(), run_stop_reason(&conn, id), "{id}");
        }
        assert_eq!(reasons.len(), 5, "{reasons:?}");
        assert!(run_stop_reasons(&conn, &[]).is_empty());
    }

    #[test]
    fn refusal_in_reads_only_the_reserved_prefix() {
        assert_eq!(
            refusal_in("refused: QA merges release PRs").as_deref(),
            Some("QA merges release PRs")
        );
        assert_eq!(refusal_in("refused:   "), None);
        assert_eq!(refusal_in("not merged: refused: x"), None);
        assert_eq!(refusal_in("refusedx"), None);
    }

    #[test]
    fn a_stopped_run_with_a_refused_reason_has_the_refused_field() {
        let conn = setup();
        insert_run(
            &conn,
            "r1",
            "verify-and-merge",
            "stopped",
            Some("refused: QA merges release PRs"),
        );
        let run = get_run(&conn, "r1");
        assert_eq!(
            run.refused,
            Some(crate::workflow::RunRefusal {
                reason: "QA merges release PRs".into()
            })
        );
        assert_eq!(
            run.stop_reason.as_deref(),
            Some("refused: QA merges release PRs")
        );
        let json = serde_json::to_value(&run).unwrap();
        assert_eq!(json["refused"]["reason"], "QA merges release PRs");
    }

    #[test]
    fn another_stopped_run_has_no_refused_field() {
        let conn = setup();
        insert_run(
            &conn,
            "r1",
            "verify-and-merge",
            "stopped",
            Some("not merged: verification failed: x"),
        );
        let run = get_run(&conn, "r1");
        assert_eq!(run.refused, None);
        let json = serde_json::to_value(&run).unwrap();
        assert!(json.get("refused").is_none(), "{json}");
    }

    #[test]
    fn a_failed_run_never_has_the_refused_field() {
        // A legacy `conductor-stop:` line that reads like a refusal still leaves the run
        // `failed`, and only a `stopped` run can be refused.
        let conn = setup();
        insert_run(
            &conn,
            "r1",
            "verify-and-merge",
            "failed",
            Some("refused: x"),
        );
        insert_step(
            &conn,
            "s1",
            "r1",
            "post-verification",
            "script",
            0,
            "2026-01-01T00:00:01Z",
            None,
            Some("Script 'x' exited with code 1\nconductor-stop: refused: x"),
        );
        let run = get_run(&conn, "r1");
        assert_eq!(run.stop_reason.as_deref(), Some("refused: x"));
        assert_eq!(run.refused, None);
        assert!(serde_json::to_value(&run).unwrap().get("refused").is_none());
    }

    #[test]
    fn a_parent_stopped_by_a_refused_child_is_refused() {
        // runkon gives every ancestor the child's stop reason unchanged.
        let conn = setup();
        insert_run(
            &conn,
            "r1",
            "prepare-merge",
            "stopped",
            Some("refused: QA merges it"),
        );
        insert_run(
            &conn,
            "r2",
            "reverify",
            "stopped",
            Some("refused: QA merges it"),
        );
        crate::test_helpers::insert_test_wf_step(
            &conn,
            "s1",
            "r1",
            "workflow:reverify",
            "workflow",
            "stopped",
            0,
            "2026-01-01T00:00:01Z",
            Some("r2"),
            Some("refused: QA merges it"),
        );
        for id in ["r1", "r2"] {
            assert_eq!(
                get_run(&conn, id).refused.map(|r| r.reason).as_deref(),
                Some("QA merges it"),
                "{id}"
            );
        }
    }

    #[test]
    fn a_stopped_parent_without_an_error_takes_the_refusal_of_its_stopped_step() {
        let conn = setup();
        insert_run(&conn, "r1", "prepare-merge", "stopped", None);
        crate::test_helpers::insert_test_wf_step(
            &conn,
            "s1",
            "r1",
            "post-verification",
            "script",
            "stopped",
            0,
            "2026-01-01T00:00:01Z",
            None,
            Some("refused: QA merges it"),
        );
        assert_eq!(
            get_run(&conn, "r1").refused.map(|r| r.reason).as_deref(),
            Some("QA merges it")
        );
    }

    /// Why each run failed (#4637): the deepest step's error, else the run's own; nothing for a run
    /// that didn't fail, or gave no reason.
    #[test]
    fn run_errors_give_the_deepest_reason_of_each_failed_run() {
        let conn = setup();
        let call = |run: &str, child: &str| {
            insert_step(
                &conn,
                &format!("{run}-call"),
                run,
                "workflow:verify",
                "workflow",
                0,
                "2026-01-01T00:00:01Z",
                Some(child),
                Some("child failed"),
            );
        };
        insert_run(&conn, "deep", "wf", "failed", Some("own"));
        call("deep", "deep-child");
        insert_run(&conn, "deep-child", "verify", "failed", None);
        insert_step(
            &conn,
            "leaf",
            "deep-child",
            "tests",
            "script",
            0,
            "2026-01-01T00:00:02Z",
            None,
            Some("2 tests\n  failed"),
        );
        // The child ended without a failed step.
        insert_run(&conn, "childless", "wf", "failed", Some("own"));
        call("childless", "cancelled-child");
        insert_run(
            &conn,
            "cancelled-child",
            "verify",
            "cancelled",
            Some("stopped by hand"),
        );
        insert_run(&conn, "stepless", "wf", "failed", Some("lost its engine"));
        insert_run(&conn, "stopped", "wf", "stopped", Some("not released"));
        insert_run(&conn, "resume", "wf", "needs_resume", Some("interrupted"));
        insert_run(&conn, "silent", "wf", "failed", None);
        insert_run(&conn, "done", "wf", "completed", Some("old"));

        let ids = [
            "deep",
            "childless",
            "stepless",
            "stopped",
            "resume",
            "silent",
            "done",
        ];
        let runs: Vec<_> = ids.iter().map(|id| get_run(&conn, id)).collect();
        let refs: Vec<&ConductorWorkflowRun> = runs.iter().collect();
        let got = run_errors(&conn, &refs).unwrap();
        let want = HashMap::from(
            [
                ("deep", "2 tests failed"),
                ("childless", "stopped by hand"),
                ("stepless", "lost its engine"),
                ("stopped", "not released"),
                ("resume", "interrupted"),
            ]
            .map(|(id, error)| (id.to_string(), error.to_string())),
        );
        assert_eq!(got, want);
    }
}
