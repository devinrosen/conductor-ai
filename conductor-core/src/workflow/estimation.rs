//! Hybrid workflow time estimation.
//!
//! Blends two signal sources to estimate total workflow duration:
//! 1. **LLM estimate** — `estimated_minutes` from a plan step's structured output.
//! 2. **Historical data** — start-to-end times of past completed runs of the same workflow.
//!
//! The time left in a run comes from how long past completed runs took from the same step to
//! their end ([`run_remaining_estimate`]), so it covers steps that haven't started yet.
//!
//! Every time is working time: the waits that `run_figures` leaves out of a run's working time
//! (for a person, a pool place, an outside source, a usage limit or a resume) don't count, neither
//! in the past runs nor in the time the live run has spent so far. The one exception is the usual
//! time of a step ([`WorkflowHistory::step_estimates`]): it counts the step's own waits for an
//! outside source, such as a step's wait for CI, because that wait is what the step does.
//!
//! The history of a run is that of its workflow in its own repo: another repo's times say nothing
//! about it.
//!
//! All functions are pure (no DB, no async) — callers fetch data and pass it in.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use runkon_stats::{median, percentile, Interval, Trust};
use serde::Serialize;

use super::working_time::working_ms;
use super::WorkflowRunStep;
use super::WorkflowStepStatus;

// ── Types ────────────────────────────────────────────────────────────

/// Confidence level for a time estimate, derived from sample size and variance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum Confidence {
    High,
    Medium,
    Low,
}

/// A time estimate with confidence bounds.
#[derive(Debug, Clone, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct Estimate {
    /// Best-guess duration in milliseconds.
    pub point_ms: i64,
    /// Lower bound (p25) in milliseconds.
    pub low_ms: i64,
    /// Upper bound (p75) in milliseconds.
    pub high_ms: i64,
    /// Confidence level based on sample size and variance.
    pub confidence: Confidence,
}

/// Result of a live remaining-time computation.
#[derive(Debug, Clone, Serialize)]
pub struct LiveEstimate {
    pub remaining_ms: i64,
    pub low_remaining_ms: i64,
    pub high_remaining_ms: i64,
    pub confidence: Confidence,
}

/// Per-step estimates keyed by step name.
pub type StepEstimates = HashMap<String, Estimate>;

/// Past completed runs that step estimates and the time left are built from.
pub(crate) const HISTORY_RUN_LIMIT: usize = 20;
/// The newest of those runs that the whole-run duration estimate is built from.
const DURATION_RUN_LIMIT: usize = 15;

/// One workflow's past completed runs, as the estimates use them.
///
/// Load it with [`load_workflow_history`](super::load_workflow_history).
#[derive(Debug, Clone, Default)]
pub struct WorkflowHistory {
    timelines: Vec<CompletedRunTimeline>,
    /// From each step's [`TimelineStep::duration_ms`].
    step_estimates: StepEstimates,
    /// From each step's working time, for the time left in a run.
    working_step_estimates: StepEstimates,
    run_durations_ms: Vec<i64>,
}

/// The time estimates for one in-progress run.
#[derive(Debug, Clone)]
pub struct RunEstimate {
    /// How long the whole run is expected to take.
    pub whole_run: Option<Estimate>,
    /// The time left in the run.
    pub remaining: Option<LiveEstimate>,
}

impl WorkflowHistory {
    /// Build the history from completed runs, newest first.
    pub fn from_timelines(timelines: Vec<CompletedRunTimeline>) -> Self {
        let estimates = |duration: fn(&TimelineStep) -> i64| {
            let mut step_durations: HashMap<String, Vec<i64>> = HashMap::new();
            for step in timelines.iter().flat_map(|run| &run.steps) {
                let duration = duration(step);
                if duration > 0 {
                    step_durations
                        .entry(step.step_name.clone())
                        .or_default()
                        .push(duration);
                }
            }
            estimate_all_steps(&step_durations)
        };
        Self {
            step_estimates: estimates(|step| step.duration_ms),
            working_step_estimates: estimates(|step| step.ended_ms - step.started_ms),
            run_durations_ms: timelines
                .iter()
                .take(DURATION_RUN_LIMIT)
                .map(|run| run.ended_ms)
                .collect(),
            timelines,
        }
    }

    /// The completed runs it was built from, newest first.
    #[cfg(test)]
    pub(crate) fn timelines(&self) -> &[CompletedRunTimeline] {
        &self.timelines
    }

    /// Per-step estimates from these runs: the usual time from a step's start to its end, with
    /// its own waits for an outside source and without other waits.
    pub fn step_estimates(&self) -> &StepEstimates {
        &self.step_estimates
    }

    /// Estimate the whole duration and the time left of a run that has recorded `steps` and waited
    /// during `waits` ([`load_run_waits`](super::load_run_waits)). Both leave every wait out, the
    /// past runs' waits for an outside source too.
    pub fn estimate_run(
        &self,
        steps: &[WorkflowRunStep],
        llm_estimate_ms: Option<i64>,
        started_at: &str,
        waits: &[Interval],
    ) -> RunEstimate {
        let whole_run = estimate_with_confidence(llm_estimate_ms, &self.run_durations_ms);
        let remaining = run_remaining_estimate(
            steps,
            &self.timelines,
            &self.working_step_estimates,
            whole_run.as_ref(),
            started_at,
            waits,
        );
        RunEstimate {
            whole_run,
            remaining,
        }
    }
}

