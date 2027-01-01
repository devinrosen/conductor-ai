//! Block until a workflow run finishes, stalls, or a timeout passes.
//!
//! One loop ([`wait_for_workflow_run`]) backs both `conductor workflow wait` and the
//! `conductor_wait_run` MCP tool. Each poll classifies a snapshot with [`evaluate`].
//!
//! ## Stall definition
//!
//! A run is *stalled* when it is non-terminal and its newest sign of life is older
//! than `stall_after`. Signs of life across the run and all descendant runs are:
//! the lease's last renewal (`lease_until` minus the engine's lease TTL, capped at now;
//! `lease_until` itself runs into the future and would make the age negative),
//! `started_at`, and each step's `started_at` / `ended_at`. The age is therefore
//! seconds since the last renewal / step start / step end, and never negative.
//! "Lease stale AND no step progress" is used
//! rather than OR, because long agent steps legitimately emit no step events for a
//! long time while the engine keeps refreshing its lease.
//!
//! [`evaluate`] classifies one snapshot. The wait loop reports a stall only after it
//! has held for `stall_confirm` of monotonic (awake) time, and clears it when a later
//! poll sees a renewal. A machine that slept comes back with a lease that is stale by
//! the whole sleep, and the engine's refresh thread needs a moment to renew it; a
//! single poll in that gap looked like a dead engine (#3504).
//!
//! ## Gates
//!
//! A wait also ends with [`WaitOutcome::GateWaiting`] when a step in the run or a
//! descendant run is a gate that is `waiting`, has no approval recorded and belongs to a
//! run that has not ended. A person has to act, so a caller blocked on the run should
//! know. `through_gates` turns this off. Each poll checks terminal, then stalled, then
//! gates: a dead engine sitting at a gate stays `Stalled`, because approving the gate
//! alone won't move it and the useful action is `resume`.
//!
//! All timestamps are normalized with `datetime()` in SQL: `lease_until` is written
//! as `YYYY-MM-DD HH:MM:SS` while `started_at`/`ended_at` are RFC 3339, and comparing
//! them as strings is wrong (see #3076).

use std::time::{Duration, Instant};

use rusqlite::{named_params, Connection};
use serde::Serialize;

use crate::error::{ConductorError, Result};
use crate::workflow::gate_refusal::open_gate_of_step;
use crate::workflow::{ConductorWorkflowRun, OpenGate, WorkflowRunStatus, WorkflowStepStatus};

use crate::workflow::constants::{STEP_COLUMNS_WITH_PREFIX, TERMINAL_RUN_STATUSES_SQL};
use crate::workflow::helpers::{gate_type_or_name, parse_gate_options, waits_for_person_sql};
use crate::workflow::review_report::{review_for_wait, WaitReview};
use crate::workflow::run_figures::usage_wait_is_over;

use super::failure_chain::{
    chain_or_empty, failed_call_step_chain, first_nonempty, format_failure_cause,
    is_workflow_call_step,
};
use super::helpers::waiting_gate_step_row_mapper;
use super::lease::{engine_lease_ttl_secs, lease_confirm_window};
use super::queries::{
    find_waiting_gate, get_workflow_run, get_workflow_run_unenriched, get_workflow_steps,
};

/// How often the wait loop re-checks the run.
pub const DEFAULT_POLL_INTERVAL: Duration = Duration::from_secs(2);

/// How often [`wait_for_workflow_run_with_progress`] reports progress.
pub const DEFAULT_PROGRESS_INTERVAL: Duration = Duration::from_secs(60);

/// Deepest chain of `call workflow` steps followed when naming the running step.
const MAX_STEP_PATH_DEPTH: usize = 8;

/// How a wait ended. Maps to the `conductor workflow wait` exit code.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WaitOutcome {
    Completed,
    Failed,
    /// The run stopped on purpose. Either its status is `stopped` (a script wrote
    /// `FLOW_STOP: <reason>`, the workflow ran `stop "reason"`, or a child stopped, #3747),
    /// or it is `failed` and its deepest failed step is a legacy `conductor-stop:` line or a
    /// person's gate rejection (#3611).
    Stopped,
    Cancelled,
    Timeout,
    Stalled,
    /// A step in the run or a child run waits at a gate for a person.
    GateWaiting,
}

impl WaitOutcome {
    /// Process exit code: 0 completed, 1 failed, stopped or cancelled, 2 timeout, 3 stalled, 4 waiting at a gate.
    pub fn exit_code(self) -> i32 {
        match self {
            Self::Completed => 0,
            Self::Failed | Self::Stopped | Self::Cancelled => 1,
            Self::Timeout => 2,
            Self::Stalled => 3,
            Self::GateWaiting => 4,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Stopped => "stopped",
            Self::Cancelled => "cancelled",
            Self::Timeout => "timeout",
            Self::Stalled => "stalled",
            Self::GateWaiting => "gate_waiting",
        }
    }
}

#[derive(Debug, Clone)]
pub struct WaitOptions {
    /// Give up after this long. `None` waits until the run finishes or stalls.
    pub timeout: Option<Duration>,
    /// A non-terminal run with no sign of life for this long is reported as stalled.
    pub stall_after: Duration,
    /// A stall must hold this long, in time the host is awake, before the wait reports
    /// it. Lets the engine renew its lease after the machine wakes from sleep (#3504).
    pub stall_confirm: Duration,
    pub poll_interval: Duration,
    /// How often the progress callback fires while the run is still going.
    pub progress_interval: Duration,
    /// Keep waiting while a gate waits for a person, instead of returning
    /// [`WaitOutcome::GateWaiting`].
    pub through_gates: bool,
}

impl Default for WaitOptions {
    fn default() -> Self {
        Self {
            timeout: None,
            stall_after: Duration::from_secs(engine_lease_ttl_secs() as u64 * 2),
            stall_confirm: lease_confirm_window(),
            poll_interval: DEFAULT_POLL_INTERVAL,
            progress_interval: DEFAULT_PROGRESS_INTERVAL,
            through_gates: false,
        }
    }
}

