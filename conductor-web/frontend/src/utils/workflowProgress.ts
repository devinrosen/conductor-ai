import type { WorkflowRun, WorkflowRunStep } from "../api/types";
import { formatDuration } from "./agentStats";

/** Format step progress like "Step 3/7" or just the step name if totals are missing. */
export function formatStepProgress(run: WorkflowRun): string | null {
  if (!run.current_step) return null;
  if (run.total_steps) {
    return `Step ${run.current_step}/${run.total_steps}`;
  }
  return run.current_step_name ?? null;
}

/** Format iteration info like "iter 2/10" for do-while loops. */
export function formatIteration(run: WorkflowRun): string | null {
  if (run.current_iteration == null || run.current_iteration === 0) return null;
  const iter = run.current_iteration;
  if (run.max_iterations) {
    return `iter ${iter}/${run.max_iterations}`;
  }
  return `iter ${iter}`;
}

/**
 * "attempt x of up to y" labels for a step that can run more than once, or null for a
 * run-once step. `short` is "2/3" (plus " · retry 2/2"), `long` is "2 of up to 3"
 * (plus ", retry 2 of 2").
 */
export function attemptLabel(
  step: Pick<WorkflowRunStep, "attempt" | "max_attempts" | "retry_attempt" | "max_retry_attempts">,
): { short: string; long: string } | null {
  if (step.attempt == null || step.max_attempts == null) return null;
  let short = `${step.attempt}/${step.max_attempts}`;
  let long = `${step.attempt} of up to ${step.max_attempts}`;
  if (step.retry_attempt != null && step.max_retry_attempts != null) {
    short += ` · retry ${step.retry_attempt}/${step.max_retry_attempts}`;
    long += `, retry ${step.retry_attempt} of ${step.max_retry_attempts}`;
  }
  return { short, long };
}

/** Clean step name for display — strip "workflow:" prefix (redundant sub-workflow calls). */
function displayStepName(name: string): string | null {
  if (name.startsWith("workflow:")) return null;
  return name;
}

/** Build a compact progress string combining step + iteration + step name. */
export function formatWorkflowProgress(run: WorkflowRun): string | null {
  const parts: string[] = [];
  const step = formatStepProgress(run);
  if (step) parts.push(step);
  const iter = formatIteration(run);
  if (iter) parts.push(iter);
  if (run.current_step_name) {
    const name = displayStepName(run.current_step_name);
    if (name) parts.push(name);
  }
  if (run.estimated_remaining_ms != null && run.estimated_remaining_ms > 0) {
    if (run.estimated_remaining_low_ms != null && run.estimated_remaining_high_ms != null
        && run.estimate_confidence !== "low"
        && run.estimated_remaining_low_ms !== run.estimated_remaining_high_ms) {
      parts.push(`~${formatDuration(run.estimated_remaining_low_ms)}-${formatDuration(run.estimated_remaining_high_ms)} left`);
    } else {
      parts.push(`~${formatDuration(run.estimated_remaining_ms)} left`);
    }
  }
  return parts.length > 0 ? parts.join(" \u00b7 ") : null;
}