/// When each step of one past completed run ran. Offsets are milliseconds of working time since
/// the run's `started_at`: a wait moves nothing forward, so steps on both sides of one touch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompletedRunTimeline {
    /// When the run ended.
    pub ended_ms: i64,
    /// The run's completed steps, ordered by start.
    pub steps: Vec<TimelineStep>,
}

/// One completed step of a [`CompletedRunTimeline`], with its offsets in working time. A step that
/// only waited, such as a gate for a person, starts and ends at the same one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TimelineStep {
    pub step_name: String,
    pub started_ms: i64,
    pub ended_ms: i64,
    /// The time from the step's start to its end, with its own waits for an outside source and
    /// without other waits. A step that waited for CI took that long, though its working time is
    /// next to nothing.
    pub duration_ms: i64,
}

// ── Workflow-level estimation (v1) ───────────────────────────────────

/// Compute the estimated total workflow duration in milliseconds.
///
/// Blending strategy based on amount of historical data:
/// - **0 completed runs** → LLM estimate only
/// - **1–2 runs** → LLM estimate if available, else historical median
/// - **3–9 runs** → 40% LLM + 60% historical median
/// - **10+ runs** → historical median only
///
/// Returns `None` when neither signal is available.
pub fn estimate_duration_ms(
    llm_estimate_ms: Option<i64>,
    historical_durations_ms: &[i64],
) -> Option<i64> {
    let historical_median = median(&sorted(historical_durations_ms));
    let n = historical_durations_ms.len();

    match n {
        0 => llm_estimate_ms,
        1..=2 => llm_estimate_ms.or(historical_median),
        3..=9 => {
            let med = historical_median?;
            match llm_estimate_ms {
                Some(llm) => Some((0.4 * llm as f64 + 0.6 * med as f64) as i64),
                None => Some(med),
            }
        }
        _ => historical_median,
    }
}

/// Like [`estimate_duration_ms`] but returns an [`Estimate`] with confidence bounds.
pub fn estimate_with_confidence(
    llm_estimate_ms: Option<i64>,
    historical_durations_ms: &[i64],
) -> Option<Estimate> {
    let point = estimate_duration_ms(llm_estimate_ms, historical_durations_ms)?;
    let n = historical_durations_ms.len();

    if n < 3 {
        // Not enough data for meaningful bounds — use ±30% heuristic.
        let margin = (point as f64 * 0.3) as i64;
        return Some(Estimate {
            point_ms: point,
            low_ms: (point - margin).max(0),
            high_ms: point + margin,
            confidence: Confidence::Low,
        });
    }

    let sorted = sorted(historical_durations_ms);
    let p25 = percentile(&sorted, 25)?;
    let p75 = percentile(&sorted, 75)?;
    let confidence = compute_confidence(n, historical_durations_ms);

    Some(Estimate {
        point_ms: point,
        low_ms: p25,
        high_ms: p75,
        confidence,
    })
}

/// Compute estimated remaining milliseconds for an in-progress run that waited during `waits`.
///
/// Returns 0 when its working time already exceeds the estimate.
pub fn estimated_remaining_ms(
    estimated_total_ms: i64,
    started_at: &str,
    waits: &[Interval],
) -> i64 {
    estimated_remaining_ms_at(estimated_total_ms, started_at, waits, Utc::now())
}

fn estimated_remaining_ms_at(
    estimated_total_ms: i64,
    started_at: &str,
    waits: &[Interval],
    now: DateTime<Utc>,
) -> i64 {
    match parse_timestamp(started_at) {
        Some(start) => (estimated_total_ms - elapsed_ms(start, waits, now)).max(0),
        None => 0,
    }
}

/// Extract the LLM's `estimated_minutes` from workflow run steps.
///
/// Scans steps for the first completed step whose `structured_output` JSON
/// contains an `estimated_minutes` numeric field. Converts minutes → milliseconds.
pub fn extract_llm_estimate_ms(steps: &[WorkflowRunStep]) -> Option<i64> {
    for step in steps {
        if let Some(ref json_str) = step.structured_output {
            if let Ok(val) = serde_json::from_str::<serde_json::Value>(json_str) {
                if let Some(minutes) = val.get("estimated_minutes").and_then(|v| v.as_f64()) {
                    return Some((minutes * 60_000.0) as i64);
                }
            }
        }
    }
    None
}

// ── Per-step estimation (v2) ─────────────────────────────────────────

/// Build per-step estimates for all steps in a workflow using historical data.
///
/// `step_histories` is keyed by `step_name → Vec<duration_ms>` from past completed runs.
pub fn estimate_all_steps(step_histories: &HashMap<String, Vec<i64>>) -> StepEstimates {
    let mut result = HashMap::new();
    for (step_name, durations) in step_histories {
        if let Some(est) = estimate_with_confidence(None, durations) {
            result.insert(step_name.clone(), est);
        }
    }
    result
}

