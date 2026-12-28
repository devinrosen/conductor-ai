use crate::agent::{AgentRun, AgentRunStatus};
use crate::workflow::types::ConductorWorkflowRun;
use crate::workflow::{WorkflowRunStatus, SMOKE_REASON_PREFIX};

use crate::session::hook::RUNTIME_INTERACTIVE;

use super::parse_target_label;

/// A workflow run that freshly transitioned to a terminal state.
pub struct WorkflowTerminalTransition {
    pub run_id: String,
    pub workflow_name: String,
    pub target_label: Option<String>,
    pub succeeded: bool,
    pub parent_workflow_run_id: Option<String>,
    pub repo_slug: String,
    pub branch: String,
    pub duration_ms: Option<u64>,
    pub error: Option<String>,
    pub repo_id: Option<String>,
    pub worktree_id: Option<String>,
}

/// Detect workflow runs that have freshly transitioned to a terminal status.
///
/// `seen` is updated in-place, stale entries are pruned, and `initialized`
/// prevents spurious notifications on the first call.
pub fn detect_workflow_terminal_transitions<'a>(
    runs: impl Iterator<Item = &'a ConductorWorkflowRun>,
    seen: &mut std::collections::HashMap<String, WorkflowRunStatus>,
    initialized: &mut bool,
) -> Vec<WorkflowTerminalTransition> {
    let runs: Vec<_> = runs.collect();
    let mut transitions = Vec::new();

    for run in &runs {
        // Sub-workflow notifications are suppressed — failures propagate to the root run.
        if run.parent_workflow_run_id.is_some() {
            seen.insert(run.id.clone(), run.status.clone());
            continue;
        }

        // A stopped run (#3747) is terminal; the event builder reads its stop reason.
        let now_terminal = matches!(
            run.status,
            WorkflowRunStatus::Completed | WorkflowRunStatus::Failed | WorkflowRunStatus::Stopped
        );
        if *initialized {
            let prev_status = seen.get(&run.id);
            let status_changed = prev_status.map(|s| s != &run.status).unwrap_or(true);
            if now_terminal && status_changed {
                let succeeded = matches!(run.status, WorkflowRunStatus::Completed);
                // Parse repo_slug/branch from target_label (format: "repo_slug/branch")
                let (repo_slug, branch) = {
                    let (r, b) = parse_target_label(run.target_label.as_deref());
                    (r.to_string(), b.to_string())
                };
                let duration_ms = run.total_duration_ms.map(|ms| ms as u64);
                let error = if !succeeded { run.error.clone() } else { None };
                transitions.push(WorkflowTerminalTransition {
                    run_id: run.id.clone(),
                    workflow_name: run.display_name().to_string(),
                    target_label: run.target_label.clone(),
                    succeeded,
                    parent_workflow_run_id: run.parent_workflow_run_id.clone(),
                    repo_slug,
                    branch,
                    duration_ms,
                    error,
                    repo_id: run.repo_id.clone(),
                    worktree_id: run.worktree_id.clone(),
                });
            }
        }
        seen.insert(run.id.clone(), run.status.clone());
    }

    *initialized = true;

    // Prune stale entries to prevent unbounded growth
    let current_ids: std::collections::HashSet<&str> = runs.iter().map(|r| r.id.as_str()).collect();
    seen.retain(|id, _| current_ids.contains(id.as_str()));

    transitions
}

/// An agent run that freshly transitioned to a terminal state.
pub struct AgentTerminalTransition {
    pub run_id: String,
    pub worktree_slug: Option<String>,
    pub succeeded: bool,
    pub error_msg: Option<String>,
    pub repo_slug: String,
    pub branch: String,
    pub duration_ms: Option<u64>,
}

/// The text an agent run stopped at its turn limit fails with (`turn_cap_reached: N turns`).
const TURN_CAP_PREFIX: &str = "turn_cap_reached:";

/// Whether `run` is a workflow step's agent run that failed because it reached its turn limit.
pub(crate) fn is_step_turn_limit_stop(run: &AgentRun) -> bool {
    run.status == AgentRunStatus::Failed
        && run.parent_run_id.is_some()
        && run
            .result_text
            .as_deref()
            .is_some_and(|t| t.trim_start().starts_with(TURN_CAP_PREFIX))
}

/// Detect agent runs that have freshly transitioned to a terminal status.
///
/// Works identically to `detect_new_terminal_transitions` for workflow runs:
/// `seen` is updated in-place, stale entries are pruned, and `initialized`
/// prevents spurious notifications on the first call.
///
/// `runs` is an iterator of `(worktree_slug, &AgentRun)` pairs.
pub fn detect_agent_terminal_transitions<'a>(
    runs: impl Iterator<Item = (Option<&'a str>, &'a AgentRun)>,
    seen: &mut std::collections::HashMap<String, AgentRunStatus>,
    initialized: &mut bool,
) -> Vec<AgentTerminalTransition> {
    let runs: Vec<_> = runs.collect();
    let mut transitions = Vec::new();

    for (slug, run) in &runs {
        let now_terminal = matches!(
            run.status,
            AgentRunStatus::Completed | AgentRunStatus::Failed | AgentRunStatus::Cancelled
        );
        if *initialized {
            let prev = seen.get(&run.id);
            let changed = prev.map(|s| s != &run.status).unwrap_or(true);
            if now_terminal && changed {
                let succeeded = run.status == AgentRunStatus::Completed;
                // An interactive session "completes" when the developer closes it, which
                // they already know. Failures (reaped sessions) still notify.
                if succeeded && run.runtime == RUNTIME_INTERACTIVE {
                    seen.insert(run.id.clone(), run.status);
                    continue;
                }
                // A smoke (`validate --dry-run`) ends its driving agent run cancelled on
                // purpose; that is neither a failure nor worth a notification.
                if run.status == AgentRunStatus::Cancelled
                    && run
                        .result_text
                        .as_deref()
                        .is_some_and(|t| t.starts_with(SMOKE_REASON_PREFIX))
                {
                    seen.insert(run.id.clone(), run.status);
                    continue;
                }
                // A workflow step's agent stopped at its turn limit (#4089): the engine goes on
                // in a new attempt, and a second stop in a row fails the run, which notifies.
                if is_step_turn_limit_stop(run) {
                    seen.insert(run.id.clone(), run.status);
                    continue;
                }
                let duration_ms = run.duration_ms.map(|ms| ms as u64);
                transitions.push(AgentTerminalTransition {
                    run_id: run.id.clone(),
                    worktree_slug: slug.map(|s| s.to_string()),
                    succeeded,
                    error_msg: if !succeeded {
                        run.result_text.clone()
                    } else {
                        None
                    },
                    repo_slug: String::new(),
                    branch: String::new(),
                    duration_ms,
                });
            }
        }
        seen.insert(run.id.clone(), run.status);
    }

    *initialized = true;

    // Prune stale entries to prevent unbounded growth
    let current_ids: std::collections::HashSet<&str> =
        runs.iter().map(|(_, r)| r.id.as_str()).collect();
    seen.retain(|id, _| current_ids.contains(id.as_str()));

    transitions
}