impl WaitOptions {
    /// Defaults with optional caller overrides, shared by the CLI and the MCP tool.
    pub fn with_overrides(
        timeout: Option<Duration>,
        stall_after: Option<Duration>,
        through_gates: bool,
    ) -> Self {
        let defaults = Self::default();
        Self {
            timeout,
            through_gates,
            stall_after: stall_after.unwrap_or(defaults.stall_after),
            ..defaults
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct WaitStepSummary {
    pub step_name: String,
    pub status: String,
    pub iteration: i64,
    pub step_error: Option<String>,
    /// Child workflow run for a `call workflow` step.
    pub child_run_id: Option<String>,
    /// One-line nested cause for a failed `call workflow` step.
    pub cause: Option<String>,
    pub context_out: Option<String>,
    pub started_at: Option<String>,
    pub ended_at: Option<String>,
    /// Which attempt of a step that can run more than once this is (a written-out repeat,
    /// a loop iteration or a retry). Absent for a step that can run only once.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attempt: Option<u32>,
    /// The most attempts the step can have; a maximum, not a promise.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_attempts: Option<u32>,
}

/// A gate waiting for a person, as reported by a [`WaitOutcome::GateWaiting`] wait.
#[derive(Debug, Clone, Serialize)]
pub struct WaitGateSummary {
    /// The run that owns the gate step: the child's when the gate is in a child run.
    pub run_id: String,
    pub workflow_name: String,
    pub step_id: String,
    pub step_name: String,
    pub gate_type: String,
    /// The prompt as the engine stored it: rendered with the run's variables when
    /// the gate started (runkon 0.10+), with unknown placeholders kept literally.
    pub prompt: Option<String>,
    /// The gate's timeout as written in the workflow, e.g. `24h`.
    pub timeout: Option<String>,
    /// Choices of a multi-select gate.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<String>,
    /// `plan_path` emitted by the step before the gate, if any.
    pub plan_path: Option<String>,
    /// `context` the step just before the gate emitted in its FLOW_OUTPUT, if any. For
    /// ticket-to-pr's plan gate that is the plan's questions and defaults
    /// (from show-plan-decisions). Capped at about 8 KiB.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context: Option<String>,
    pub waiting_since: Option<String>,
}

impl WaitGateSummary {
    /// The command that approves this gate.
    pub fn approve_command(&self) -> String {
        format!(
            "conductor workflow gate-approve {} --step-id {}",
            self.run_id, self.step_id
        )
    }

    /// The command that rejects this gate.
    pub fn reject_command(&self) -> String {
        format!(
            "conductor workflow gate-reject {} --step-id {}",
            self.run_id, self.step_id
        )
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct WaitSummary {
    pub run_id: String,
    pub workflow_name: String,
    pub outcome: WaitOutcome,
    /// Raw run status at the time the wait ended.
    pub status: String,
    pub error: Option<String>,
    /// Why the run stopped on purpose. Only set for `Stopped`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop_reason: Option<String>,
    pub elapsed_secs: u64,
    /// Seconds since the newest sign of life in the run tree, if any. Never negative.
    pub last_signal_age_secs: Option<i64>,
    /// Why the run counts as stalled. Only set for `Stalled`.
    pub stall_reason: Option<String>,
    /// Time of the newest sign of life, `YYYY-MM-DD HH:MM:SS` UTC.
    pub last_signal_at: Option<String>,
    /// Seconds since the newest lease renewal in the run tree (`lease_until` minus the
    /// engine lease TTL), if any run has a lease.
    pub lease_age_secs: Option<i64>,
    /// Seconds since the newest step start or end in the run tree, if any step exists.
    pub step_activity_age_secs: Option<i64>,
    pub step_activity_at: Option<String>,
    /// The stall threshold in force, in seconds.
    pub stall_after_secs: u64,
    pub last_step: Option<WaitStepSummary>,
    /// Gates waiting for a person, oldest first. Only set for `GateWaiting`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub gates: Vec<WaitGateSummary>,
    /// The run's pause (#3911), while it is paused: by whom, why, since when and the step it
    /// goes on with. A wait goes on through a pause, so only a `Timeout` has it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub paused: Option<crate::waits::ResourceWait>,
    /// The verdict and blocking findings of the run's review, when the run is a finished
    /// `review-pr` run or the newest `review-pr` run below it has finished (#4518). The
    /// outcome stays `completed` when the review asks for changes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub review: Option<WaitReview>,
}

/// Snapshot passed to the progress callback while a wait is in flight.
#[derive(Debug, Clone, Serialize)]
pub struct WaitProgress {
    pub run_id: String,
    /// Raw run status.
    pub status: String,
    pub elapsed_secs: u64,
    /// Running step names from the root run down through `call workflow` children.
    pub step_path: Vec<String>,
    /// Seconds the deepest step has been running, if known.
    pub step_running_secs: Option<i64>,
    /// The run's pause (#3911), while it is paused.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub paused: Option<crate::waits::ResourceWait>,
}

/// Recursive CTE yielding `tree(id, depth)` for `:root` and all its descendant runs (depth 0 is
/// `:root` itself). Depth-guarded against a cyclic parent chain. The one run-tree walk.
pub(crate) const RUN_TREE_CTE: &str = "WITH RECURSIVE tree(id, depth) AS (
           SELECT :root, 0
           UNION ALL
           SELECT r.id, t.depth + 1
           FROM workflow_runs r JOIN tree t ON r.parent_workflow_run_id = t.id
           WHERE t.depth < 64
         )";

/// The ancestors walk, from the runs `$seed` (a `WHERE` clause on `workflow_runs`) selects:
/// the one definition of [`ANCESTORS_CTE`], [`ANCESTORS_OF_CTE`] and [`ANCESTORS_SEEDED_CTE`].
/// Depth-guarded against a cyclic parent chain. The `seeded` form also gives each row the
/// `seed` run it was reached from.
macro_rules! ancestors_cte {
    (seeded $seed:literal) => {
        concat!(
            "WITH RECURSIVE up(seed, id, parent, depth) AS (
           SELECT id, id, parent_workflow_run_id, 0 FROM workflow_runs WHERE ",
            $seed,
            "
           UNION ALL
           SELECT u.seed, r.id, r.parent_workflow_run_id, u.depth + 1
           FROM workflow_runs r JOIN up u ON r.id = u.parent
           WHERE u.depth < 64
         )"
        )
    };
    ($seed:literal) => {
        concat!(
            "WITH RECURSIVE up(id, parent, depth) AS (
           SELECT id, parent_workflow_run_id, 0 FROM workflow_runs WHERE ",
            $seed,
            "
           UNION ALL
           SELECT r.id, r.parent_workflow_run_id, u.depth + 1
           FROM workflow_runs r JOIN up u ON r.id = u.parent
           WHERE u.depth < 64
         )"
        )
    };
}

/// Recursive CTE yielding `up(id, parent, depth)` for `:id` and each of its ancestor runs
/// (depth 0 is `:id` itself). Only tests walk the ancestors of one run this way.
#[cfg(test)]
pub(crate) const ANCESTORS_CTE: &str = ancestors_cte!("id = :id");

/// Recursive CTE yielding `tree(root, id, depth)` for each run of the JSON array `:roots` and all
/// its descendant runs, each row with the root it came from (depth 0 is the root itself).
/// Depth-guarded against a cyclic parent chain: [`RUN_TREE_CTE`] for many roots.
pub(crate) const ROOTS_TREE_CTE: &str = "WITH RECURSIVE tree(root, id, depth) AS (
           SELECT value, value, 0 FROM json_each(:roots)
           UNION ALL
           SELECT t.root, r.id, t.depth + 1
           FROM workflow_runs r JOIN tree t ON r.parent_workflow_run_id = t.id
           WHERE t.depth < 64
         )";

/// Recursive CTE yielding `up(id, parent, depth)` for each run of the JSON array `:ids` and each
/// of its ancestor runs (depth 0 is the run itself): [`ANCESTORS_CTE`] for many runs. A run
/// shared by two walks comes up twice; the callers read it with `IN`, so that doesn't show.
pub(crate) const ANCESTORS_OF_CTE: &str =
    ancestors_cte!("id IN (SELECT value FROM json_each(:ids))");

/// Recursive CTE yielding `up(seed, id, parent, depth)` for each run of the JSON array `:runs`
/// and each of its ancestor runs, each row with the run (`seed`) it was reached from: unlike
/// [`ANCESTORS_OF_CTE`], a run shared by two walks stays apart.
pub(crate) const ANCESTORS_SEEDED_CTE: &str =
    ancestors_cte!(seeded "id IN (SELECT value FROM json_each(:runs))");

/// The distinct runs `runs(root, id)` of the trees [`ROOTS_TREE_CTE`] walks, to follow it as a
/// further CTE: a run in the trees of two roots is in each, once.
pub(crate) const ROOTS_RUNS_CTE: &str = "runs(root, id) AS (SELECT DISTINCT root, id FROM tree)";

/// Signs of life in a run tree, from one query so every age shares one `now`.
#[derive(Debug, Clone, Default)]
struct Liveness {
    /// Seconds since the newest of all signals. Never negative.
    last_signal_age_secs: Option<i64>,
    /// That signal's time, normalized `YYYY-MM-DD HH:MM:SS` UTC.
    last_signal_at: Option<String>,
    /// Seconds since the newest derived lease renewal across the tree.
    lease_age_secs: Option<i64>,
    /// Seconds since the newest step `started_at` / `ended_at` across the tree.
    step_activity_age_secs: Option<i64>,
    step_activity_at: Option<String>,
    /// Non-terminal descendants with a fresh lease.
    live_descendants: usize,
}

fn run_tree_liveness(conn: &Connection, run_id: &str) -> Result<Liveness> {
    const AGE: &str = "CAST((julianday('now') - julianday({c})) * 86400 AS INTEGER)";
    let age = |c: &str| AGE.replace("{c}", c);
    let sql = format!(
        "{RUN_TREE_CTE},
         signals(kind, ts) AS (
           SELECT 'lease', MIN(datetime(lease_until, '-' || :ttl || ' seconds'), datetime('now'))
             FROM workflow_runs WHERE id IN (SELECT id FROM tree)
           UNION ALL SELECT 'run', datetime(started_at) FROM workflow_runs
             WHERE id IN (SELECT id FROM tree)
           UNION ALL SELECT 'step', datetime(started_at) FROM workflow_run_steps
             WHERE workflow_run_id IN (SELECT id FROM tree)
           UNION ALL SELECT 'step', datetime(ended_at) FROM workflow_run_steps
             WHERE workflow_run_id IN (SELECT id FROM tree)
         ),
         agg(last_at, lease_at, step_at) AS (
           SELECT MAX(ts),
                  MAX(CASE WHEN kind = 'lease' THEN ts END),
                  MAX(CASE WHEN kind = 'step' THEN ts END)
           FROM signals
         )
         SELECT last_at, {last_age}, {lease_age}, step_at, {step_age} FROM agg",
        last_age = age("last_at"),
        lease_age = age("lease_at"),
        step_age = age("step_at"),
    );
    let mut liveness = conn.query_row(
        &sql,
        named_params![":root": run_id, ":ttl": engine_lease_ttl_secs()],
        |row| {
            Ok(Liveness {
                last_signal_at: row.get(0)?,
                last_signal_age_secs: row.get::<_, Option<i64>>(1)?.map(|a| a.max(0)),
                lease_age_secs: row.get::<_, Option<i64>>(2)?.map(|a| a.max(0)),
                step_activity_at: row.get(3)?,
                step_activity_age_secs: row.get::<_, Option<i64>>(4)?.map(|a| a.max(0)),
                live_descendants: 0,
            })
        },
    )?;

    let live_descendants: i64 = conn.query_row(
        &format!(
            "{RUN_TREE_CTE}
         SELECT COUNT(*) FROM workflow_runs
         WHERE id IN (SELECT id FROM tree)
           AND id != :root
           AND status NOT IN ({TERMINAL_RUN_STATUSES_SQL})
           AND lease_until IS NOT NULL
           AND datetime(lease_until) > datetime('now')"
        ),
        named_params![":root": run_id],
        |row| row.get(0),
    )?;
    liveness.live_descendants = live_descendants.max(0) as usize;
    Ok(liveness)
}

/// Why a run that waits for a pool place counts as stalled.
const NO_RUNNER_REASON: &str = "the run waits for a free place in the queue, and only the queue \
     runner resumes it; start it with `conductor queue run`";

/// One sentence saying why a run counts as stalled, from the signal breakdown.
fn stall_reason(l: &Liveness, stall_after: Duration) -> String {
    let lease = match l.lease_age_secs {
        Some(a) => format!("lease last renewed {a}s ago"),
        None => "no lease recorded".into(),
    };
    let step = match l.step_activity_age_secs {
        Some(a) => format!("newest step activity {a}s ago"),
        None => "no step activity".into(),
    };
    format!(
        "no lease renewal or step activity for {}s (stall threshold {}s): {lease}, {step}",
        l.last_signal_age_secs.unwrap_or(0),
        stall_after.as_secs()
    )
}

fn load_run(conn: &Connection, run_id: &str) -> Result<ConductorWorkflowRun> {
    get_workflow_run(conn, run_id)?
        .ok_or_else(|| ConductorError::WorkflowRunNotFound { id: run_id.into() })
}

fn last_step_summary(conn: &Connection, run_id: &str) -> Result<Option<WaitStepSummary>> {
    let steps = get_workflow_steps(conn, run_id)?;
    // `started_at` is RFC 3339 for every step, so string order is time order here;
    // steps that never started sort first.
    let last = steps.iter().max_by(|a, b| {
        a.started_at
            .cmp(&b.started_at)
            .then(a.position.cmp(&b.position))
    });
    let Some(s) = last else {
        return Ok(None);
    };
    let failed = s.status == WorkflowStepStatus::Failed;
    let is_call = is_workflow_call_step(s);
    // A broken lookup must not hide the wait result, but it should not vanish either.
    let cause = format_failure_cause(&chain_or_empty(
        run_id,
        failed_call_step_chain(conn, s, &[]),
    ));
    // Like the cause, a broken attempt lookup must not hide the wait result.
    let attempt = crate::workflow::step_attempts_or_empty(conn, run_id, &steps)
        .get(&s.id)
        .copied();
    Ok(Some(WaitStepSummary {
        step_name: s.step_name.clone(),
        status: s.status.to_string(),
        iteration: s.iteration,
        step_error: if failed { s.result_text.clone() } else { None },
        child_run_id: s.child_run_id.clone().filter(|_| is_call),
        cause,
        context_out: s.context_out.clone(),
        started_at: s.started_at.clone(),
        ended_at: s.ended_at.clone(),
        attempt: attempt.map(|a| a.attempt),
        max_attempts: attempt.map(|a| a.max_attempts),
    }))
}

fn build_summary(
    conn: &Connection,
    run: &ConductorWorkflowRun,
    outcome: WaitOutcome,
    opts: &WaitOptions,
    started: Instant,
) -> Result<WaitSummary> {
    let run_id = run.id.as_str();
    let liveness = run_tree_liveness(conn, run_id)?;
    let stall_reason = if outcome != WaitOutcome::Stalled {
        None
    } else if crate::queue::waits_for_place(conn, run_id)? {
        Some(NO_RUNNER_REASON.to_string())
    } else {
        Some(stall_reason(&liveness, opts.stall_after))
    };
    Ok(WaitSummary {
        run_id: run.id.clone(),
        workflow_name: run.workflow_name.clone(),
        outcome,
        status: run.status.to_string(),
        error: run.error.clone(),
        stop_reason: if outcome == WaitOutcome::Stopped {
            run.stop_reason.clone()
        } else {
            None
        },
        elapsed_secs: started.elapsed().as_secs(),
        last_signal_age_secs: liveness.last_signal_age_secs,
        stall_reason,
        last_signal_at: liveness.last_signal_at,
        lease_age_secs: liveness.lease_age_secs,
        step_activity_age_secs: liveness.step_activity_age_secs,
        step_activity_at: liveness.step_activity_at,
        stall_after_secs: opts.stall_after.as_secs(),
        last_step: last_step_summary(conn, run_id)?,
        gates: Vec::new(),
        paused: crate::queue::paused_wait(run),
        review: wait_review(conn, run_id),
    })
}

/// [`review_for_wait`] for a wait result. The review is extra information: a lookup that
/// fails is logged and leaves it out, so it never fails a wait or changes its exit code.
fn wait_review(conn: &Connection, run_id: &str) -> Option<WaitReview> {
    review_for_wait(conn, run_id).unwrap_or_else(|e| {
        tracing::warn!("wait {run_id}: could not read the review: {e}");
        None
    })
}

/// The one text line for a review in a wait result, e.g.
/// `review: changes requested, 2 blocking findings`.
pub fn review_line(r: &WaitReview) -> String {
    let verdict = match r.event.as_deref() {
        Some("APPROVE") => "approved".to_string(),
        Some("REQUEST_CHANGES") => "changes requested".to_string(),
        Some("COMMENT") => "commented".to_string(),
        Some(other) => format!("posted {other}"),
        None => match r.approved {
            Some(true) => "not posted, approved".to_string(),
            Some(false) => "not posted, changes requested".to_string(),
            None => "not posted".to_string(),
        },
    };
    let n = r.blocking.len();
    format!(
        "review: {verdict}, {n} blocking finding{}",
        if n == 1 { "" } else { "s" }
    )
}

/// What the step just before a gate emitted.
#[derive(Debug, Clone, Default)]
pub(crate) struct PrecedingOutput {
    pub plan_path: Option<String>,
    pub context: Option<String>,
    /// The preceding step's name, e.g. `merge-gate` or `show-plan-decisions`.
    pub step_name: Option<String>,
    /// merge-gate's `asked_sign_off`: the string `"true"`/`"false"` it writes, or a JSON
    /// boolean. Anything else is `None`.
    pub asked_sign_off: Option<bool>,
    /// How many entries merge-gate's `shown_criteria` lists: a JSON array inside a string, or
    /// a real JSON array. An unparseable value is `None`.
    pub shown_criteria: Option<usize>,
    /// How many findings about removed or flipped tests merge-gate's `asked_findings` lists, read
    /// as `shown_criteria` is. `None` before #4301.
    pub asked_findings: Option<usize>,
    /// How many findings it lists that a person accepted before (`kind: "accepted_finding"`,
    /// #4520).
    pub asked_accepted: Option<usize>,
    /// How many entries an agent says need a person merge-gate's `asked_needs_person` lists,
    /// read as `shown_criteria` is (#4785). `None` before it.
    pub asked_needs_person: Option<usize>,
    /// iterate-pr's `review-stop` `review_stop_reason`: why the review stopped, which names
    /// `sign_off` when removed or changed tests stopped it (#3999).
    pub review_stop_reason: Option<String>,
}

/// What the step just before `step` (same run) emitted: its name, the `plan_path`,
/// `asked_sign_off`, `shown_criteria`, `asked_findings` and `asked_needs_person` keys of its
/// structured output, and its FLOW_OUTPUT
/// `context`. An empty value, a missing key or malformed JSON gives `None`.
pub(crate) fn preceding_step_output(
    conn: &Connection,
    step: &crate::workflow::WorkflowRunStep,
) -> Result<PrecedingOutput> {
    Ok(preceding_step_outputs(conn, &[step])?
        .remove(&step.id)
        .unwrap_or_default())
}

/// [`preceding_step_output`] for many steps in one query: step ID → what the step before it
/// emitted. A step with none before it gets the default.
pub(crate) fn preceding_step_outputs(
    conn: &Connection,
    steps: &[&crate::workflow::WorkflowRunStep],
) -> Result<std::collections::HashMap<String, PrecedingOutput>> {
    if steps.is_empty() {
        return Ok(std::collections::HashMap::new());
    }
    let gates: Vec<serde_json::Value> = steps
        .iter()
        .map(|s| serde_json::json!({"id": s.id, "run": s.workflow_run_id, "pos": s.position}))
        .collect();
    let gates = serde_json::Value::Array(gates).to_string();
    // The step before each: the highest position below its own in its run, the latest started
    // first among those at one position.
    let rows: Vec<(String, PrecedingOutput)> = crate::db::query_collect(
        conn,
        &format!(
            "SELECT json_extract(g.value, '$.id'), {cols}
             FROM json_each(:gates) g
             JOIN workflow_run_steps p ON p.id = (
                 SELECT s.id FROM workflow_run_steps s
                 WHERE s.workflow_run_id = json_extract(g.value, '$.run')
                   AND s.position < json_extract(g.value, '$.pos')
                 ORDER BY s.position DESC, datetime(s.started_at) DESC
                 LIMIT 1)",
            cols = preceding_columns_sql("p."),
        ),
        named_params![":gates": gates],
        |row| Ok((row.get(0)?, preceding_from_row(row, 1)?)),
    )?;
    Ok(rows.into_iter().collect())
}

/// The eight columns [`preceding_from_row`] reads, of the step table prefixed `prefix` (`""` or
/// `"p."`).
pub(crate) fn preceding_columns_sql(prefix: &str) -> String {
    let json = |key: &str, empty_is_null: bool| {
        let value = format!("json_extract({prefix}structured_output, '$.{key}')");
        let value = if empty_is_null {
            format!("NULLIF({value}, '')")
        } else {
            value
        };
        format!("CASE WHEN json_valid({prefix}structured_output) THEN {value} END")
    };
    [
        json("plan_path", true),
        format!("NULLIF({prefix}context_out, '')"),
        format!("{prefix}step_name"),
        json("asked_sign_off", false),
        json("shown_criteria", false),
        json("asked_findings", false),
        json("review_stop_reason", true),
        json("asked_needs_person", false),
    ]
    .join(", ")
}

/// The [`PrecedingOutput`] of the columns of [`preceding_columns_sql`], from the column `first`
/// on.
pub(crate) fn preceding_from_row(
    row: &rusqlite::Row<'_>,
    first: usize,
) -> rusqlite::Result<PrecedingOutput> {
    use rusqlite::types::Value;
    let count = |v: Value| match v {
        Value::Text(t) => count_json_array(&t),
        _ => None,
    };
    let context: Option<String> = row.get(first + 1)?;
    let asked = match row.get(first + 5)? {
        Value::Text(t) => count_asked_findings(&t),
        _ => None,
    };
    Ok(PrecedingOutput {
        plan_path: row.get(first)?,
        context: context.map(|c| cap_context(&c)),
        step_name: row.get(first + 2)?,
        asked_sign_off: parse_asked_sign_off(row.get(first + 3)?),
        shown_criteria: count(row.get(first + 4)?),
        asked_findings: asked.map(|(tests, _)| tests),
        asked_accepted: asked.map(|(_, accepted)| accepted),
        review_stop_reason: row.get::<_, Value>(first + 6).map(|v| match v {
            Value::Text(t) => Some(t),
            _ => None,
        })?,
        asked_needs_person: count(row.get(first + 7)?),
    })
}

/// merge-gate writes `asked_sign_off` as the string `"true"`/`"false"`; a JSON boolean comes
/// back from `json_extract` as 1/0.
fn parse_asked_sign_off(v: rusqlite::types::Value) -> Option<bool> {
    use rusqlite::types::Value;
    match v {
        Value::Text(s) => match s.as_str() {
            "true" => Some(true),
            "false" => Some(false),
            _ => None,
        },
        Value::Integer(1) => Some(true),
        Value::Integer(0) => Some(false),
        _ => None,
    }
}

/// The number of entries in a JSON array given as text. `json_extract` returns a real array
/// as its JSON text and a string as the string, so both forms land here.
fn count_json_array(text: &str) -> Option<usize> {
    serde_json::from_str::<Vec<serde_json::Value>>(text)
        .ok()
        .map(|v| v.len())
}

/// How many of the findings merge-gate asked about are removed or flipped tests, and how many a
/// person accepted before.
fn count_asked_findings(text: &str) -> Option<(usize, usize)> {
    let findings: Vec<serde_json::Value> = serde_json::from_str(text).ok()?;
    let accepted = findings
        .iter()
        .filter(|f| f["kind"] == "accepted_finding")
        .count();
    Some((findings.len() - accepted, accepted))
}

/// The `plan_path` the step just before `step` stored in its structured output.
pub(crate) fn preceding_plan_path(
    conn: &Connection,
    step: &crate::workflow::WorkflowRunStep,
) -> Result<Option<String>> {
    Ok(preceding_step_output(conn, step)?.plan_path)
}

/// Longest gate `context` a wait result carries, so a gate after a chatty step can't bloat
/// every poll.
const MAX_GATE_CONTEXT_BYTES: usize = 8 * 1024;

fn cap_context(context: &str) -> String {
    crate::workflow::step_log::truncate_utf8(context, MAX_GATE_CONTEXT_BYTES)
}

/// The gate steps in `run_id`'s tree that wait for a person ([`waits_for_person_sql`]), each
/// with its run's workflow name. Oldest first.
#[cfg(test)]
pub(crate) fn person_gates_in_tree(
    conn: &Connection,
    run_id: &str,
) -> Result<Vec<(crate::workflow::WorkflowRunStep, String)>> {
    Ok(person_gate_steps_in_trees(conn, &[run_id])?
        .remove(run_id)
        .unwrap_or_default())
}

/// [`person_gates_in_tree`] for the trees of many runs in one query: root → its gates, oldest
/// first. A root with none is absent.
pub(crate) fn person_gate_steps_in_trees(
    conn: &Connection,
    roots: &[&str],
) -> Result<std::collections::HashMap<String, Vec<(crate::workflow::WorkflowRunStep, String)>>> {
    let unique = crate::db::unique_ids(roots.iter().copied());
    let mut out: std::collections::HashMap<String, Vec<_>> = std::collections::HashMap::new();
    if unique.is_empty() {
        return Ok(out);
    }
    let roots = crate::db::json_ids(&unique)?;
    // Each tree keeps its root, so one query serves them all.
    let sql = tree_gates_sql("", "");
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt
        .query_map(named_params![":roots": roots], |row| {
            let (step, workflow_name, _target_label) = waiting_gate_step_row_mapper(row)?;
            let root: String = row.get("gate_tree_root")?;
            Ok((root, step, workflow_name))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (root, step, workflow_name) in rows {
        out.entry(root).or_default().push((step, workflow_name));
    }
    Ok(out)
}

/// Every gate step that waits for a person ([`waits_for_person_sql`]), in any run outside the
/// trees rooted at the runs `skip_roots`. Each comes with its run's workflow name. Oldest first.
pub(crate) fn person_gates_outside(
    conn: &Connection,
    skip_roots: &[String],
) -> Result<Vec<(crate::workflow::WorkflowRunStep, String)>> {
    let cte = "WITH RECURSIVE
           skipped(id) AS (
             SELECT value FROM json_each(:roots)
             UNION
             SELECT c.id FROM workflow_runs c JOIN skipped k ON c.parent_workflow_run_id = k.id
           )";
    let roots = serde_json::json!(skip_roots).to_string();
    let outside = "s.workflow_run_id NOT IN (SELECT id FROM skipped)";
    let sql = person_gates_query(cte, outside, "s");
    query_person_gates(conn, &sql, named_params! { ":roots": roots })
}

/// The one query for the gates that wait for a person in the trees of the JSON array `:roots`
/// ([`ROOTS_TREE_CTE`]), root → gates, oldest first. `extra_columns` (leading comma) and
/// `extra_joins` add what a caller reads besides the step, its run's `workflow_name` and
/// `target_label`, and `gate_tree_root`. The steps are looked up by run, the tree's runs first
/// (`CROSS JOIN` keeps that order), and not by status (#4339).
fn tree_gates_sql(extra_columns: &str, extra_joins: &str) -> String {
    format!(
        "{ROOTS_TREE_CTE},
         runs(root, id) AS (SELECT DISTINCT root, id FROM tree)
         SELECT {cols}, r.workflow_name, r.target_label, t.root AS gate_tree_root{extra_columns}
         FROM runs t
         CROSS JOIN workflow_run_steps s
         JOIN workflow_runs r ON r.id = s.workflow_run_id
         {extra_joins}
         WHERE s.workflow_run_id = t.id
           AND {waits}
         ORDER BY datetime(s.started_at), s.position",
        cols = STEP_COLUMNS_WITH_PREFIX.as_str(),
        waits = waits_for_person_sql("+s", "r"),
    )
}

/// A gate that waits for a person in a run tree, with what [`crate::waits::GateSource`] and the
/// run waits need to classify it without reading more.
#[derive(Debug, Clone)]
pub(crate) struct TreeGate {
    pub step: crate::workflow::WorkflowRunStep,
    pub workflow_name: String,
    /// What the step before it emitted, as [`preceding_step_output`] reads it.
    pub preceding: PrecedingOutput,
    /// When the gate's run started.
    pub run_started_at: Option<String>,
}

/// [`person_gates_in_tree`] of each of the runs `roots`, by root, with the output of the step
/// before each gate and when its run started, in one query (#4495). Oldest first in each tree,
/// as [`person_gates_in_tree`] orders them. A root without such gates isn't in the map.
pub(crate) fn person_gates_in_trees(
    conn: &Connection,
    roots: &[String],
) -> Result<std::collections::HashMap<String, Vec<TreeGate>>> {
    let mut out: std::collections::HashMap<String, Vec<TreeGate>> = Default::default();
    if roots.is_empty() {
        return Ok(out);
    }
    // The step before a gate, picked as `preceding_step_output` picks it.
    let sql = tree_gates_sql(
        &format!(
            ", r.started_at AS gate_run_started_at, p.id AS preceding_id, {}",
            preceding_columns_sql("p.")
        ),
        "LEFT JOIN workflow_run_steps p ON p.id = (
           SELECT q.id FROM workflow_run_steps q
           WHERE q.workflow_run_id = s.workflow_run_id AND q.position < s.position
           ORDER BY q.position DESC, datetime(q.started_at) DESC
           LIMIT 1
         )",
    );
    let roots_json = serde_json::json!(roots).to_string();
    let mut stmt = conn.prepare(&sql)?;
    let preceding_at = stmt.column_index("preceding_id")? + 1;
    let rows = stmt.query_map(named_params! { ":roots": roots_json }, |row| {
        let (step, workflow_name, _) = waiting_gate_step_row_mapper(row)?;
        let root: String = row.get("gate_tree_root")?;
        let run_started_at: Option<String> = row.get("gate_run_started_at")?;
        let preceding_id: Option<String> = row.get("preceding_id")?;
        let preceding = match preceding_id {
            Some(_) => preceding_from_row(row, preceding_at)?,
            None => PrecedingOutput::default(),
        };
        Ok((
            root,
            TreeGate {
                step,
                workflow_name,
                preceding,
                run_started_at,
            },
        ))
    })?;
    for row in rows {
        let (root, gate) = row?;
        out.entry(root).or_default().push(gate);
    }
    Ok(out)
}

/// Each of the runs `seeds` and its ancestors, the run first and its root last, as
/// [`ANCESTORS_CTE`] walks them, with the rows of all those runs (unenriched), in one query
/// (#4495). A seed that isn't a run isn't in `chains`.
#[derive(Debug, Default)]
pub(crate) struct RunAncestry {
    pub chains: std::collections::HashMap<String, Vec<String>>,
    pub rows: std::collections::HashMap<String, AncestorRow>,
}

/// A run's row as [`RunAncestry`] reads it: the run and its place ([`super::place::RunPlace`]).
#[derive(Debug, Clone)]
pub(crate) struct AncestorRow {
    pub run: ConductorWorkflowRun,
    pub place: super::place::RunPlace,
}

impl RunAncestry {
    /// [`RunAncestry`] of `seeds`. None are read without seeds.
    pub(crate) fn read(conn: &Connection, seeds: &[String]) -> Result<Self> {
        use crate::workflow::constants::{
            CONDUCTOR_METRICS_COLUMNS, CONDUCTOR_RUN_EXTRA, RUN_COLUMNS,
        };
        let mut out = Self::default();
        if seeds.is_empty() {
            return Ok(out);
        }
        // The chains as ids only, then each distinct run's row once: a shared ancestor is read
        // (with its definition snapshot) once, not once for each run beneath it.
        let seeds_json = serde_json::json!(seeds).to_string();
        let links: Vec<(String, String)> = crate::db::query_collect(
            conn,
            "WITH RECURSIVE up(seed, run, parent, depth) AS (
               SELECT id, id, parent_workflow_run_id, 0 FROM workflow_runs
               WHERE id IN (SELECT value FROM json_each(:seeds))
               UNION ALL
               SELECT u.seed, r.id, r.parent_workflow_run_id, u.depth + 1
               FROM workflow_runs r JOIN up u ON r.id = u.parent
               WHERE u.depth < 64
             )
             SELECT seed, run FROM up ORDER BY seed, depth",
            named_params! { ":seeds": seeds_json },
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let mut ids: Vec<&str> = links.iter().map(|(_, run)| run.as_str()).collect();
        ids.sort_unstable();
        ids.dedup();
        let sql = format!(
            "SELECT {RUN_COLUMNS}{CONDUCTOR_METRICS_COLUMNS}{CONDUCTOR_RUN_EXTRA},
                    started_by AS place_started_by, place_pool AS place_pool_name
             FROM workflow_runs
             WHERE id IN (SELECT value FROM json_each(:ids))"
        );
        let ids_json = serde_json::json!(ids).to_string();
        let rows =
            crate::db::query_collect(conn, &sql, named_params! { ":ids": ids_json }, |row| {
                let run = super::helpers::row_to_conductor_run(row)?;
                let place = super::place::run_place_of(
                    row.get("place_started_by")?,
                    row.get("place_pool_name")?,
                );
                Ok(AncestorRow { run, place })
            })?;
        out.rows = rows
            .into_iter()
            .map(|row| (row.run.id.clone(), row))
            .collect();
        for (seed, run) in links {
            // A run whose row is gone between the two reads is left out of the chain.
            if out.rows.contains_key(&run) {
                out.chains.entry(seed).or_default().push(run);
            }
        }
        Ok(out)
    }

    /// The root of `run_id`'s tree, as [`crate::waits::root_run_id`] finds it: the last of its
    /// chain, else the run itself.
    pub(crate) fn root_of<'a>(&'a self, run_id: &'a str) -> &'a str {
        self.chains
            .get(run_id)
            .and_then(|chain| chain.last())
            .map_or(run_id, String::as_str)
    }
}

/// Every gate that waits for a person ([`waits_for_person_sql`]), in any run, queue runs
/// included, as `(step, workflow_name, target_label)`. Oldest first. What `gate.waiting`
/// announces (#3928): a `pr_checks`, `pr_approval` or quality gate waits on a resource, and an
/// answered gate on nobody, so neither is listed.
pub fn list_person_waiting_gates(
    conn: &Connection,
) -> Result<Vec<(crate::workflow::WorkflowRunStep, String, Option<String>)>> {
    let sql = person_gates_query("", "1 = 1", "s");
    crate::db::query_collect(
        conn,
        &sql,
        rusqlite::params![],
        waiting_gate_step_row_mapper,
    )
}

/// The one query for gates that wait for a person ([`waits_for_person_sql`]): `cte` is the
/// `WITH` clause and `scope_where` the condition that picks the runs. `step` is the steps' alias
/// `s` in the gate's conditions, or `+s` to keep SQLite off the status index. Oldest first.
/// Columns are those `waiting_gate_step_row_mapper` reads.
fn person_gates_query(cte: &str, scope_where: &str, step: &str) -> String {
    format!(
        "{cte}
         SELECT {cols}, r.workflow_name, r.target_label
         FROM workflow_run_steps s
         JOIN workflow_runs r ON r.id = s.workflow_run_id
         WHERE {scope_where}
           AND {waits}
         ORDER BY datetime(s.started_at), s.position",
        cols = STEP_COLUMNS_WITH_PREFIX.as_str(),
        waits = waits_for_person_sql(step, "r"),
    )
}

fn query_person_gates(
    conn: &Connection,
    sql: &str,
    params: impl rusqlite::Params,
) -> Result<Vec<(crate::workflow::WorkflowRunStep, String)>> {
    let mut stmt = conn.prepare(sql)?;
    let rows = stmt
        .query_map(params, waiting_gate_step_row_mapper)?
        .map(|r| r.map(|(step, workflow_name, _target_label)| (step, workflow_name)))
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// Gates in the run tree that wait for a person ([`waits_for_person_sql`]): a person gate,
/// `waiting`, no approval recorded, and in a run that has not ended. Oldest first. A
/// `pr_checks` or `pr_approval` gate waits on a resource, not a person, so it isn't listed.
pub(crate) fn waiting_gates_in_tree(
    conn: &Connection,
    run_id: &str,
) -> Result<Vec<WaitGateSummary>> {
    Ok(waiting_gates_in_trees(conn, &[run_id])?
        .remove(run_id)
        .unwrap_or_default()
        .into_iter()
        .map(|gate| gate.summary)
        .collect())
}

/// A gate [`waiting_gates_in_trees`] found: its summary, its step and what the step before it
/// emitted, which classifying the gate reads.
#[derive(Debug, Clone)]
pub(crate) struct WaitingTreeGate {
    pub summary: WaitGateSummary,
    pub step: crate::workflow::WorkflowRunStep,
    pub preceding: PrecedingOutput,
}

/// [`waiting_gates_in_tree`] for the trees of many runs: root → its gates, oldest first, each
/// with its step and the output of the step before it. Two queries, however many trees and
/// gates. A root with no gate is absent.
pub(crate) fn waiting_gates_in_trees(
    conn: &Connection,
    roots: &[&str],
) -> Result<std::collections::HashMap<String, Vec<WaitingTreeGate>>> {
    let rows = person_gate_steps_in_trees(conn, roots)?;
    let steps: Vec<&crate::workflow::WorkflowRunStep> =
        rows.values().flatten().map(|(step, _)| step).collect();
    // A broken lookup must not hide the wait result.
    let preceding = preceding_step_outputs(conn, &steps).unwrap_or_else(|e| {
        tracing::warn!("preceding step lookup failed for the waiting gates: {e}");
        std::collections::HashMap::new()
    });
    Ok(rows
        .into_iter()
        .map(|(root, gates)| {
            let gates = gates
                .into_iter()
                .map(|(step, workflow_name)| {
                    // A step in two trees is in `rows` twice: the output is cloned for each.
                    let output = preceding.get(&step.id).cloned().unwrap_or_default();
                    WaitingTreeGate {
                        summary: gate_summary(&step, workflow_name, output.clone()),
                        step,
                        preceding: output,
                    }
                })
                .collect();
            (root, gates)
        })
        .collect())
}

/// The summary of the waiting gate `step` of a run of `workflow_name`, given the output of the
/// step before it.
fn gate_summary(
    step: &crate::workflow::WorkflowRunStep,
    workflow_name: String,
    preceding: PrecedingOutput,
) -> WaitGateSummary {
    let PrecedingOutput {
        plan_path, context, ..
    } = preceding;
    WaitGateSummary {
        run_id: step.workflow_run_id.clone(),
        workflow_name,
        step_id: step.id.clone(),
        step_name: step.step_name.clone(),
        gate_type: gate_type_or_name(step).to_string(),
        prompt: step.gate_prompt.clone(),
        timeout: step.gate_timeout.clone(),
        options: step
            .gate_options
            .as_deref()
            .map(parse_gate_options)
            .unwrap_or_default(),
        plan_path,
        context,
        waiting_since: step.started_at.clone(),
    }
}

/// The gates an answer to `run_id` can be meant for: those waiting in its run tree, oldest
/// first. With none, the run's own gate that can still be answered although its run ended or
/// its step is only `running`.
pub fn open_gates(conn: &Connection, run_id: &str) -> Result<Vec<OpenGate>> {
    let waiting = waiting_gates_in_tree(conn, run_id)?;
    if !waiting.is_empty() {
        return Ok(waiting.into_iter().map(OpenGate::from).collect());
    }
    Ok(find_waiting_gate(conn, run_id)?
        .map(open_gate_of_step)
        .into_iter()
        .collect())
}

/// The gates to report for `run`: its [`open_gates`], and none once the run has ended. An ended
/// run waits for nobody, although its last gate can still take an answer.
pub fn gates_to_report(conn: &Connection, run: &ConductorWorkflowRun) -> Result<Vec<OpenGate>> {
    if run.status.is_terminal() {
        return Ok(Vec::new());
    }
    open_gates(conn, &run.id)
}

/// Classify one snapshot. `Some` if the run is finished, stalled or waiting at a gate, `None` to keep polling.
///
/// A future progress signal for engines that are alive but stuck (#2837) can extend
/// the "sign of life" set here.
fn evaluate(
    conn: &Connection,
    run_id: &str,
    opts: &WaitOptions,
    started: Instant,
) -> Result<Option<WaitSummary>> {
    let run = load_run(conn, run_id)?;
    let status = run.status.clone();
    let liveness = run_tree_liveness(conn, run_id)?;
    let (age, live_descendants) = (liveness.last_signal_age_secs, liveness.live_descendants);

    if status.is_terminal() {
        // A descendant still driven by a live engine keeps the wait open; orphans with
        // stale leases do not.
        if live_descendants > 0 {
            return Ok(None);
        }
        let outcome = match status {
            WorkflowRunStatus::Completed => WaitOutcome::Completed,
            WorkflowRunStatus::Cancelled => WaitOutcome::Cancelled,
            WorkflowRunStatus::Stopped => WaitOutcome::Stopped,
            _ if run.stop_reason.is_some() => WaitOutcome::Stopped,
            _ => WaitOutcome::Failed,
        };
        return Ok(Some(build_summary(conn, &run, outcome, opts, started)?));
    }

    // A paused run (#3911) has no engine and waits for a person to resume it: not a stall, and
    // its gates wait for the resume, not for an answer. The wait goes on.
    if crate::queue::paused_wait(&run).is_some() {
        return Ok(None);
    }
    // A run suspended for a pool place has no engine. It goes on while a queue runner runs, or
    // for one started outside the queue, while its server does (#4086), which this starts.
    let in_line = crate::queue::waits_for_place(conn, run_id)?
        && crate::queue::outside::serves_run(conn, &crate::waits::root_run_id(conn, run_id)?)?;
    if age.is_some_and(|a| a > opts.stall_after.as_secs() as i64) && !in_line {
        return Ok(Some(build_summary(
            conn,
            &run,
            WaitOutcome::Stalled,
            opts,
            started,
        )?));
    }
    if !opts.through_gates {
        let gates = waiting_gates_in_tree(conn, run_id)?;
        if !gates.is_empty() {
            let mut summary = build_summary(conn, &run, WaitOutcome::GateWaiting, opts, started)?;
            summary.gates = gates;
            return Ok(Some(summary));
        }
    }
    Ok(None)
}

/// Where a run stands right now, for a caller that polls many runs without blocking (the
/// milestone queue runner, #3495). The rules match [`wait_for_workflow_run`]'s, except that
/// there is no stall rule: a run whose engine died without a terminal status stays
/// [`RunClass::Live`]. A live run whose step takes longer than usual, or stopped making progress,
/// is found by [`crate::workflow::step_delay`] (#4003).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunClass {
    /// The run, or a descendant still driven by a live engine, is not finished. `gated` is
    /// true while a human gate in the run tree is waiting.
    Live {
        gated: bool,
    },
    Completed,
    /// The run failed. `pending_resume` is true while a usage-limit resume is coming for it
    /// (#3492): it will be resumed, so it isn't over. That covers three moments: `resume_after`
    /// is recorded; the waiter handed the run to the resume (`resume_after` is cleared but its
    /// live pid stays until the run is `running` again); and the run just failed on a usage
    /// limit and the engine hasn't recorded `resume_after` yet ([`USAGE_RECORD_SETTLE_SECS`]).
    /// It is also true for a moment after a process claimed the run because its engine died.
    /// It is false as soon as a person cancelled the wait of a queue item's ticket run (#4361).
    Failed {
        pending_resume: bool,
        reason: String,
    },
    Cancelled,
    /// The run ended `stopped` on purpose (#3747), with its reason. Never a usage-limit
    /// wait, so no resume is pending. A legacy `conductor-stop:` run is still
    /// [`RunClass::Failed`], with the marker's reason.
    Stopped {
        reason: String,
    },
    /// The run row doesn't exist (deleted).
    Missing,
}

/// How long after a run failed on a usage limit it may take the engine to record
/// `resume_after`: a failed run younger than this with a usage-limit failure and a known
/// reset time is still counted as pending a resume.
const USAGE_RECORD_SETTLE_SECS: i64 = 30;

/// Whether a usage-limit resume is coming for the failed `run`: see [`RunClass::Failed`].
fn resume_pending(
    conn: &Connection,
    run: &ConductorWorkflowRun,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<bool> {
    let state = super::usage_resume::get_usage_resume_state(conn, &run.id)?;
    if let Some(st) = &state {
        if st.resume_after.is_some() {
            return Ok(true);
        }
        let waiter_alive = st
            .waiter_pid
            .and_then(|p| u32::try_from(p).ok())
            .is_some_and(crate::process_utils::pid_is_alive);
        if waiter_alive {
            return Ok(true);
        }
    }
    let parse = crate::usage::parse_time;
    let Some(ended_at) = run.ended_at.as_deref() else {
        return Ok(false);
    };
    let Some(ended) = parse(ended_at) else {
        return Ok(false);
    };
    if (now - ended).num_seconds() >= USAGE_RECORD_SETTLE_SECS {
        return Ok(false);
    }
    // Not "no open pause": the engine opens it just before it records `resume_after`.
    if usage_wait_is_over(conn, &run.id, ended_at)? {
        return Ok(false);
    }
    let since = parse(&run.started_at).unwrap_or(ended - chrono::Duration::days(1));
    Ok(
        crate::usage::limit::detect_usage_limit(conn, &run.id, since, now)?
            .is_some_and(|hit| hit.resets_at.is_some()),
    )
}

/// Classify `run_id` from the database alone. See [`RunClass`].
pub fn classify_run(conn: &Connection, run_id: &str) -> Result<RunClass> {
    classify_run_at(conn, run_id, chrono::Utc::now())
}

/// [`classify_run`] at `now`, which decides whether a usage-limit resume may still be recorded.
/// Whether a descendant is live is still judged by the database's own clock.
pub fn classify_run_at(
    conn: &Connection,
    run_id: &str,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<RunClass> {
    let Some(run) = get_workflow_run(conn, run_id)? else {
        return Ok(RunClass::Missing);
    };
    if run.status.is_terminal() {
        // A descendant still driven by a live engine keeps the run open, as in `wait`.
        if run_tree_liveness(conn, run_id)?.live_descendants > 0 {
            return Ok(RunClass::Live { gated: false });
        }
        return Ok(match run.status {
            WorkflowRunStatus::Completed => RunClass::Completed,
            WorkflowRunStatus::Cancelled => RunClass::Cancelled,
            WorkflowRunStatus::Stopped => RunClass::Stopped {
                reason: first_nonempty([run.stop_reason.as_deref()])
                    .unwrap_or("the run stopped")
                    .to_string(),
            },
            _ => {
                let pending_resume = resume_pending(conn, &run, now)?;
                // A deliberate stop's own reason is the best one to park or report with.
                let reason = first_nonempty([
                    run.stop_reason.as_deref(),
                    run.error.as_deref(),
                    run.result_summary.as_deref(),
                ])
                .unwrap_or("the run failed")
                .to_string();
                RunClass::Failed {
                    pending_resume,
                    reason,
                }
            }
        });
    }
    Ok(RunClass::Live {
        gated: !waiting_gates_in_tree(conn, run_id)?.is_empty(),
    })
}

/// One level of the path of running steps (#4515): a run and the step at work in it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RunningLink {
    /// The run that has the step.
    pub run_id: String,
    /// That run's workflow.
    pub workflow: String,
    pub step_id: String,
    pub step_name: String,
    /// `script`, `workflow` for a `call workflow` step, or `actor` or `reviewer` for an agent.
    pub role: String,
    pub started_at: Option<String>,
}

impl RunningLink {
    /// Seconds the step has run at `now`; `None` when it has no readable start time.
    pub fn running_secs(&self, now: chrono::DateTime<chrono::Utc>) -> Option<i64> {
        self.started_at
            .as_deref()
            .and_then(|since| crate::waits::waited_for(since, now))
            .map(|d| d.num_seconds())
    }
}

/// The step at work in `run_id`, then, through each running `call workflow` step, the one at
/// work in its child run, from the root down. Of several running steps in a run, the latest
/// started. Empty when nothing runs.
pub fn running_step_chain(conn: &Connection, run_id: &str) -> Result<Vec<RunningLink>> {
    let mut chain = Vec::new();
    let mut current = run_id.to_string();
    for _ in 0..MAX_STEP_PATH_DEPTH {
        let steps = get_workflow_steps(conn, &current)?;
        let pick = steps
            .iter()
            .filter(|s| s.status == WorkflowStepStatus::Running)
            .max_by(|a, b| {
                a.started_at
                    .cmp(&b.started_at)
                    .then(a.position.cmp(&b.position))
            });
        let Some(step) = pick else {
            break;
        };
        let workflow = get_workflow_run_unenriched(conn, &current)?
            .map(|run| run.workflow_name.clone())
            .unwrap_or_default();
        chain.push(RunningLink {
            run_id: current.clone(),
            workflow,
            step_id: step.id.clone(),
            step_name: step.step_name.clone(),
            role: step.role.clone(),
            started_at: step.started_at.clone(),
        });
        match (&step.child_run_id, is_workflow_call_step(step)) {
            (Some(child), true) => current = child.clone(),
            _ => break,
        }
    }
    Ok(chain)
}

/// Names the step currently running, following `call workflow` steps into child runs.
///
/// Returns the step names from the root down, plus seconds since the deepest step started.
fn running_step_path(conn: &Connection, run_id: &str) -> Result<(Vec<String>, Option<i64>)> {
    let chain = running_step_chain(conn, run_id)?;
    let running_secs = chain
        .last()
        .and_then(|link| link.running_secs(chrono::Utc::now()));
    Ok((
        chain.into_iter().map(|link| link.step_name).collect(),
        running_secs,
    ))
}

fn format_minutes(secs: u64) -> String {
    let mins = secs / 60;
    if mins < 1 {
        "<1m".into()
    } else if mins < 60 {
        format!("{mins}m")
    } else {
        format!("{}h {:02}m", mins / 60, mins % 60)
    }
}

/// One-line progress message, e.g. `iterate-pr › verify (running 3m)`.
pub fn format_wait_progress(p: &WaitProgress) -> String {
    if let Some(paused) = &p.paused {
        return format!(
            "{} (waited {})",
            paused.describe(),
            format_minutes(p.elapsed_secs)
        );
    }
    if p.step_path.is_empty() {
        return format!("{} (waited {})", p.status, format_minutes(p.elapsed_secs));
    }
    let running = p.step_running_secs.unwrap_or(0).max(0) as u64;
    format!(
        "{} (running {})",
        p.step_path.join(" › "),
        format_minutes(running)
    )
}

/// Block until the run (and its child runs) finish, the run stalls, or `opts.timeout` passes.
///
/// Returns `WorkflowRunNotFound` for an unknown run ID.
pub fn wait_for_workflow_run(
    conn: &Connection,
    run_id: &str,
    opts: &WaitOptions,
) -> Result<WaitSummary> {
    wait_for_workflow_run_with_progress(conn, run_id, opts, &mut |_| {})
}

/// Like [`wait_for_workflow_run`], but calls `on_progress` every `opts.progress_interval`
/// while the run is still going.
pub fn wait_for_workflow_run_with_progress(
    conn: &Connection,
    run_id: &str,
    opts: &WaitOptions,
    on_progress: &mut dyn FnMut(&WaitProgress),
) -> Result<WaitSummary> {
    let started = Instant::now();
    let mut last_progress = Instant::now();
    // `Instant` doesn't advance while the host sleeps, so the confirmation window only
    // counts time the engine could have renewed its lease.
    let mut stall_seen: Option<Instant> = None;
    loop {
        match evaluate(conn, run_id, opts, started)? {
            Some(summary) if summary.outcome == WaitOutcome::Stalled => {
                let since = *stall_seen.get_or_insert_with(|| {
                    tracing::debug!("wait {run_id}: stall seen, confirming");
                    Instant::now()
                });
                // Prefer Stalled over a timeout that passes on the same iteration:
                // it is the more informative answer.
                if since.elapsed() >= opts.stall_confirm {
                    return Ok(summary);
                }
            }
            Some(summary) => return Ok(summary),
            None => stall_seen = None,
        }
        if let Some(timeout) = opts.timeout {
            if started.elapsed() >= timeout {
                return build_summary(
                    conn,
                    &load_run(conn, run_id)?,
                    WaitOutcome::Timeout,
                    opts,
                    started,
                );
            }
        }
        if last_progress.elapsed() >= opts.progress_interval {
            last_progress = Instant::now();
            let snapshot = load_run(conn, run_id).and_then(|run| {
                let (step_path, step_running_secs) = running_step_path(conn, run_id)?;
                Ok(WaitProgress {
                    run_id: run.id.clone(),
                    status: run.status.to_string(),
                    elapsed_secs: started.elapsed().as_secs(),
                    step_path,
                    step_running_secs,
                    paused: crate::queue::paused_wait(&run),
                })
            });
            match snapshot {
                Ok(p) => on_progress(&p),
                Err(e) => tracing::warn!("wait progress lookup failed for {run_id}: {e}"),
            }
        }
        std::thread::sleep(opts.poll_interval);
    }
}

fn fmt_age(age: Option<i64>) -> String {
    age.map(|a| format!("{a}s ago"))
        .unwrap_or_else(|| "never".into())
}

/// Human-readable summary, shared by the CLI and the MCP tool. Starts with `outcome: <x>`.
pub fn format_wait_summary(s: &WaitSummary) -> String {
    let mut out = format!(
        "outcome: {}\nrun: {} ({})\nstatus: {}\nwaited: {}s\n",
        s.outcome.as_str(),
        s.run_id,
        s.workflow_name,
        s.status,
        s.elapsed_secs
    );
    if let Some(reason) = &s.stop_reason {
        out.push_str(&format!("stop reason: {reason}\n"));
    }
    if let Some(err) = &s.error {
        out.push_str(&format!("error: {err}\n"));
    }
    if let Some(step) = &s.last_step {
        let attempt = match (step.attempt, step.max_attempts) {
            (Some(x), Some(y)) => format!(", attempt {x} of up to {y}"),
            _ => String::new(),
        };
        out.push_str(&format!(
            "last step: {} [{}] (iteration {}{attempt})\n",
            step.step_name, step.status, step.iteration
        ));
        if let Some(e) = &step.step_error {
            out.push_str(&format!("  step error: {e}\n"));
        }
        if let Some(id) = &step.child_run_id {
            out.push_str(&format!("  child run: {id}\n"));
        }
        if let Some(c) = &step.cause {
            out.push_str(&format!("  cause: {c}\n"));
        }
        if let Some(c) = &step.context_out {
            out.push_str(&format!("  context: {c}\n"));
        }
    }
    if let Some(r) = &s.review {
        out.push_str(&review_line(r));
        out.push('\n');
    }
    match s.outcome {
        WaitOutcome::Stalled => {
            if let Some(r) = &s.stall_reason {
                out.push_str(&format!("stall reason: {r}\n"));
            }
            out.push_str(&format!(
                "hint: the run has not necessarily ended: the engine may be dead, or the \
                 stall rule may have fired on a slow step. Check `conductor workflow active` \
                 or wait again before `conductor workflow resume {}`.\n",
                s.run_id
            ));
        }
        WaitOutcome::GateWaiting => {
            for g in &s.gates {
                out.push_str(&format!(
                    "gate: {} [{}] in run {} ({})\n",
                    g.step_name, g.gate_type, g.run_id, g.workflow_name
                ));
                out.push_str(&format!("  step ID: {}\n", g.step_id));
                if let Some(p) = &g.prompt {
                    let mut lines = p.lines();
                    out.push_str(&format!("  prompt: {}\n", lines.next().unwrap_or("")));
                    for line in lines {
                        out.push_str(format!("    {line}").trim_end());
                        out.push('\n');
                    }
                }
                if let Some(t) = &g.timeout {
                    out.push_str(&format!("  timeout: {t}\n"));
                }
                if !g.options.is_empty() {
                    out.push_str(&format!("  options: {}\n", g.options.join(", ")));
                }
                if let Some(p) = &g.plan_path {
                    out.push_str(&format!("  plan: {p}\n"));
                }
                if let Some(c) = &g.context {
                    out.push_str("  context:\n");
                    for line in c.lines() {
                        out.push_str(&format!("    {line}\n"));
                    }
                }
                out.push_str(&format!("  approve: {}\n", g.approve_command()));
            }
            out.push_str(
                "hint: waiting for a person. Approve with the command above (or \
                 conductor_approve_gate with the gate's run_id and step_id), then wait again.\n",
            );
        }
        WaitOutcome::Timeout if s.paused.is_some() => {
            if let Some(paused) = &s.paused {
                out.push_str(&format!("paused: {}\n", paused.describe()));
            }
            out.push_str(&format!(
                "hint: the run is paused, which isn't a failure; it goes on after `conductor \
                 workflow resume {}`. Wait again to keep waiting.\n",
                s.run_id
            ));
        }
        WaitOutcome::Timeout => {
            out.push_str(&format!(
                "signals: last signal {}, lease renewed {}, newest step activity {}\n",
                fmt_age(s.last_signal_age_secs),
                fmt_age(s.lease_age_secs),
                fmt_age(s.step_activity_age_secs)
            ));
            out.push_str("hint: run is still in progress; wait again to keep waiting.\n");
        }
        _ => {}
    }
    out
}

#[cfg(test)]
mod tests {
    use super::super::lease::engine_lease_refresh_interval;
    use super::*;

    fn setup() -> Connection {
        crate::test_helpers::setup_db()
    }

    fn insert_run(
        conn: &Connection,
        id: &str,
        parent_wf: Option<&str>,
        status: &str,
        lease_offset: Option<&str>,
        started_offset: &str,
    ) {
        // `parent_run_id` is a NOT NULL FK to agent_runs; reuse one agent run.
        let agent_parent = ensure_agent_run(conn);
        // The offsets in these tests were written for the engine's 30 s lease TTL: "+20 seconds"
        // is a lease renewed 10 s ago. Shift them by the TTL actually in use, so a change of
        // the engine's default (120 s since runkon's retry of a failed renewal) keeps their age.
        let shift = engine_lease_ttl_secs() - 30;
        let lease = lease_offset.map(|o| format!("datetime('now', '{o}', '{shift:+} seconds')"));
        let sql = format!(
            "INSERT INTO workflow_runs \
             (id, workflow_name, worktree_id, parent_run_id, parent_workflow_run_id, status, \
              dry_run, trigger, started_at, iteration, lease_until) \
             VALUES (:id, 'test-wf', 'w1', :agent, :pwf, :status, 0, 'manual', \
                     strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '{started_offset}'), 0, {})",
            lease.unwrap_or_else(|| "NULL".into())
        );
        conn.execute(
            &sql,
            named_params![":id": id, ":agent": agent_parent, ":pwf": parent_wf, ":status": status],
        )
        .unwrap();
    }

    fn ensure_agent_run(conn: &Connection) -> String {
        crate::agent::AgentManager::new(conn)
            .create_run(Some("w1"), "workflow", None)
            .unwrap()
            .id
    }

    fn insert_step(
        conn: &Connection,
        id: &str,
        run_id: &str,
        name: &str,
        started: &str,
        ended: Option<&str>,
    ) {
        let ended_sql = ended
            .map(|o| format!("strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '{o}')"))
            .unwrap_or_else(|| "NULL".into());
        let sql = format!(
            "INSERT INTO workflow_run_steps \
             (id, workflow_run_id, step_name, role, position, status, started_at, ended_at, context_out) \
             VALUES (:id, :run, :name, 'actor', 0, 'completed', \
                     strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '{started}'), {ended_sql}, 'ctx')"
        );
        conn.execute(
            &sql,
            named_params![":id": id, ":run": run_id, ":name": name],
        )
        .unwrap();
    }

    fn set_step(conn: &Connection, id: &str, status: &str, position: i64, result: Option<&str>) {
        conn.execute(
            "UPDATE workflow_run_steps SET status = :s, position = :p, result_text = :r WHERE id = :id",
            named_params![":s": status, ":p": position, ":r": result, ":id": id],
        )
        .unwrap();
    }

    fn opts() -> WaitOptions {
        WaitOptions {
            timeout: None,
            stall_after: Duration::from_secs(60),
            stall_confirm: Duration::ZERO,
            poll_interval: Duration::ZERO,
            progress_interval: DEFAULT_PROGRESS_INTERVAL,
            through_gates: false,
        }
    }

    fn eval(conn: &Connection, id: &str) -> Option<WaitSummary> {
        evaluate(conn, id, &opts(), Instant::now()).unwrap()
    }

    #[test]
    fn terminal_statuses_map_to_outcomes() {
        let conn = setup();
        for (id, status, want) in [
            ("a", "completed", WaitOutcome::Completed),
            ("b", "failed", WaitOutcome::Failed),
            ("c", "cancelled", WaitOutcome::Cancelled),
            ("d", "stopped", WaitOutcome::Stopped),
        ] {
            insert_run(&conn, id, None, status, None, "-1 hours");
            assert_eq!(eval(&conn, id).unwrap().outcome, want);
        }
        assert_eq!(WaitOutcome::Completed.exit_code(), 0);
        assert_eq!(WaitOutcome::Failed.exit_code(), 1);
        assert_eq!(WaitOutcome::Cancelled.exit_code(), 1);
        assert_eq!(WaitOutcome::Stopped.exit_code(), 1);
        assert_eq!(WaitOutcome::Timeout.exit_code(), 2);
        assert_eq!(WaitOutcome::Stalled.exit_code(), 3);
    }

    #[test]
    fn fresh_lease_is_not_stalled() {
        let conn = setup();
        insert_run(&conn, "r", None, "running", Some("+20 seconds"), "-1 hours");
        insert_step(&conn, "s", "r", "old", "-1 hours", Some("-59 minutes"));
        assert!(eval(&conn, "r").is_none());
    }

    #[test]
    fn stale_lease_and_old_steps_is_stalled() {
        let conn = setup();
        insert_run(
            &conn,
            "r",
            None,
            "running",
            Some("-300 seconds"),
            "-1 hours",
        );
        insert_step(&conn, "s", "r", "old", "-1 hours", Some("-300 seconds"));
        let s = eval(&conn, "r").unwrap();
        assert_eq!(s.outcome, WaitOutcome::Stalled);
        assert!(s.last_signal_age_secs.unwrap() >= 299);
    }

    /// A run suspended for a pool place has no engine, but the queue runner resumes it.
    #[test]
    fn a_run_waiting_for_a_place_stalls_only_without_a_queue_runner() {
        let conn = setup();
        insert_run(&conn, "r", None, "running", None, "-1 hours");
        let pool = runkon_pool::PoolKey::new("agent");
        crate::queue::suspend_for_place(&conn, "r", &pool, "implement");

        let s = eval(&conn, "r").unwrap();
        assert_eq!(s.outcome, WaitOutcome::Stalled);
        assert!(s.stall_reason.unwrap().contains("conductor queue run"));

        let lease = chrono::Duration::minutes(1);
        // `evaluate` asks the real clock whether a runner is live (#4448).
        let now = chrono::Utc::now();
        crate::queue::seed_runner_at(&conn, std::process::id(), "test", lease, now);
        assert!(eval(&conn, "r").is_none());
    }

    #[test]
    fn recent_step_blocks_stall() {
        let conn = setup();
        insert_run(
            &conn,
            "r",
            None,
            "running",
            Some("-300 seconds"),
            "-1 hours",
        );
        insert_step(&conn, "s", "r", "recent", "-10 seconds", None);
        assert!(eval(&conn, "r").is_none());
    }

    #[test]
    fn pending_null_lease_falls_back_to_started_at() {
        let conn = setup();
        insert_run(&conn, "fresh", None, "pending", None, "-5 seconds");
        assert!(eval(&conn, "fresh").is_none());
        insert_run(&conn, "old", None, "pending", None, "-300 seconds");
        assert_eq!(eval(&conn, "old").unwrap().outcome, WaitOutcome::Stalled);
    }

    #[test]
    fn child_with_fresh_lease_keeps_wait_alive() {
        let conn = setup();
        insert_run(
            &conn,
            "root",
            None,
            "running",
            Some("-300 seconds"),
            "-1 hours",
        );
        insert_run(
            &conn,
            "kid",
            Some("root"),
            "running",
            Some("+20 seconds"),
            "-1 hours",
        );
        assert!(eval(&conn, "root").is_none());
    }

    #[test]
    fn terminal_root_waits_for_live_child_but_ignores_orphan() {
        let conn = setup();
        insert_run(&conn, "root", None, "completed", None, "-1 hours");
        insert_run(
            &conn,
            "kid",
            Some("root"),
            "running",
            Some("+20 seconds"),
            "-1 hours",
        );
        assert!(eval(&conn, "root").is_none());

        conn.execute(
            "UPDATE workflow_runs SET lease_until = datetime('now', '-300 seconds') WHERE id = 'kid'",
            [],
        )
        .unwrap();
        assert_eq!(eval(&conn, "root").unwrap().outcome, WaitOutcome::Completed);
    }

    #[test]
    fn zero_timeout_returns_timeout() {
        let conn = setup();
        insert_run(
            &conn,
            "r",
            None,
            "running",
            Some("+20 seconds"),
            "-1 minutes",
        );
        let o = WaitOptions {
            timeout: Some(Duration::ZERO),
            ..opts()
        };
        let s = wait_for_workflow_run(&conn, "r", &o).unwrap();
        assert_eq!(s.outcome, WaitOutcome::Timeout);
        assert_eq!(s.outcome.exit_code(), 2);
    }

    /// A run paused at its gate (#3911), with no engine and no lease since an hour.
    fn paused_at_a_gate(conn: &Connection) {
        insert_run(conn, "r", None, "waiting", None, "-1 hours");
        insert_gate_step(conn, "g", "r", "review", 1, "waiting", None, false);
        let paused = serde_json::json!({
            "type": "paused",
            "run_id": "r",
            "by": "devin",
            "reason": "an upgrade",
            "step": "review",
            "since": "2026-12-24T10:00:00Z",
        });
        conn.execute(
            "UPDATE workflow_runs SET blocked_on = :w, pause_requested_by = 'devin', \
             pause_reason = 'an upgrade', pause_requested_at = '2026-12-24T09:59:00Z' \
             WHERE id = 'r'",
            named_params![":w": paused.to_string()],
        )
        .unwrap();
    }

    #[test]
    fn a_paused_run_is_waited_through_and_neither_stalls_nor_waits_for_a_person() {
        let conn = setup();
        paused_at_a_gate(&conn);
        assert!(eval(&conn, "r").is_none(), "no stall and no gate_waiting");

        let o = WaitOptions {
            timeout: Some(Duration::ZERO),
            ..opts()
        };
        let s = wait_for_workflow_run(&conn, "r", &o).unwrap();
        assert_eq!(s.outcome, WaitOutcome::Timeout);
        assert_eq!(s.outcome.exit_code(), 2, "the exit codes are as before");
        let paused = crate::waits::ResourceWait::Paused {
            by: "devin".into(),
            reason: Some("an upgrade".into()),
            since: "2026-12-24T10:00:00Z".into(),
            step: "review".into(),
        };
        assert_eq!(s.paused.as_ref(), Some(&paused));
        let json = serde_json::to_value(&s).unwrap();
        assert_eq!(json["paused"]["kind"], "paused");
        assert_eq!(json["paused"]["step"], "review");
        let text = format_wait_summary(&s);
        assert!(
            text.contains("paused: Paused by devin since 2026-12-24T10:00:00Z, before step review"),
            "{text}"
        );
    }

    /// The #3504 wake case: the lease was last renewed ~600 s ago (the machine slept), and
    /// the engine renews it right after the first poll. Before the confirmation window the
    /// first poll returned `Stalled`; now the run is still going when the timeout passes.
    #[test]
    fn wake_from_sleep_does_not_report_stall_when_lease_is_renewed() {
        let conn = setup();
        insert_run(
            &conn,
            "r",
            None,
            "running",
            Some("-570 seconds"),
            "-10 minutes",
        );
        let o = WaitOptions {
            timeout: Some(Duration::from_millis(600)),
            stall_confirm: Duration::from_millis(300),
            progress_interval: Duration::ZERO,
            poll_interval: Duration::from_millis(10),
            ..opts()
        };
        let s = wait_for_workflow_run_with_progress(&conn, "r", &o, &mut |_| {
            conn.execute(
                &format!(
                    "UPDATE workflow_runs SET lease_until = datetime('now', '+{} seconds')",
                    engine_lease_ttl_secs()
                ),
                [],
            )
            .unwrap();
        })
        .unwrap();
        assert_eq!(s.outcome, WaitOutcome::Timeout);
    }

    #[test]
    fn stall_that_persists_is_reported_after_confirm_window() {
        let conn = setup();
        insert_run(
            &conn,
            "r",
            None,
            "running",
            Some("-570 seconds"),
            "-10 minutes",
        );
        let confirm = Duration::from_millis(100);
        // The wait returns as soon as the stall is confirmed; the timeout is only a
        // backstop, long enough that a busy machine can't hit it first.
        let o = WaitOptions {
            timeout: Some(Duration::from_secs(60)),
            stall_confirm: confirm,
            poll_interval: Duration::from_millis(10),
            ..opts()
        };
        let started = Instant::now();
        let s = wait_for_workflow_run(&conn, "r", &o).unwrap();
        assert_eq!(s.outcome, WaitOutcome::Stalled);
        assert!(started.elapsed() >= confirm);
        assert!(s.stall_reason.is_some());
    }

    #[test]
    fn default_stall_confirm_exceeds_lease_refresh_interval() {
        let d = WaitOptions::default();
        assert!(d.stall_confirm > engine_lease_refresh_interval());
        assert!(d.stall_confirm < d.stall_after);
    }

    #[test]
    fn unknown_run_is_error() {
        let conn = setup();
        let err = wait_for_workflow_run(&conn, "nope", &opts()).unwrap_err();
        assert!(matches!(err, ConductorError::WorkflowRunNotFound { .. }));
    }

    #[test]
    fn mixed_timestamp_formats_compare_correctly() {
        // lease_until is `YYYY-MM-DD HH:MM:SS`, started_at is RFC 3339 on the same day (#3076).
        let conn = setup();
        insert_run(
            &conn,
            "r",
            None,
            "running",
            Some("+20 seconds"),
            "-30 seconds",
        );
        let age = run_tree_liveness(&conn, "r").unwrap().last_signal_age_secs;
        // Newest signal is the lease renewal (~10s ago), so never negative and never ~a day.
        assert!((0..=12).contains(&age.unwrap()), "age was {age:?}");
        assert!(eval(&conn, "r").is_none());
    }

    #[test]
    fn future_lease_gives_non_negative_age() {
        let conn = setup();
        insert_run(&conn, "r", None, "running", Some("+25 seconds"), "-1 hours");
        insert_step(&conn, "s", "r", "old", "-1 hours", Some("-59 minutes"));
        let age = run_tree_liveness(&conn, "r").unwrap().last_signal_age_secs;
        assert!((0..=8).contains(&age.unwrap()), "age was {age:?}");
    }

    #[test]
    fn grace_lease_longer_than_ttl_clamps_to_zero() {
        let conn = setup();
        insert_run(&conn, "r", None, "running", Some("+60 seconds"), "-1 hours");
        insert_step(&conn, "s", "r", "old", "-1 hours", Some("-59 minutes"));
        let age = run_tree_liveness(&conn, "r").unwrap().last_signal_age_secs;
        assert_eq!(age, Some(0));
        assert!(eval(&conn, "r").is_none());
    }

    #[test]
    fn expired_lease_stalls_from_last_renewal() {
        let conn = setup();
        insert_run(&conn, "r", None, "running", Some("-35 seconds"), "-1 hours");
        insert_step(&conn, "s", "r", "old", "-1 hours", Some("-59 minutes"));
        let s = eval(&conn, "r").unwrap();
        assert_eq!(s.outcome, WaitOutcome::Stalled);
        assert!(s.last_signal_age_secs.unwrap() >= 64);
    }

    #[test]
    fn last_step_is_latest_started_with_context() {
        let conn = setup();
        insert_run(&conn, "r", None, "failed", None, "-1 hours");
        insert_step(
            &conn,
            "s1",
            "r",
            "first",
            "-50 minutes",
            Some("-49 minutes"),
        );
        insert_step(
            &conn,
            "s2",
            "r",
            "second",
            "-40 minutes",
            Some("-39 minutes"),
        );
        let s = eval(&conn, "r").unwrap();
        let step = s.last_step.unwrap();
        assert_eq!(step.step_name, "second");
        assert_eq!(step.context_out.as_deref(), Some("ctx"));
        let text = format_wait_summary(&WaitSummary {
            last_step: Some(step),
            ..s
        });
        assert!(text.starts_with("outcome: failed"));
        assert!(text.contains("second"));
    }

    #[test]
    fn failed_last_step_populates_step_error() {
        let conn = setup();
        insert_run(&conn, "r", None, "failed", None, "-1 hours");
        insert_step(&conn, "s", "r", "boom", "-50 minutes", Some("-49 minutes"));
        set_step(&conn, "s", "failed", 0, Some("it broke"));
        let step = eval(&conn, "r").unwrap().last_step.unwrap();
        assert_eq!(step.status, "failed");
        assert_eq!(step.step_error.as_deref(), Some("it broke"));
    }

    /// Parent run `r` whose only step has the given role/status and points at failed child `c`,
    /// which has a failed leaf step.
    fn setup_parent_with_child(role: &str, status: &str) -> Connection {
        use crate::test_helpers::{insert_test_wf_run, insert_test_wf_step};
        let conn = setup();
        insert_test_wf_run(&conn, "r", "parent", "failed", None);
        insert_test_wf_run(&conn, "c", "child", "failed", None);
        insert_test_wf_step(
            &conn,
            "s",
            "r",
            "workflow:child",
            role,
            status,
            0,
            "2026-01-01T00:00:01Z",
            Some("c"),
            Some("Sub-workflow 'child' failed"),
        );
        insert_test_wf_step(
            &conn,
            "leaf",
            "c",
            "submit",
            "script",
            "failed",
            0,
            "2026-01-01T00:00:02Z",
            None,
            Some("exited 1"),
        );
        conn
    }

    #[test]
    fn failed_workflow_step_reports_nested_cause() {
        let conn = setup_parent_with_child("workflow", "failed");
        let step = eval(&conn, "r").unwrap().last_step.unwrap();
        assert_eq!(step.child_run_id.as_deref(), Some("c"));
        assert_eq!(step.cause.as_deref(), Some("submit: exited 1"));
    }

    #[test]
    fn failed_non_workflow_step_ignores_child_run_id() {
        // An agent step's `child_run_id` is an agent run ID, not a workflow run.
        let conn = setup_parent_with_child("actor", "failed");
        let step = eval(&conn, "r").unwrap().last_step.unwrap();
        assert_eq!(step.child_run_id, None);
        assert_eq!(step.cause, None);
    }

    #[test]
    fn non_failed_workflow_step_has_child_but_no_cause() {
        let conn = setup_parent_with_child("workflow", "running");
        let step = eval(&conn, "r").unwrap().last_step.unwrap();
        assert_eq!(step.child_run_id.as_deref(), Some("c"));
        assert_eq!(step.cause, None);
    }

    #[test]
    fn non_failed_step_has_no_step_error() {
        let conn = setup();
        insert_run(&conn, "r", None, "failed", None, "-1 hours");
        insert_step(&conn, "s", "r", "ok", "-50 minutes", Some("-49 minutes"));
        set_step(&conn, "s", "completed", 0, Some("fine"));
        assert!(eval(&conn, "r")
            .unwrap()
            .last_step
            .unwrap()
            .step_error
            .is_none());
    }

    #[test]
    fn run_without_steps_has_no_last_step() {
        let conn = setup();
        insert_run(&conn, "r", None, "failed", None, "-1 hours");
        assert!(eval(&conn, "r").unwrap().last_step.is_none());
    }

    #[test]
    fn last_step_ties_break_by_position() {
        let conn = setup();
        insert_run(&conn, "r", None, "failed", None, "-1 hours");
        conn.execute(
            "INSERT INTO workflow_run_steps \
             (id, workflow_run_id, step_name, role, position, status, started_at) \
             VALUES ('a', 'r', 'low', 'actor', 1, 'completed', '2026-01-01T00:00:00Z'), \
                    ('b', 'r', 'high', 'actor', 2, 'completed', '2026-01-01T00:00:00Z')",
            [],
        )
        .unwrap();
        let step = eval(&conn, "r").unwrap().last_step.unwrap();
        assert_eq!(step.step_name, "high");
    }

    fn summary(outcome: WaitOutcome) -> WaitSummary {
        WaitSummary {
            run_id: "run1".into(),
            workflow_name: "wf".into(),
            outcome,
            status: "running".into(),
            error: None,
            stop_reason: None,
            elapsed_secs: 5,
            last_signal_age_secs: Some(123),
            stall_reason: None,
            last_signal_at: None,
            lease_age_secs: None,
            step_activity_age_secs: None,
            step_activity_at: None,
            stall_after_secs: 60,
            last_step: None,
            gates: Vec::new(),
            paused: None,
            review: None,
        }
    }

    fn failed_run_with_step_text(id: &str, text: Option<&str>) -> Connection {
        let conn = setup();
        insert_run(&conn, id, None, "failed", None, "-1 minutes");
        insert_step(
            &conn,
            "s1",
            id,
            "check-pr-ready",
            "-1 minutes",
            Some("-30 seconds"),
        );
        set_step(&conn, "s1", "failed", 0, text);
        conn
    }

    #[test]
    fn a_stopped_run_reports_the_stop_outcome_and_its_error_as_reason() {
        let conn = setup();
        insert_run(&conn, "r", None, "stopped", None, "-1 minutes");
        conn.execute(
            "UPDATE workflow_runs SET error = 'not merged: review is stale' WHERE id = 'r'",
            [],
        )
        .unwrap();
        let s = eval(&conn, "r").unwrap();
        assert_eq!(s.outcome, WaitOutcome::Stopped);
        assert_eq!(s.outcome.exit_code(), 1);
        assert_eq!(s.status, "stopped");
        assert_eq!(
            s.stop_reason.as_deref(),
            Some("not merged: review is stale")
        );
        assert_eq!(
            classify_run(&conn, "r").unwrap(),
            RunClass::Stopped {
                reason: "not merged: review is stale".into()
            }
        );
    }

    #[test]
    fn a_stopped_child_does_not_keep_the_tree_live() {
        let conn = setup();
        insert_run(&conn, "p", None, "stopped", None, "-1 minutes");
        // A stopped child whose lease hasn't expired yet is still over.
        insert_run(
            &conn,
            "c",
            Some("p"),
            "stopped",
            Some("+60 seconds"),
            "-1 minutes",
        );
        assert_eq!(eval(&conn, "p").unwrap().outcome, WaitOutcome::Stopped);
    }

    #[test]
    fn legacy_stopped_run_reports_the_stop_outcome_and_reason() {
        let conn = failed_run_with_step_text(
            "r",
            Some("Script 'x' exited with code 1\nconductor-stop: not merged: review is stale"),
        );
        let s = eval(&conn, "r").unwrap();
        assert_eq!(s.outcome, WaitOutcome::Stopped);
        assert_eq!(s.outcome.exit_code(), 1);
        assert_eq!(s.outcome.as_str(), "stopped");
        assert_eq!(
            s.stop_reason.as_deref(),
            Some("not merged: review is stale")
        );
        let json = serde_json::to_value(&s).unwrap();
        assert_eq!(json["outcome"], "stopped");
        assert_eq!(json["stop_reason"], "not merged: review is stale");
        let text = format_wait_summary(&s);
        assert!(text.starts_with("outcome: stopped\n"));
        assert!(text.contains("stop reason: not merged: review is stale\n"));
        assert!(matches!(
            classify_run(&conn, "r").unwrap(),
            RunClass::Failed { reason, .. } if reason == "not merged: review is stale"
        ));
    }

    #[test]
    fn failed_run_without_a_marker_stays_failed() {
        let conn = failed_run_with_step_text("r", Some("Script 'x' exited with code 1\nboom"));
        let s = eval(&conn, "r").unwrap();
        assert_eq!(s.outcome, WaitOutcome::Failed);
        assert_eq!(s.stop_reason, None);
        let json = serde_json::to_value(&s).unwrap();
        assert!(!json.as_object().unwrap().contains_key("stop_reason"));
    }

    #[test]
    fn format_includes_error_and_step_error_lines() {
        let text = format_wait_summary(&WaitSummary {
            error: Some("engine died".into()),
            last_step: Some(WaitStepSummary {
                step_name: "build".into(),
                status: "failed".into(),
                iteration: 2,
                step_error: Some("exit 1".into()),
                child_run_id: Some("child1".into()),
                cause: Some("inner: exited 1".into()),
                context_out: Some("partial".into()),
                started_at: None,
                ended_at: None,
                attempt: None,
                max_attempts: None,
            }),
            ..summary(WaitOutcome::Failed)
        });
        assert!(text.contains("error: engine died\n"));
        assert!(text.contains("last step: build [failed] (iteration 2)"));
        assert!(text.contains("  step error: exit 1\n"));
        assert!(text.contains("  child run: child1\n"));
        assert!(text.contains("  cause: inner: exited 1\n"));
        assert!(text.contains("  context: partial\n"));
        assert!(!text.contains("hint:"));
    }

    fn set_snapshot(conn: &Connection, run_id: &str, wf: &str) {
        let def = runkon_flow::dsl::parse_workflow_str(wf, "t.wf").unwrap();
        conn.execute(
            "UPDATE workflow_runs SET definition_snapshot = :s WHERE id = :id",
            named_params![":s": serde_json::to_string(&def).unwrap(), ":id": run_id],
        )
        .unwrap();
    }

    #[test]
    fn last_step_carries_attempt_for_a_repeated_step() {
        let conn = setup();
        insert_run(&conn, "r", None, "completed", None, "-1 hours");
        set_snapshot(
            &conn,
            "r",
            "workflow wf {\n  script verify {\n    run = \"v.sh\"\n  }\n  script fix {\n    run = \"f.sh\"\n  }\n  script verify {\n    run = \"v.sh\"\n  }\n  script verify {\n    run = \"v.sh\"\n  }\n}\n",
        );
        insert_step(
            &conn,
            "s1",
            "r",
            "verify",
            "-3 minutes",
            Some("-150 seconds"),
        );
        insert_step(&conn, "s2", "r", "fix", "-2 minutes", Some("-90 seconds"));
        insert_step(
            &conn,
            "s3",
            "r",
            "verify",
            "-1 minutes",
            Some("-30 seconds"),
        );
        set_step(&conn, "s2", "completed", 1, None);
        set_step(&conn, "s3", "completed", 2, None);

        let s = eval(&conn, "r").unwrap();
        let last = s.last_step.as_ref().unwrap();
        assert_eq!(last.step_name, "verify");
        assert_eq!((last.attempt, last.max_attempts), (Some(2), Some(3)));
        let json = serde_json::to_value(&s).unwrap();
        assert_eq!(json["last_step"]["attempt"], 2);
        assert_eq!(json["last_step"]["max_attempts"], 3);
        assert!(format_wait_summary(&s)
            .contains("last step: verify [completed] (iteration 0, attempt 2 of up to 3)"));
    }

    #[test]
    fn last_step_omits_attempt_for_a_run_once_step() {
        let conn = setup();
        insert_run(&conn, "r", None, "completed", None, "-1 hours");
        set_snapshot(
            &conn,
            "r",
            "workflow wf {\n  script build {\n    run = \"b.sh\"\n  }\n}\n",
        );
        insert_step(&conn, "s1", "r", "build", "-3 minutes", Some("-2 minutes"));

        let s = eval(&conn, "r").unwrap();
        let last = s.last_step.as_ref().unwrap();
        assert_eq!((last.attempt, last.max_attempts), (None, None));
        let json = serde_json::to_value(&s).unwrap();
        let step = json["last_step"].as_object().unwrap();
        assert!(!step.contains_key("attempt"));
        assert!(!step.contains_key("max_attempts"));
        assert!(!format_wait_summary(&s).contains("attempt"));
    }

    #[test]
    fn format_stalled_names_reason_and_does_not_say_resume_unconditionally() {
        let text = format_wait_summary(&WaitSummary {
            stall_reason: Some("no lease renewal or step activity for 123s".into()),
            ..summary(WaitOutcome::Stalled)
        });
        assert!(text.starts_with("outcome: stalled"));
        assert!(text.contains("stall reason: no lease renewal or step activity for 123s"));
        assert!(text.contains("conductor workflow active"));
        assert!(text.contains("not necessarily ended"));
    }

    #[test]
    fn stalled_summary_carries_reason_and_breakdown() {
        let conn = setup();
        insert_run(&conn, "r", None, "running", Some("-35 seconds"), "-1 hours");
        insert_step(&conn, "s", "r", "old", "-10 minutes", Some("-5 minutes"));
        let s = eval(&conn, "r").unwrap();
        assert_eq!(s.outcome, WaitOutcome::Stalled);
        let reason = s.stall_reason.clone().unwrap();
        assert!(reason.contains("lease last renewed"), "{reason}");
        assert!(reason.contains("newest step activity"), "{reason}");
        assert!(reason.contains("threshold 60s"), "{reason}");
        assert_eq!(s.stall_after_secs, 60);
        assert!(s.lease_age_secs.unwrap() >= 64);
        assert!((299..=305).contains(&s.step_activity_age_secs.unwrap()));
        assert_eq!(s.last_signal_age_secs, s.lease_age_secs);
        assert!(s.last_signal_at.is_some() && s.step_activity_at.is_some());
    }

    #[test]
    fn fresh_lease_old_steps_reports_small_lease_age_on_timeout() {
        let conn = setup();
        insert_run(&conn, "r", None, "running", Some("+20 seconds"), "-1 hours");
        insert_step(&conn, "s", "r", "old", "-1 hours", Some("-59 minutes"));
        let run = load_run(&conn, "r").unwrap();
        let s = build_summary(&conn, &run, WaitOutcome::Timeout, &opts(), Instant::now()).unwrap();
        assert!(s.stall_reason.is_none());
        assert!(s.lease_age_secs.unwrap() <= 12);
        assert!(s.step_activity_age_secs.unwrap() >= 3500);
        let text = format_wait_summary(&s);
        assert!(text.contains("signals: last signal"), "{text}");
    }

    #[test]
    fn run_without_steps_has_no_step_activity() {
        let conn = setup();
        insert_run(&conn, "r", None, "running", Some("-35 seconds"), "-1 hours");
        let s = eval(&conn, "r").unwrap();
        assert!(s.step_activity_age_secs.is_none());
        assert!(s.step_activity_at.is_none());
        assert!(s.stall_reason.unwrap().contains("no step activity"));
    }

    #[test]
    fn descendant_lease_counts_toward_lease_age() {
        let conn = setup();
        insert_run(
            &conn,
            "root",
            None,
            "running",
            Some("-35 seconds"),
            "-1 hours",
        );
        insert_run(
            &conn,
            "kid",
            Some("root"),
            "running",
            Some("+20 seconds"),
            "-1 hours",
        );
        let l = run_tree_liveness(&conn, "root").unwrap();
        assert!(l.lease_age_secs.unwrap() <= 12, "{l:?}");
    }

    #[test]
    fn format_timeout_hint() {
        let text = format_wait_summary(&summary(WaitOutcome::Timeout));
        assert!(text.starts_with("outcome: timeout"));
        assert!(text.contains("hint: run is still in progress"));
    }

    #[test]
    fn with_overrides_applies_or_falls_back() {
        let d = WaitOptions::default();
        let o = WaitOptions::with_overrides(None, None, false);
        assert_eq!(o.timeout, None);
        assert_eq!(o.stall_after, d.stall_after);
        let o = WaitOptions::with_overrides(
            Some(Duration::from_secs(7)),
            Some(Duration::from_secs(9)),
            false,
        );
        assert_eq!(o.timeout, Some(Duration::from_secs(7)));
        assert_eq!(o.stall_after, Duration::from_secs(9));
        assert_eq!(o.poll_interval, d.poll_interval);
    }

    #[test]
    fn descendant_count_excludes_root() {
        let conn = setup();
        insert_run(
            &conn,
            "root",
            None,
            "running",
            Some("+20 seconds"),
            "-1 hours",
        );
        assert_eq!(
            run_tree_liveness(&conn, "root").unwrap().live_descendants,
            0
        );
        insert_run(
            &conn,
            "kid",
            Some("root"),
            "running",
            Some("+20 seconds"),
            "-1 hours",
        );
        assert_eq!(
            run_tree_liveness(&conn, "root").unwrap().live_descendants,
            1
        );
    }

    #[test]
    fn progress_callback_fires_while_running() {
        let conn = setup();
        insert_run(
            &conn,
            "r",
            None,
            "running",
            Some("+20 seconds"),
            "-1 minutes",
        );
        // The test ends the wait itself (#4648): the callback sleeps past the old 30 ms
        // timeout, then completes the run. The 60 s timeout is only a backstop, so a
        // slow first poll on a busy machine can't decide the result.
        let o = WaitOptions {
            timeout: Some(Duration::from_secs(60)),
            progress_interval: Duration::ZERO,
            poll_interval: Duration::from_millis(5),
            ..opts()
        };
        let mut msgs = Vec::new();
        let started = Instant::now();
        let s = wait_for_workflow_run_with_progress(&conn, "r", &o, &mut |p| {
            msgs.push(p.clone());
            std::thread::sleep(Duration::from_millis(50));
            conn.execute(
                "UPDATE workflow_runs SET status = 'completed' WHERE id = 'r'",
                [],
            )
            .unwrap();
        })
        .unwrap();
        assert_eq!(s.outcome, WaitOutcome::Completed);
        assert!(started.elapsed() >= Duration::from_millis(50));
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].run_id, "r");
        assert_eq!(msgs[0].status, "running");
    }

    #[test]
    fn progress_callback_silent_for_terminal_run() {
        let conn = setup();
        insert_run(&conn, "r", None, "completed", None, "-1 hours");
        let o = WaitOptions {
            progress_interval: Duration::ZERO,
            ..opts()
        };
        let mut calls = 0;
        let s = wait_for_workflow_run_with_progress(&conn, "r", &o, &mut |_| calls += 1).unwrap();
        assert_eq!(s.outcome, WaitOutcome::Completed);
        assert_eq!(calls, 0);
    }

    #[test]
    fn running_step_path_follows_call_workflow_into_child() {
        let conn = setup_parent_with_child("workflow", "running");
        conn.execute(
            "UPDATE workflow_run_steps SET status = 'running' WHERE id = 'leaf'",
            [],
        )
        .unwrap();
        let (path, secs) = running_step_path(&conn, "r").unwrap();
        assert_eq!(
            path,
            vec!["workflow:child".to_string(), "submit".to_string()]
        );
        assert!(secs.is_some());
    }

    #[test]
    fn running_step_path_empty_when_nothing_running() {
        let conn = setup();
        insert_run(&conn, "r", None, "running", Some("+20 seconds"), "-1 hours");
        insert_step(&conn, "s", "r", "done", "-50 minutes", Some("-49 minutes"));
        let (path, secs) = running_step_path(&conn, "r").unwrap();
        assert!(path.is_empty());
        assert_eq!(secs, None);
    }

    #[test]
    fn format_progress_with_and_without_steps() {
        let p = WaitProgress {
            run_id: "r".into(),
            status: "running".into(),
            elapsed_secs: 300,
            step_path: vec!["iterate-pr".into(), "verify".into()],
            step_running_secs: Some(190),
            paused: None,
        };
        assert_eq!(format_wait_progress(&p), "iterate-pr › verify (running 3m)");
        let p = WaitProgress {
            step_path: vec![],
            step_running_secs: None,
            ..p
        };
        assert_eq!(format_wait_progress(&p), "running (waited 5m)");
        assert_eq!(format_minutes(30), "<1m");
        assert_eq!(format_minutes(3900), "1h 05m");
    }

    #[allow(clippy::too_many_arguments)]
    fn insert_gate_step(
        conn: &Connection,
        id: &str,
        run_id: &str,
        name: &str,
        position: i64,
        status: &str,
        options_json: Option<&str>,
        approved: bool,
    ) {
        conn.execute(
            "INSERT INTO workflow_run_steps \
             (id, workflow_run_id, step_name, role, position, status, started_at, gate_type, \
              gate_prompt, gate_timeout, gate_options, gate_approved_at) \
             VALUES (:id, :run, :name, 'gate', :pos, :status, \
                     strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '-10 seconds'), 'human_review', \
                     'Review {{plan_path}}', '24h', :opts, \
                     CASE WHEN :approved THEN strftime('%Y-%m-%dT%H:%M:%SZ', 'now') END)",
            named_params![
                ":id": id, ":run": run_id, ":name": name, ":pos": position,
                ":status": status, ":opts": options_json, ":approved": approved
            ],
        )
        .unwrap();
    }

    fn live_run(conn: &Connection, id: &str) {
        insert_run(conn, id, None, "running", Some("+20 seconds"), "-1 hours");
    }

    fn set_gate_type(conn: &Connection, step_id: &str, gate_type: &str) {
        conn.execute(
            "UPDATE workflow_run_steps SET gate_type = ?2 WHERE id = ?1",
            [step_id, gate_type],
        )
        .unwrap();
    }

    fn gate_ids(gates: &[OpenGate]) -> Vec<&str> {
        gates.iter().map(|g| g.step_id.as_str()).collect()
    }

    /// `waiting_gates_in_tree` lists only gates that wait for a person (#3925).
    #[test]
    fn waiting_gates_in_tree_lists_person_gates_only() {
        let conn = setup();
        live_run(&conn, "r");
        insert_run(
            &conn,
            "c",
            Some("r"),
            "waiting",
            Some("+20 seconds"),
            "-1 hours",
        );
        insert_gate_step(&conn, "person", "c", "plan", 1, "waiting", None, false);
        insert_gate_step(&conn, "opening", "r", "review", 2, "running", None, false);
        insert_gate_step(&conn, "ci", "r", "ci", 3, "waiting", None, false);
        set_gate_type(&conn, "ci", "pr_checks");
        insert_gate_step(&conn, "pr", "r", "pr", 4, "waiting", None, false);
        set_gate_type(&conn, "pr", "pr_approval");
        insert_gate_step(&conn, "answered", "r", "old", 5, "waiting", None, true);
        let ids: Vec<String> = waiting_gates_in_tree(&conn, "r")
            .unwrap()
            .into_iter()
            .map(|g| g.step_id)
            .collect();
        assert_eq!(ids, ["person"]);
    }

    /// `list_person_waiting_gates` lists only gates that wait for a person, with their
    /// run's target label, in any run, a queue item's run included (#3928).
    #[test]
    fn list_person_waiting_gates_lists_person_gates_in_every_run() {
        let conn = setup();
        live_run(&conn, "r");
        conn.execute(
            "UPDATE workflow_runs SET target_label = 'repo/wt' WHERE id = 'r'",
            [],
        )
        .unwrap();
        insert_gate_step(&conn, "ci", "r", "ci", 1, "waiting", None, false);
        set_gate_type(&conn, "ci", "pr_checks");
        insert_gate_step(&conn, "pr", "r", "pr", 2, "waiting", None, false);
        set_gate_type(&conn, "pr", "pr_approval");
        insert_gate_step(&conn, "answered", "r", "old", 3, "waiting", None, true);
        set_gate_type(&conn, "answered", "human_approval");
        insert_gate_step(&conn, "person", "r", "plan", 4, "waiting", None, false);

        live_run(&conn, "q");
        insert_gate_step(&conn, "queued", "q", "plan", 1, "waiting", None, false);
        crate::waits::test_support::queue_item(&conn, "item", "running", Some("q"), None);

        let gates = super::list_person_waiting_gates(&conn).unwrap();
        let mut ids: Vec<&str> = gates.iter().map(|(s, _, _)| s.id.as_str()).collect();
        ids.sort();
        assert_eq!(ids, ["person", "queued"]);
        let (_, _, label) = gates.iter().find(|(s, _, _)| s.id == "person").unwrap();
        assert_eq!(label.as_deref(), Some("repo/wt"));
    }

    /// With no gate waiting for a person, `open_gates` falls back to the run's newest gate
    /// that can still take an answer, of any type; `gates_to_report` gives none once the run
    /// has ended (#3925).
    #[test]
    fn open_gates_falls_back_to_a_gate_that_takes_an_answer() {
        let conn = setup();
        live_run(&conn, "r");
        insert_gate_step(&conn, "opening", "r", "review", 1, "running", None, false);
        assert_eq!(gate_ids(&open_gates(&conn, "r").unwrap()), ["opening"]);

        insert_gate_step(&conn, "ci", "r", "ci", 2, "waiting", None, false);
        set_gate_type(&conn, "ci", "pr_checks");
        assert_eq!(gate_ids(&open_gates(&conn, "r").unwrap()), ["ci"]);
        let run = super::super::queries::get_workflow_run(&conn, "r")
            .unwrap()
            .unwrap();
        assert_eq!(gate_ids(&gates_to_report(&conn, &run).unwrap()), ["ci"]);

        conn.execute(
            "UPDATE workflow_runs SET status = 'failed' WHERE id = 'r'",
            [],
        )
        .unwrap();
        let run = super::super::queries::get_workflow_run(&conn, "r")
            .unwrap()
            .unwrap();
        assert!(gates_to_report(&conn, &run).unwrap().is_empty());
        // An ended run's gate can still take an answer.
        assert_eq!(gate_ids(&open_gates(&conn, "r").unwrap()), ["ci"]);
    }

    #[test]
    fn root_waiting_gate_returns_gate_waiting() {
        let conn = setup();
        live_run(&conn, "r");
        insert_gate_step(&conn, "g", "r", "human_review", 1, "waiting", None, false);
        let s = eval(&conn, "r").unwrap();
        assert_eq!(s.outcome, WaitOutcome::GateWaiting);
        assert_eq!(s.outcome.exit_code(), 4);
        assert_eq!(s.outcome.as_str(), "gate_waiting");
        assert_eq!(s.gates.len(), 1);
        let g = &s.gates[0];
        assert_eq!(g.run_id, "r");
        assert_eq!(g.step_name, "human_review");
        assert_eq!(g.gate_type, "human_review");
        assert_eq!(g.prompt.as_deref(), Some("Review {{plan_path}}"));
        assert_eq!(g.timeout.as_deref(), Some("24h"));
        assert!(g.options.is_empty());
        assert_eq!(g.plan_path, None);
    }

    #[test]
    fn child_waiting_gate_reports_child_run() {
        let conn = setup();
        live_run(&conn, "root");
        insert_run(
            &conn,
            "kid",
            Some("root"),
            "running",
            Some("+20 seconds"),
            "-1 hours",
        );
        insert_gate_step(&conn, "g", "kid", "human_review", 1, "waiting", None, false);
        let s = eval(&conn, "root").unwrap();
        assert_eq!(s.outcome, WaitOutcome::GateWaiting);
        assert_eq!(s.run_id, "root");
        assert_eq!(s.gates[0].run_id, "kid");
    }

    #[test]
    fn waiting_child_under_running_parent_returns_gate_waiting() {
        // Since runkon 0.11 only the run that holds the gate is `waiting`; its
        // parent stays `running`. The wait must still exit 4 (#3483).
        let conn = setup();
        live_run(&conn, "root");
        insert_run(
            &conn,
            "kid",
            Some("root"),
            "waiting",
            Some("+20 seconds"),
            "-1 hours",
        );
        conn.execute(
            "UPDATE workflow_runs SET blocked_on = :b WHERE id = 'kid'",
            named_params![":b": r#"{"type":"human_review","gate_name":"human_review","prompt":null,"options":[]}"#],
        )
        .unwrap();
        insert_gate_step(&conn, "g", "kid", "human_review", 1, "waiting", None, false);
        let s = eval(&conn, "root").unwrap();
        assert_eq!(s.outcome, WaitOutcome::GateWaiting);
        assert_eq!(s.outcome.exit_code(), 4);
        assert_eq!(s.gates[0].run_id, "kid");
    }

    #[test]
    fn through_gates_keeps_polling() {
        let conn = setup();
        live_run(&conn, "r");
        insert_gate_step(&conn, "g", "r", "human_review", 1, "waiting", None, false);
        let o = WaitOptions {
            through_gates: true,
            ..opts()
        };
        assert!(evaluate(&conn, "r", &o, Instant::now()).unwrap().is_none());
    }

    #[test]
    fn approved_completed_and_running_gates_are_not_reported() {
        let conn = setup();
        live_run(&conn, "r");
        insert_gate_step(&conn, "a", "r", "approved", 1, "waiting", None, true);
        insert_gate_step(&conn, "b", "r", "done", 2, "completed", None, false);
        insert_gate_step(&conn, "c", "r", "starting", 3, "running", None, false);
        assert!(eval(&conn, "r").is_none());
    }

    #[test]
    fn waiting_gate_in_cancelled_child_is_not_reported() {
        let conn = setup();
        live_run(&conn, "root");
        insert_run(&conn, "kid", Some("root"), "cancelled", None, "-1 hours");
        insert_gate_step(&conn, "g", "kid", "human_review", 1, "waiting", None, false);
        assert!(eval(&conn, "root").is_none());
    }

    #[test]
    fn stalled_beats_gate_waiting() {
        let conn = setup();
        insert_run(
            &conn,
            "r",
            None,
            "running",
            Some("-300 seconds"),
            "-1 hours",
        );
        conn.execute(
            "INSERT INTO workflow_run_steps \
             (id, workflow_run_id, step_name, role, position, status, started_at, gate_type) \
             VALUES ('g', 'r', 'human_review', 'gate', 1, 'waiting', \
                     strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '-1 hours'), 'human_review')",
            [],
        )
        .unwrap();
        assert_eq!(eval(&conn, "r").unwrap().outcome, WaitOutcome::Stalled);
    }

    #[test]
    fn plan_path_comes_from_the_preceding_step() {
        for (output, want) in [
            (Some(r#"{"plan_path":"/x/PLAN.md"}"#), Some("/x/PLAN.md")),
            (Some(r#"{"plan_path":""}"#), None),
            (Some(r#"{"markers":[]}"#), None),
            (Some("not json"), None),
            (None, None),
        ] {
            let conn = setup();
            live_run(&conn, "r");
            insert_step(
                &conn,
                "p",
                "r",
                "show-plan-decisions",
                "-1 minutes",
                Some("-50 seconds"),
            );
            set_step(&conn, "p", "completed", 0, None);
            conn.execute(
                "UPDATE workflow_run_steps SET structured_output = :o WHERE id = 'p'",
                named_params![":o": output],
            )
            .unwrap();
            insert_gate_step(&conn, "g", "r", "human_review", 1, "waiting", None, false);
            let s = eval(&conn, "r").unwrap();
            assert_eq!(s.gates[0].plan_path.as_deref(), want, "output {output:?}");
        }
    }

    #[test]
    fn preceding_output_reads_merge_gate_keys() {
        for (output, sign_off, criteria, findings) in [
            (
                r#"{"asked_sign_off":"true","shown_criteria":"[\"a\"]"}"#,
                Some(true),
                Some(1),
                None,
            ),
            (
                r#"{"asked_sign_off":false,"shown_criteria":["a","b"],"asked_findings":[{}]}"#,
                Some(false),
                Some(2),
                Some(1),
            ),
            (
                r#"{"asked_sign_off":"false","shown_criteria":"[]","asked_findings":"[{},{}]"}"#,
                Some(false),
                Some(0),
                Some(2),
            ),
            (
                r#"{"asked_sign_off":"no","shown_criteria":3,"asked_findings":"x"}"#,
                None,
                None,
                None,
            ),
            (r#"{"plan_path":"/x/PLAN.md"}"#, None, None, None),
            ("not json", None, None, None),
        ] {
            let conn = setup();
            live_run(&conn, "r");
            insert_step(
                &conn,
                "p",
                "r",
                "merge-gate",
                "-1 minutes",
                Some("-50 seconds"),
            );
            set_step(&conn, "p", "completed", 0, None);
            conn.execute(
                "UPDATE workflow_run_steps SET structured_output = :o WHERE id = 'p'",
                named_params![":o": output],
            )
            .unwrap();
            insert_gate_step(&conn, "g", "r", "human_review", 1, "waiting", None, false);
            let gate = crate::workflow::get_step_by_id(&conn, "g")
                .unwrap()
                .unwrap();
            let out = preceding_step_output(&conn, &gate).unwrap();
            assert_eq!(out.step_name.as_deref(), Some("merge-gate"), "{output}");
            assert_eq!(out.asked_sign_off, sign_off, "{output}");
            assert_eq!(out.shown_criteria, criteria, "{output}");
            assert_eq!(out.asked_findings, findings, "{output}");
            assert_eq!(out.context.as_deref(), Some("ctx"), "{output}");
        }
    }

    #[test]
    fn preceding_output_reads_the_entries_an_agent_says_need_a_person() {
        for (output, want) in [
            (
                r#"{"asked_sign_off":"false","shown_criteria":"[]","asked_needs_person":"[{\"what\":\"a\"}]"}"#,
                Some(1),
            ),
            (
                r#"{"asked_sign_off":"false","asked_needs_person":[{"what":"a"},{"what":"b"}]}"#,
                Some(2),
            ),
            (
                r#"{"asked_sign_off":"false","asked_needs_person":"[]"}"#,
                Some(0),
            ),
            (
                r#"{"asked_sign_off":"false","asked_needs_person":"x"}"#,
                None,
            ),
            (r#"{"asked_sign_off":"false"}"#, None),
        ] {
            let conn = setup();
            live_run(&conn, "r");
            insert_step(
                &conn,
                "p",
                "r",
                "merge-gate",
                "-1 minutes",
                Some("-50 seconds"),
            );
            set_step(&conn, "p", "completed", 0, None);
            conn.execute(
                "UPDATE workflow_run_steps SET structured_output = :o WHERE id = 'p'",
                named_params![":o": output],
            )
            .unwrap();
            insert_gate_step(&conn, "g", "r", "human_review", 1, "waiting", None, false);
            let gate = crate::workflow::get_step_by_id(&conn, "g")
                .unwrap()
                .unwrap();
            let out = preceding_step_output(&conn, &gate).unwrap();
            assert_eq!(out.asked_needs_person, want, "{output}");
            assert_eq!(out.asked_sign_off, Some(false), "{output}");
        }
    }

    #[test]
    fn findings_accepted_before_are_counted_apart_from_the_tests() {
        let findings = r#"[{}, {"kind": "accepted_finding"}, {"kind": "accepted_finding"}]"#;
        assert_eq!(count_asked_findings(findings), Some((1, 2)));
        assert_eq!(count_asked_findings("[]"), Some((0, 0)));
        assert_eq!(count_asked_findings("x"), None);
    }

    fn gate_after_step_with_context(context: Option<&str>) -> WaitSummary {
        let conn = setup();
        live_run(&conn, "r");
        insert_step(
            &conn,
            "p",
            "r",
            "show-plan-decisions",
            "-1 minutes",
            Some("-50 seconds"),
        );
        set_step(&conn, "p", "completed", 0, None);
        conn.execute(
            "UPDATE workflow_run_steps SET context_out = :c WHERE id = 'p'",
            named_params![":c": context],
        )
        .unwrap();
        insert_gate_step(&conn, "g", "r", "human_review", 1, "waiting", None, false);
        eval(&conn, "r").unwrap()
    }

    #[test]
    fn gate_context_comes_from_the_preceding_step() {
        let ctx = "The plan needs your decision.\n1. Q\n   Default: D";
        let s = gate_after_step_with_context(Some(ctx));
        assert_eq!(s.gates[0].context.as_deref(), Some(ctx));
        let json = serde_json::to_value(&s).unwrap();
        assert_eq!(json["gates"][0]["context"], ctx);
    }

    #[test]
    fn empty_gate_context_is_omitted() {
        for ctx in [None, Some("")] {
            let s = gate_after_step_with_context(ctx);
            assert_eq!(s.gates[0].context, None);
            let json = serde_json::to_value(&s).unwrap();
            assert!(json["gates"][0].get("context").is_none());
        }
    }

    #[test]
    fn long_gate_context_is_truncated() {
        let long = "é".repeat(MAX_GATE_CONTEXT_BYTES);
        let s = gate_after_step_with_context(Some(&long));
        let got = s.gates[0].context.as_deref().unwrap();
        assert!(got.contains("… [truncated"), "{got}");
        assert!(got.len() < long.len());
    }

    #[test]
    fn multi_select_options_are_listed() {
        let conn = setup();
        live_run(&conn, "r");
        insert_gate_step(
            &conn,
            "g",
            "r",
            "pick",
            1,
            "waiting",
            Some(r#"[{"value":"a"},{"value":"b"}]"#),
            false,
        );
        let s = eval(&conn, "r").unwrap();
        assert_eq!(s.gates[0].options, vec!["a".to_string(), "b".to_string()]);
    }

    #[test]
    fn format_gate_waiting_lists_gate_and_approve_hint() {
        let mut s = summary(WaitOutcome::GateWaiting);
        s.gates = vec![WaitGateSummary {
            run_id: "kid1".into(),
            workflow_name: "child-wf".into(),
            step_id: "s1".into(),
            step_name: "human_review".into(),
            gate_type: "human_review".into(),
            prompt: Some("Approve the plan".into()),
            timeout: Some("24h".into()),
            options: vec!["a".into(), "b".into()],
            plan_path: Some("/x/PLAN.md".into()),
            context: Some("Questions:\n1. Q\n   Default: D".into()),
            waiting_since: None,
        }];
        let text = format_wait_summary(&s);
        assert!(text.starts_with("outcome: gate_waiting\n"));
        assert!(text.contains("gate: human_review [human_review] in run kid1 (child-wf)"));
        assert!(text.contains("  prompt: Approve the plan"));
        assert!(text.contains("  timeout: 24h"));
        assert!(text.contains("  options: a, b"));
        assert!(text.contains("  plan: /x/PLAN.md"));
        assert!(text.contains("  context:\n    Questions:\n    1. Q\n       Default: D\n"));
        assert!(text.contains("  step ID: s1\n"), "{text}");
        assert!(
            text.contains("  approve: conductor workflow gate-approve kid1 --step-id s1\n"),
            "{text}"
        );
    }

    #[test]
    fn format_gate_waiting_indents_a_multi_line_prompt() {
        let mut s = summary(WaitOutcome::GateWaiting);
        s.gates = vec![WaitGateSummary {
            run_id: "r".into(),
            workflow_name: "wf".into(),
            step_id: "s".into(),
            step_name: "human_review".into(),
            gate_type: "human_review".into(),
            prompt: Some("1. Q\n   **Default:** D\n\n2. R".into()),
            timeout: Some("72h".into()),
            options: vec![],
            plan_path: None,
            context: None,
            waiting_since: None,
        }];
        let text = format_wait_summary(&s);
        assert!(
            text.contains("  prompt: 1. Q\n       **Default:** D\n\n    2. R\n  timeout: 72h\n"),
            "{text}"
        );
    }

    #[test]
    fn gates_key_only_serialized_when_present() {
        let json = serde_json::to_value(summary(WaitOutcome::Completed)).unwrap();
        assert!(json.get("gates").is_none());
        let mut s = summary(WaitOutcome::GateWaiting);
        s.gates = vec![WaitGateSummary {
            run_id: "r".into(),
            workflow_name: "wf".into(),
            step_id: "s".into(),
            step_name: "g".into(),
            gate_type: "human_approval".into(),
            prompt: None,
            timeout: None,
            options: vec![],
            plan_path: None,
            context: None,
            waiting_since: None,
        }];
        let json = serde_json::to_value(s).unwrap();
        assert_eq!(json["outcome"], "gate_waiting");
        assert_eq!(json["gates"][0]["step_name"], "g");
    }

    // ---- the review in a wait result (#4518) ----

    /// A `review-pr` run `id` (status `status`, started `started` ago) under `parent`, whose
    /// aggregator wrote `agg` and whose submit-review step wrote `submit` (skipped when `None`).
    #[allow(clippy::too_many_arguments)]
    fn insert_review(
        conn: &Connection,
        id: &str,
        parent: Option<&str>,
        status: &str,
        started: &str,
        dry_run: bool,
        agg: &str,
        submit: Option<&str>,
    ) {
        insert_run(conn, id, parent, status, None, started);
        conn.execute(
            "UPDATE workflow_runs SET workflow_name = 'review-pr', dry_run = :d, \
             inputs = '{\"pr_number\":\"7\"}' WHERE id = :id",
            named_params![":d": dry_run, ":id": id],
        )
        .unwrap();
        let review_step = |name: &str, status: &str, out: Option<&str>| {
            let step_id = format!("{id}-{name}");
            insert_step(conn, &step_id, id, name, started, Some(started));
            conn.execute(
                "UPDATE workflow_run_steps SET status = :s, structured_output = :o WHERE id = :id",
                named_params![":s": status, ":o": out, ":id": step_id],
            )
            .unwrap();
        };
        review_step(
            "resolve-scope",
            "completed",
            Some(r#"{"scope":"full","since":"","review_head":"abc123"}"#),
        );
        review_step("review-aggregator", "completed", Some(agg));
        match submit {
            Some(out) => review_step("submit-review", "completed", Some(out)),
            None => review_step("submit-review", "skipped", None),
        }
    }

    const AGG_TWO_BLOCKING: &str = r#"{"markers":[],"context":"c","overall_approved":false,"blocking_findings":[{"severity":"high","file":"a.rs","line":3,"reviewer":"Security","message":"bad"},{"severity":"high","file":"b.rs","line":0,"reviewer":"DB","message":"","title":"no index"}]}"#;
    const AGG_ONE_BLOCKING: &str = r#"{"markers":[],"context":"c","overall_approved":true,"blocking_findings":[{"severity":"medium","file":"c.rs","line":"9","reviewer":"Style","message":"rename"}]}"#;
    const AGG_APPROVED: &str =
        r#"{"markers":[],"context":"c","overall_approved":true,"blocking_findings":[]}"#;

    fn blocking_of(r: &WaitReview) -> Vec<Finding> {
        r.blocking
            .iter()
            .map(|f| (f.file.clone(), f.line, f.reviewer.clone(), f.text.clone()))
            .collect()
    }

    type Finding = (String, Option<u64>, String, String);

    fn b(file: &str, line: Option<u64>, reviewer: &str, text: &str) -> Finding {
        (file.into(), line, reviewer.into(), text.into())
    }

    #[test]
    fn approve_comment_and_request_changes_give_event_approved_and_blocking_with_exit_0() {
        let cases = [
            (
                AGG_APPROVED,
                r#"{"event":"APPROVE","overall_approved":true,"reviewed_sha":"sha1"}"#,
                "APPROVE",
                Some(true),
                vec![],
                "review: approved, 0 blocking findings",
            ),
            (
                AGG_ONE_BLOCKING,
                r#"{"event":"COMMENT","overall_approved":true,"reviewed_sha":"sha1"}"#,
                "COMMENT",
                Some(true),
                vec![b("c.rs", Some(9), "Style", "rename")],
                "review: commented, 1 blocking finding",
            ),
            (
                AGG_TWO_BLOCKING,
                r#"{"event":"REQUEST_CHANGES","overall_approved":false,"reviewed_sha":"sha1"}"#,
                "REQUEST_CHANGES",
                Some(false),
                vec![
                    b("a.rs", Some(3), "Security", "bad"),
                    b("b.rs", None, "DB", "no index"),
                ],
                "review: changes requested, 2 blocking findings",
            ),
        ];
        for (agg, submit, event, approved, blocking, line) in cases {
            let conn = setup();
            insert_review(
                &conn,
                "rv",
                None,
                "completed",
                "-1 hours",
                false,
                agg,
                Some(submit),
            );
            let s = eval(&conn, "rv").unwrap();
            assert_eq!(s.outcome, WaitOutcome::Completed, "{event}");
            assert_eq!(s.outcome.exit_code(), 0, "{event}");
            let r = s.review.as_ref().expect(event);
            assert_eq!(r.run_id, "rv");
            assert_eq!(r.pr_number, Some(7));
            assert_eq!(r.commit.as_deref(), Some("sha1"));
            assert_eq!(r.event.as_deref(), Some(event));
            assert_eq!(r.approved, approved, "{event}");
            assert_eq!(blocking_of(r), blocking, "{event}");
            let json = serde_json::to_value(&s).unwrap();
            assert_eq!(json["review"]["event"], event);
            assert_eq!(json["review"]["approved"], serde_json::json!(approved));
            assert_eq!(
                json["review"]["blocking"].as_array().unwrap().len(),
                blocking.len()
            );
            let text = format_wait_summary(&s);
            assert!(text.lines().any(|l| l == line), "{text}");
        }
    }

    #[test]
    fn a_run_with_two_reviews_below_it_gives_the_newest() {
        let conn = setup();
        insert_run(&conn, "t", None, "completed", None, "-3 hours");
        insert_run(&conn, "i", Some("t"), "completed", None, "-2 hours");
        insert_review(
            &conn,
            "old",
            Some("t"),
            "completed",
            "-150 minutes",
            false,
            AGG_TWO_BLOCKING,
            Some(r#"{"event":"REQUEST_CHANGES","overall_approved":false}"#),
        );
        insert_review(
            &conn,
            "new",
            Some("i"),
            "completed",
            "-1 hours",
            false,
            AGG_APPROVED,
            Some(r#"{"event":"APPROVE","overall_approved":true}"#),
        );
        let s = eval(&conn, "t").unwrap();
        let r = s.review.unwrap();
        assert_eq!(r.run_id, "new");
        assert_eq!(r.event.as_deref(), Some("APPROVE"));
        assert!(r.blocking.is_empty());
    }

    #[test]
    fn a_run_without_a_review_has_no_review_field_and_the_same_output() {
        let conn = setup();
        insert_run(&conn, "r", None, "completed", None, "-1 hours");
        insert_step(&conn, "s", "r", "build", "-50 minutes", Some("-49 minutes"));
        let s = eval(&conn, "r").unwrap();
        assert!(s.review.is_none());
        let json = serde_json::to_value(&s).unwrap();
        let mut keys: Vec<&str> = json
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort();
        assert_eq!(
            keys,
            vec![
                "elapsed_secs",
                "error",
                "last_signal_age_secs",
                "last_signal_at",
                "last_step",
                "lease_age_secs",
                "outcome",
                "run_id",
                "stall_after_secs",
                "stall_reason",
                "status",
                "step_activity_age_secs",
                "step_activity_at",
                "workflow_name",
            ]
        );
        let text = format_wait_summary(&s);
        assert!(!text.lines().any(|l| l.starts_with("review:")), "{text}");
        assert_eq!(
            text,
            format!(
                "outcome: completed\nrun: r (test-wf)\nstatus: completed\nwaited: {}s\n\
                 last step: build [completed] (iteration 0)\n  context: ctx\n",
                s.elapsed_secs
            )
        );
    }

    #[test]
    fn a_dry_run_review_gives_a_null_event_and_the_findings() {
        let conn = setup();
        insert_review(
            &conn,
            "rv",
            None,
            "completed",
            "-1 hours",
            true,
            AGG_TWO_BLOCKING,
            None,
        );
        let s = eval(&conn, "rv").unwrap();
        assert_eq!(s.outcome.exit_code(), 0);
        let r = s.review.as_ref().unwrap();
        assert_eq!(r.event, None);
        assert_eq!(r.approved, Some(false));
        assert_eq!(r.commit.as_deref(), Some("abc123"));
        assert_eq!(
            blocking_of(r),
            vec![
                b("a.rs", Some(3), "Security", "bad"),
                b("b.rs", None, "DB", "no index"),
            ]
        );
        let json = serde_json::to_value(&s).unwrap();
        assert!(json["review"].as_object().unwrap().contains_key("event"));
        assert_eq!(json["review"]["event"], serde_json::Value::Null);
        let text = format_wait_summary(&s);
        assert!(
            text.lines()
                .any(|l| l == "review: not posted, changes requested, 2 blocking findings"),
            "{text}"
        );
    }

    #[test]
    fn a_newest_review_still_running_gives_no_review() {
        let conn = setup();
        insert_run(&conn, "t", None, "completed", None, "-3 hours");
        insert_review(
            &conn,
            "old",
            Some("t"),
            "completed",
            "-2 hours",
            false,
            AGG_APPROVED,
            Some(r#"{"event":"APPROVE","overall_approved":true}"#),
        );
        insert_review(
            &conn,
            "new",
            Some("t"),
            "running",
            "-1 hours",
            false,
            AGG_APPROVED,
            None,
        );
        let s = eval(&conn, "t").unwrap();
        assert!(s.review.is_none(), "{:?}", s.review);
    }
}