/// Sum the per-step estimates of the incomplete steps that already have a row.
///
/// This is **not** the time left in the run: a step that hasn't started usually has no row, so
/// it adds nothing. Use [`run_remaining_estimate`] for the whole run.
///
/// - **Completed/Skipped/Failed** steps contribute 0 (already done).
/// - **Running** steps contribute `max(0, estimate - elapsed)`, without the time in `waits`.
/// - **Pending/Waiting** steps contribute the full estimate.
///
/// Returns `None` when no step has an estimate.
pub fn live_remaining_estimate(
    steps: &[WorkflowRunStep],
    step_estimates: &StepEstimates,
    waits: &[Interval],
) -> Option<LiveEstimate> {
    live_remaining_estimate_at(steps, step_estimates, waits, Utc::now())
}

fn live_remaining_estimate_at(
    steps: &[WorkflowRunStep],
    step_estimates: &StepEstimates,
    waits: &[Interval],
    now: DateTime<Utc>,
) -> Option<LiveEstimate> {
    let mut remaining_point: i64 = 0;
    let mut remaining_low: i64 = 0;
    let mut remaining_high: i64 = 0;
    let mut has_any = false;
    let mut contributing_confidences: Vec<Confidence> = Vec::new();

    for step in steps {
        match step.status {
            WorkflowStepStatus::Completed
            | WorkflowStepStatus::Skipped
            | WorkflowStepStatus::Failed
            | WorkflowStepStatus::Stopped
            | WorkflowStepStatus::TimedOut => continue,

            WorkflowStepStatus::Running => {
                if let Some(est) = step_estimates.get(&step.step_name) {
                    let elapsed = step
                        .started_at
                        .as_deref()
                        .and_then(parse_timestamp)
                        .map_or(0, |start| elapsed_ms(start, waits, now));
                    remaining_point += (est.point_ms - elapsed).max(0);
                    remaining_low += (est.low_ms - elapsed).max(0);
                    remaining_high += (est.high_ms - elapsed).max(0);
                    contributing_confidences.push(est.confidence);
                    has_any = true;
                }
            }

            WorkflowStepStatus::Pending | WorkflowStepStatus::Waiting => {
                if let Some(est) = step_estimates.get(&step.step_name) {
                    remaining_point += est.point_ms;
                    remaining_low += est.low_ms;
                    remaining_high += est.high_ms;
                    contributing_confidences.push(est.confidence);
                    has_any = true;
                }
            }
        }
    }

    if !has_any {
        return None;
    }

    // Aggregate confidence: worst across only the steps that contributed to remaining time.
    let worst = contributing_confidences
        .iter()
        .copied()
        .min_by_key(|c| match c {
            Confidence::Low => 0,
            Confidence::Medium => 1,
            Confidence::High => 2,
        })
        .unwrap_or(Confidence::Low);

    Some(LiveEstimate {
        remaining_ms: remaining_point,
        low_remaining_ms: remaining_low,
        high_remaining_ms: remaining_high,
        confidence: worst,
    })
}

// ── Whole-run remaining time (v3) ────────────────────────────────────

/// Estimate the time left in a whole run, including the steps that haven't started.
///
/// Prefers how long past completed runs (`timelines`) took from the run's current step to their
/// end. Without that history (no step has started, or the step is new or renamed), it returns the
/// larger of:
/// - `whole_run` less the time since `started_at`, without the time in `waits`;
/// - the recorded steps' estimate ([`live_remaining_estimate`]), with `Low` confidence because it
///   misses the steps that haven't started.
///
/// The point and both bounds always come from the same source, so they cover the same steps.
/// Returns `None` when nothing is known.
pub fn run_remaining_estimate(
    steps: &[WorkflowRunStep],
    timelines: &[CompletedRunTimeline],
    step_estimates: &StepEstimates,
    whole_run: Option<&Estimate>,
    started_at: &str,
    waits: &[Interval],
) -> Option<LiveEstimate> {
    run_remaining_estimate_at(
        steps,
        timelines,
        step_estimates,
        whole_run,
        started_at,
        waits,
        Utc::now(),
    )
}

fn run_remaining_estimate_at(
    steps: &[WorkflowRunStep],
    timelines: &[CompletedRunTimeline],
    step_estimates: &StepEstimates,
    whole_run: Option<&Estimate>,
    started_at: &str,
    waits: &[Interval],
    now: DateTime<Utc>,
) -> Option<LiveEstimate> {
    if let Some(est) = remaining_from_history(steps, timelines, waits, now) {
        return Some(est);
    }

    let left_of = |total_ms| estimated_remaining_ms_at(total_ms, started_at, waits, now);
    let whole = whole_run.map(|est| LiveEstimate {
        remaining_ms: left_of(est.point_ms),
        // A point blended with the LLM estimate can fall outside the historical p25-p75.
        low_remaining_ms: left_of(est.low_ms.min(est.point_ms)),
        high_remaining_ms: left_of(est.high_ms.max(est.point_ms)),
        confidence: est.confidence,
    });
    let recorded =
        live_remaining_estimate_at(steps, step_estimates, waits, now).map(|est| LiveEstimate {
            confidence: Confidence::Low,
            ..est
        });

    match (whole, recorded) {
        (Some(whole), Some(recorded)) if recorded.remaining_ms > whole.remaining_ms => {
            Some(recorded)
        }
        (whole, recorded) => whole.or(recorded),
    }
}

/// Estimate the time left from how long past completed runs took from the same step to their end.
///
/// Each past run that has the current step gives one sample: what is left of that step, plus
/// everything that came after it. Loops, skipped steps and gaps count as they really happened.
/// Returns `None` when no step has started or no past run has the current step.
fn remaining_from_history(
    steps: &[WorkflowRunStep],
    timelines: &[CompletedRunTimeline],
    waits: &[Interval],
    now: DateTime<Utc>,
) -> Option<LiveEstimate> {
    // Skipped and pending steps have no `started_at`.
    let mut started: Vec<(DateTime<Utc>, &WorkflowRunStep)> = steps
        .iter()
        .filter_map(|s| Some((parse_timestamp(s.started_at.as_deref()?)?, s)))
        .collect();
    started.sort_by_key(|(start, _)| *start);

    let anchor_idx = started
        .iter()
        .rposition(|(_, s)| matches!(s.status, WorkflowStepStatus::Running))
        .or_else(|| started.len().checked_sub(1))?;
    let (anchor_start, anchor) = started[anchor_idx];

    // Step names repeat (loop bodies, shared scripts), so match the same occurrence.
    let occurrence = started[..=anchor_idx]
        .iter()
        .filter(|(_, s)| s.step_name == anchor.step_name)
        .count();
    // `None` once the step has finished: only what follows it is left.
    let elapsed_in_step = match anchor.status {
        WorkflowStepStatus::Running | WorkflowStepStatus::Waiting | WorkflowStepStatus::Pending => {
            Some(elapsed_ms(anchor_start, waits, now))
        }
        WorkflowStepStatus::Completed
        | WorkflowStepStatus::Skipped
        | WorkflowStepStatus::Failed
        | WorkflowStepStatus::Stopped
        | WorkflowStepStatus::TimedOut => None,
    };

    let samples: Vec<i64> = timelines
        .iter()
        .filter_map(|run| {
            // The matching occurrence, or the last one when the past run has fewer.
            let step = run
                .steps
                .iter()
                .filter(|s| s.step_name == anchor.step_name)
                .take(occurrence)
                .last()?;
            let tail = (run.ended_ms - step.ended_ms).max(0);
            // An overrunning step uses up only its own time, never the tail's.
            let in_step = elapsed_in_step.map_or(0, |elapsed| {
                (step.ended_ms - step.started_ms - elapsed).max(0)
            });
            Some(in_step + tail)
        })
        .collect();

    estimate_with_confidence(None, &samples).map(|est| LiveEstimate {
        remaining_ms: est.point_ms,
        low_remaining_ms: est.low_ms,
        high_remaining_ms: est.high_ms,
        confidence: est.confidence,
    })
}

// ── Helpers ──────────────────────────────────────────────────────────

fn parse_timestamp(s: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|t| t.with_timezone(&Utc))
}

/// Milliseconds from `start` to `now` without the time in `waits`, or 0 when `start` is in the
/// future.
fn elapsed_ms(start: DateTime<Utc>, waits: &[Interval], now: DateTime<Utc>) -> i64 {
    working_ms(Interval::new(start, now), waits)
}

fn sorted(values: &[i64]) -> Vec<i64> {
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    sorted
}

/// The sample counts from which an estimate has medium and high confidence.
const CONFIDENCE_BANDS: (usize, usize) = (3, 10);

/// Determine confidence from the sample count, and from the coefficient of variation: a wide
/// spread never gives high confidence.
fn compute_confidence(n: usize, values: &[i64]) -> Confidence {
    match Trust::from_samples(n, CONFIDENCE_BANDS, true) {
        Trust::Low => return Confidence::Low,
        Trust::Medium => return Confidence::Medium,
        Trust::High => {}
    }
    let mean = values.iter().sum::<i64>() as f64 / n as f64;
    if mean <= 0.0 {
        return Confidence::Medium;
    }
    let variance = values
        .iter()
        .map(|v| {
            let d = *v as f64 - mean;
            d * d
        })
        .sum::<f64>()
        / n as f64;
    let cv = variance.sqrt() / mean;
    if cv < 0.3 {
        Confidence::High
    } else {
        Confidence::Medium
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── v1 tests ─────────────────────────────────────────────────────

    #[test]
    fn test_estimate_no_data() {
        assert_eq!(estimate_duration_ms(None, &[]), None);
    }

    #[test]
    fn test_estimate_llm_only() {
        assert_eq!(estimate_duration_ms(Some(600_000), &[]), Some(600_000));
    }

    #[test]
    fn test_estimate_few_runs_prefers_llm() {
        // 1-2 runs: LLM preferred over historical
        assert_eq!(
            estimate_duration_ms(Some(600_000), &[900_000]),
            Some(600_000)
        );
    }

    #[test]
    fn test_estimate_few_runs_falls_back_to_historical() {
        // 1-2 runs, no LLM: use historical median
        assert_eq!(estimate_duration_ms(None, &[900_000]), Some(900_000));
    }

    #[test]
    fn test_estimate_blend_3_runs() {
        // 3-9 runs: 40% LLM + 60% historical median
        let llm = 600_000i64;
        let hist = vec![800_000, 900_000, 1_000_000]; // median = 900_000
        let expected = (0.4 * 600_000.0 + 0.6 * 900_000.0) as i64; // 780_000
        assert_eq!(estimate_duration_ms(Some(llm), &hist), Some(expected));
    }

    #[test]
    fn test_estimate_blend_no_llm() {
        // 3-9 runs, no LLM: historical median only
        let hist = vec![800_000, 900_000, 1_000_000];
        assert_eq!(estimate_duration_ms(None, &hist), Some(900_000));
    }

    #[test]
    fn test_estimate_historical_only_10_plus() {
        // 10+ runs: historical median, LLM ignored
        let hist: Vec<i64> = (1..=12).map(|i| i * 100_000).collect(); // median 600_000
        let result = estimate_duration_ms(Some(1), &hist);
        assert_eq!(result, median(&hist));
    }

    #[test]
    fn test_remaining_basic() {
        // A start time 5 minutes before now, of a 10-minute estimate: 5 minutes remain.
        let now = crate::test_helpers::t0();
        let start = (now - chrono::Duration::minutes(5)).to_rfc3339();
        assert_eq!(
            estimated_remaining_ms_at(600_000, &start, &[], now),
            300_000
        );
    }

    #[test]
    fn test_remaining_exceeded() {
        let now = crate::test_helpers::t0();
        let start = (now - chrono::Duration::minutes(20)).to_rfc3339();
        assert_eq!(estimated_remaining_ms_at(600_000, &start, &[], now), 0);
    }

    #[test]
    fn test_remaining_bad_timestamp() {
        assert_eq!(estimated_remaining_ms(600_000, "not-a-date", &[]), 0);
    }

    #[test]
    fn test_extract_llm_estimate() {
        let steps = vec![
            make_step(None, WorkflowStepStatus::Completed),
            make_step(
                Some(r#"{"estimated_minutes": 15, "summary": "test"}"#),
                WorkflowStepStatus::Completed,
            ),
        ];
        assert_eq!(extract_llm_estimate_ms(&steps), Some(900_000));
    }

    #[test]
    fn test_extract_llm_estimate_missing() {
        let steps = vec![make_step(
            Some(r#"{"summary": "no estimate"}"#),
            WorkflowStepStatus::Completed,
        )];
        assert_eq!(extract_llm_estimate_ms(&steps), None);
    }

    #[test]
    fn test_extract_llm_estimate_no_steps() {
        assert_eq!(extract_llm_estimate_ms(&[]), None);
    }

    // ── v2 tests ─────────────────────────────────────────────────────

    #[test]
    fn test_confidence_low_sample() {
        assert_eq!(compute_confidence(2, &[100, 200]), Confidence::Low);
    }

    #[test]
    fn test_confidence_medium_sample() {
        let vals: Vec<i64> = vec![100, 200, 300, 400, 500];
        assert_eq!(compute_confidence(5, &vals), Confidence::Medium);
    }

    #[test]
    fn test_confidence_high_sample_low_variance() {
        // All values within ~10% of each other → low CV → High confidence
        let vals: Vec<i64> = vec![100, 102, 98, 101, 99, 100, 103, 97, 101, 99];
        assert_eq!(compute_confidence(10, &vals), Confidence::High);
    }

    #[test]
    fn test_confidence_high_sample_high_variance() {
        // Wide spread → high CV → Medium confidence even with 10+ samples
        let vals: Vec<i64> = vec![10, 1000, 20, 900, 50, 800, 30, 700, 40, 600];
        assert_eq!(compute_confidence(10, &vals), Confidence::Medium);
    }

    #[test]
    fn test_estimate_with_confidence_few_samples() {
        let est = estimate_with_confidence(Some(600_000), &[]).unwrap();
        assert_eq!(est.point_ms, 600_000);
        assert_eq!(est.confidence, Confidence::Low);
        assert!(est.low_ms < est.point_ms);
        assert!(est.high_ms > est.point_ms);
    }

    #[test]
    fn test_estimate_with_confidence_enough_samples() {
        let hist = vec![800_000, 850_000, 900_000, 950_000, 1_000_000];
        let est = estimate_with_confidence(None, &hist).unwrap();
        assert_eq!(est.point_ms, 900_000); // median
        assert!(est.low_ms <= est.point_ms);
        assert!(est.high_ms >= est.point_ms);
        assert_eq!(est.confidence, Confidence::Medium);
    }

    #[test]
    fn test_estimate_all_steps() {
        let mut histories = HashMap::new();
        histories.insert("plan".to_string(), vec![60_000, 70_000, 80_000]);
        histories.insert("implement".to_string(), vec![300_000, 400_000, 500_000]);
        let ests = estimate_all_steps(&histories);
        assert!(ests.contains_key("plan"));
        assert!(ests.contains_key("implement"));
        assert_eq!(ests["plan"].point_ms, 70_000);
        assert_eq!(ests["implement"].point_ms, 400_000);
    }

    #[test]
    fn test_live_remaining_completed_steps_ignored() {
        let histories: HashMap<String, Vec<i64>> = [
            ("plan".into(), vec![60_000, 70_000, 80_000]),
            ("implement".into(), vec![300_000, 400_000, 500_000]),
        ]
        .into();
        let step_ests = estimate_all_steps(&histories);

        let steps = vec![
            make_named_step("plan", WorkflowStepStatus::Completed, None),
            make_named_step("implement", WorkflowStepStatus::Pending, None),
        ];
        let live = live_remaining_estimate(&steps, &step_ests, &[]).unwrap();
        // Only "implement" should contribute (plan is completed)
        assert_eq!(live.remaining_ms, step_ests["implement"].point_ms);
    }

    #[test]
    fn test_live_remaining_running_step_subtracts_elapsed() {
        let histories: HashMap<String, Vec<i64>> =
            [("build".into(), vec![120_000, 120_000, 120_000])].into();
        let step_ests = estimate_all_steps(&histories);

        let now = crate::test_helpers::t0();
        let started_1m_ago = (now - chrono::Duration::minutes(1)).to_rfc3339();
        let steps = vec![make_named_step(
            "build",
            WorkflowStepStatus::Running,
            Some(&started_1m_ago),
        )];
        let live = live_remaining_estimate_at(&steps, &step_ests, &[], now).unwrap();
        // 120s estimate - 60s elapsed = 60s remaining
        assert_eq!(live.remaining_ms, 60_000);
    }

    #[test]
    fn test_live_remaining_confidence_only_from_contributing_steps() {
        // Build step_estimates manually so we can control confidence per step.
        let mut step_ests: StepEstimates = HashMap::new();
        step_ests.insert(
            "completed_step".into(),
            Estimate {
                point_ms: 60_000,
                low_ms: 50_000,
                high_ms: 70_000,
                confidence: Confidence::Low, // Low confidence, but step is completed
            },
        );
        step_ests.insert(
            "pending_step".into(),
            Estimate {
                point_ms: 120_000,
                low_ms: 100_000,
                high_ms: 140_000,
                confidence: Confidence::High, // High confidence, and step is pending
            },
        );

        let steps = vec![
            make_named_step("completed_step", WorkflowStepStatus::Completed, None),
            make_named_step("pending_step", WorkflowStepStatus::Pending, None),
        ];
        let live = live_remaining_estimate(&steps, &step_ests, &[]).unwrap();
        // Only "pending_step" contributes — confidence should be High, not Low.
        assert_eq!(live.confidence, Confidence::High);
    }

    #[test]
    fn test_live_remaining_no_estimates() {
        let step_ests = HashMap::new();
        let steps = vec![make_named_step(
            "unknown",
            WorkflowStepStatus::Pending,
            None,
        )];
        assert!(live_remaining_estimate(&steps, &step_ests, &[]).is_none());
    }

    // ── v3 tests ─────────────────────────────────────────────────────

    const MIN: i64 = 60_000;

    fn fixed_now() -> DateTime<Utc> {
        parse_timestamp("2026-01-01T12:00:00Z").unwrap()
    }

    /// A timestamp `min` minutes before [`fixed_now`].
    fn ago(min: i64) -> String {
        (fixed_now() - chrono::Duration::minutes(min)).to_rfc3339()
    }

    /// A past run ending at `ended` minutes, with `(name, start, end)` steps in minutes.
    fn timeline(ended: i64, steps: &[(&str, i64, i64)]) -> CompletedRunTimeline {
        CompletedRunTimeline {
            ended_ms: ended * MIN,
            steps: steps
                .iter()
                .map(|(name, start, end)| TimelineStep {
                    step_name: name.to_string(),
                    started_ms: start * MIN,
                    ended_ms: end * MIN,
                    duration_ms: (end - start) * MIN,
                })
                .collect(),
        }
    }

    fn minutes(point: i64, low: i64, high: i64, confidence: Confidence) -> Estimate {
        Estimate {
            point_ms: point * MIN,
            low_ms: low * MIN,
            high_ms: high * MIN,
            confidence,
        }
    }

    /// `(point, low, high)` in minutes.
    fn as_minutes(est: &LiveEstimate) -> (i64, i64, i64) {
        (
            est.remaining_ms / MIN,
            est.low_remaining_ms / MIN,
            est.high_remaining_ms / MIN,
        )
    }

    #[test]
    fn test_run_remaining_includes_unstarted_steps() {
        // Only the first two steps have rows; past runs also have `review` and `merge`.
        let steps = vec![
            make_named_step("plan", WorkflowStepStatus::Completed, Some(&ago(7))),
            make_named_step("implement", WorkflowStepStatus::Running, Some(&ago(2))),
        ];
        let timelines: Vec<_> = [10, 20, 40]
            .iter()
            .map(|review| {
                timeline(
                    13 + review,
                    &[
                        ("plan", 0, 5),
                        ("implement", 5, 11),
                        ("review", 11, 11 + review),
                        ("merge", 11 + review, 13 + review),
                    ],
                )
            })
            .collect();
        let step_ests: StepEstimates = [(
            "implement".to_string(),
            minutes(6, 6, 6, Confidence::Medium),
        )]
        .into();

        let est = run_remaining_estimate_at(
            &steps,
            &timelines,
            &step_ests,
            Some(&minutes(25, 20, 30, Confidence::Medium)),
            &ago(7),
            &[],
            fixed_now(),
        )
        .unwrap();
        // 4 minutes left in `implement`, then review + 2 minutes of merge.
        assert_eq!(est.remaining_ms, 26 * MIN);
        assert!(
            est.low_remaining_ms > 6 * MIN,
            "low covers later steps: {est:?}"
        );
        assert!(est.low_remaining_ms <= est.remaining_ms);
        assert!(est.remaining_ms <= est.high_remaining_ms);
        assert_eq!(est.confidence, Confidence::Medium);
    }

    #[test]
    fn test_run_remaining_overrunning_step_keeps_tail() {
        let steps = vec![make_named_step(
            "implement",
            WorkflowStepStatus::Running,
            Some(&ago(90)),
        )];
        let timelines = vec![timeline(30, &[("implement", 0, 10)]); 3];
        let est = remaining_from_history(&steps, &timelines, &[], fixed_now()).unwrap();
        assert_eq!(as_minutes(&est), (20, 20, 20));
    }

    #[test]
    fn test_run_remaining_matches_step_occurrence() {
        let twice = timeline(30, &[("check", 0, 2), ("fix", 2, 10), ("check", 10, 12)]);
        let once = timeline(9, &[("check", 0, 2), ("fix", 2, 4)]);
        let first = make_named_step("check", WorkflowStepStatus::Completed, Some(&ago(20)));
        let second = make_named_step("check", WorkflowStepStatus::Running, Some(&ago(0)));
        let remaining = |steps: &[WorkflowRunStep], run: &CompletedRunTimeline| {
            remaining_from_history(steps, std::slice::from_ref(run), &[], fixed_now())
                .unwrap()
                .remaining_ms
                / MIN
        };

        // First pass, finished: everything after the first `check`.
        assert_eq!(remaining(std::slice::from_ref(&first), &twice), 28);
        // Second pass, just started: the second `check` and what follows.
        let both = [first, second];
        assert_eq!(remaining(&both, &twice), 20);
        // A past run with one pass uses its last `check`.
        assert_eq!(remaining(&both, &once), 9);
    }

    #[test]
    fn test_run_remaining_anchors_on_running_step_over_later_finished_one() {
        // Parallel block: `a` is still running, `b` started after it and has finished.
        let steps = vec![
            make_named_step("a", WorkflowStepStatus::Running, Some(&ago(10))),
            make_named_step("b", WorkflowStepStatus::Completed, Some(&ago(5))),
        ];
        let timelines = vec![timeline(30, &[("a", 0, 20), ("b", 5, 8)]); 3];
        let est = remaining_from_history(&steps, &timelines, &[], fixed_now()).unwrap();
        // 10 minutes left in `a`, then its 10-minute tail. Anchoring on `b` would give 22.
        assert_eq!(as_minutes(&est), (20, 20, 20));
    }

    #[test]
    fn test_history_derives_step_estimates_and_limits_run_durations() {
        // Newest first: the runs past the duration limit are much longer.
        let mut timelines = vec![timeline(10, &[("plan", 0, 4), ("instant", 4, 4)]); 15];
        timelines.extend(vec![timeline(100, &[("plan", 0, 4)]); 5]);
        let history = WorkflowHistory::from_timelines(timelines);

        assert_eq!(history.step_estimates()["plan"].point_ms, 4 * MIN);
        assert!(!history.step_estimates().contains_key("instant"));

        let est = history.estimate_run(&[], None, "not-a-timestamp", &[]);
        let whole = est.whole_run.unwrap();
        assert_eq!((whole.point_ms, whole.high_ms), (10 * MIN, 10 * MIN));
        assert_eq!(est.remaining.unwrap().remaining_ms, 0);
    }

    #[test]
    fn test_history_step_estimates_count_the_steps_duration_and_the_time_left_its_working_time() {
        // `checks` works a minute and waits nine more for CI.
        let mut run = timeline(12, &[("plan", 0, 1), ("checks", 1, 2), ("merge", 2, 12)]);
        run.steps[1].duration_ms = 10 * MIN;
        let history = WorkflowHistory::from_timelines(vec![run; 3]);

        assert_eq!(history.step_estimates()["checks"].point_ms, 10 * MIN);
        assert_eq!(history.working_step_estimates["checks"].point_ms, MIN);

        // The running step is new, so no past run gives the time left: it falls back to the
        // recorded steps' estimate, with the working time of the pending `checks`.
        let steps = vec![
            make_named_step("new-step", WorkflowStepStatus::Running, Some(&ago(0))),
            make_named_step("checks", WorkflowStepStatus::Pending, None),
        ];
        let est = history.estimate_run(&steps, None, "not-a-timestamp", &[]);
        assert_eq!(est.remaining.unwrap().remaining_ms, MIN);
        assert_eq!(
            est.whole_run.unwrap().point_ms,
            12 * MIN,
            "the run's working time"
        );
    }

    #[test]
    fn test_history_empty_uses_llm_estimate() {
        let est =
            WorkflowHistory::default().estimate_run(&[], Some(5 * MIN), "not-a-timestamp", &[]);
        assert_eq!(est.whole_run.unwrap().point_ms, 5 * MIN);
    }

    #[test]
    fn test_run_remaining_between_steps_is_tail_only() {
        let steps = vec![
            make_named_step("plan", WorkflowStepStatus::Completed, Some(&ago(5))),
            make_named_step("optional", WorkflowStepStatus::Skipped, None),
        ];
        let timelines = vec![timeline(30, &[("plan", 0, 10), ("implement", 10, 30)]); 3];
        let est = remaining_from_history(&steps, &timelines, &[], fixed_now()).unwrap();
        assert_eq!(as_minutes(&est), (20, 20, 20));
    }

    #[test]
    fn test_run_remaining_without_steps_uses_whole_run_less_elapsed() {
        let timelines = vec![timeline(30, &[("plan", 0, 10)]); 3];
        let est = run_remaining_estimate_at(
            &[],
            &timelines,
            &HashMap::new(),
            Some(&minutes(25, 20, 30, Confidence::Medium)),
            &ago(5),
            &[],
            fixed_now(),
        )
        .unwrap();
        assert_eq!(as_minutes(&est), (20, 15, 25));
        assert_eq!(est.confidence, Confidence::Medium);
    }

    #[test]
    fn test_run_remaining_step_without_history_uses_larger_candidate() {
        // No timeline has `new-step`, but its own estimate is known.
        let steps = vec![make_named_step(
            "new-step",
            WorkflowStepStatus::Running,
            Some(&ago(2)),
        )];
        let timelines = vec![timeline(30, &[("plan", 0, 10)]); 3];
        let step_ests: StepEstimates =
            [("new-step".to_string(), minutes(10, 8, 12, Confidence::High))].into();
        let whole = minutes(25, 20, 30, Confidence::Medium);
        let estimate = |whole: Option<&Estimate>, started_at: &str| {
            run_remaining_estimate_at(
                &steps,
                &timelines,
                &step_ests,
                whole,
                started_at,
                &[],
                fixed_now(),
            )
            .unwrap()
        };

        let est = estimate(Some(&whole), &ago(5));
        assert_eq!(as_minutes(&est), (20, 15, 25));
        assert_eq!(est.confidence, Confidence::Medium);

        // Past the whole-run estimate: all three values come from the recorded step.
        let est = estimate(Some(&whole), &ago(28));
        assert_eq!(as_minutes(&est), (8, 6, 10));
        assert_eq!(est.confidence, Confidence::Low);

        let est = estimate(None, &ago(5));
        assert_eq!(as_minutes(&est), (8, 6, 10));
        assert_eq!(est.confidence, Confidence::Low);
    }

    #[test]
    fn test_run_remaining_widens_bounds_to_contain_blended_point() {
        let estimate = |whole: Estimate| {
            let est = run_remaining_estimate_at(
                &[],
                &[],
                &HashMap::new(),
                Some(&whole),
                &ago(5),
                &[],
                fixed_now(),
            )
            .unwrap();
            as_minutes(&est)
        };
        assert_eq!(
            estimate(minutes(15, 20, 30, Confidence::Medium)),
            (10, 10, 25)
        );
        assert_eq!(
            estimate(minutes(40, 20, 30, Confidence::Medium)),
            (35, 15, 35)
        );
    }

    #[test]
    fn test_run_remaining_nothing_known() {
        let steps = vec![make_named_step(
            "plan",
            WorkflowStepStatus::Running,
            Some(&ago(1)),
        )];
        assert!(run_remaining_estimate(&steps, &[], &HashMap::new(), None, &ago(1), &[]).is_none());
    }

    /// A wait from `from` to `to` minutes before [`fixed_now`].
    fn wait(from: i64, to: i64) -> Interval {
        let at = |min| fixed_now() - chrono::Duration::minutes(min);
        Interval::new(at(from), at(to))
    }

    #[test]
    fn test_run_remaining_stands_still_while_the_run_waits() {
        // 10 minutes into the run, the step had worked 4 of its 10 when an open wait began.
        let steps_at = |waited: i64| {
            vec![make_named_step(
                "implement",
                WorkflowStepStatus::Running,
                Some(&ago(4 + waited)),
            )]
        };
        let timelines = vec![timeline(30, &[("plan", 0, 6), ("implement", 6, 16)]); 3];
        for waited in [0, 1, 45] {
            let waits = [wait(waited, 0)];
            let est =
                remaining_from_history(&steps_at(waited), &timelines, &waits, fixed_now()).unwrap();
            assert_eq!(as_minutes(&est), (20, 20, 20), "{waited}");

            // Without a past run that has the step: the whole run less its working time.
            let est = run_remaining_estimate_at(
                &steps_at(waited),
                &[],
                &HashMap::new(),
                Some(&minutes(25, 20, 30, Confidence::Medium)),
                &ago(10 + waited),
                &waits,
                fixed_now(),
            )
            .unwrap();
            assert_eq!(as_minutes(&est), (15, 10, 20), "{waited}");
        }
    }

    // ── Test helpers ─────────────────────────────────────────────────

    fn make_step(structured_output: Option<&str>, status: WorkflowStepStatus) -> WorkflowRunStep {
        WorkflowRunStep {
            status,
            structured_output: structured_output.map(String::from),
            ..Default::default()
        }
    }

    fn make_named_step(
        name: &str,
        status: WorkflowStepStatus,
        started_at: Option<&str>,
    ) -> WorkflowRunStep {
        WorkflowRunStep {
            step_name: name.to_string(),
            status,
            started_at: started_at.map(String::from),
            ..Default::default()
        }
    }
}
