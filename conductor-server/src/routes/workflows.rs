use std::collections::HashMap;

use crate::recorded::RequestCaller;
use axum::body::Bytes;
use axum::extract::{ConnectInfo, Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::Extension;
use axum::Json;
use serde::{Deserialize, Serialize};

use conductor_core::error::ConductorError;
use conductor_core::queue::step_pools::StepPools;
use conductor_core::queue::{
    answer_gate, gate_keys, ActionRecord, AfterAnswer, AnsweredGate, GateAnswer, QueueActionKind,
    RecordedKey,
};
use conductor_core::queue::{resume_run, ResumeError, ResumeOptions, ResumeRefusal, ResumeStart};
use conductor_core::queue::{run_wait_for_with, QueueReads, RunPage};
use conductor_core::repo::RepoManager;
use conductor_core::server_keys::Access;
use conductor_core::waits::{PersonRequest, Wait};
use conductor_core::workflow::stuck_signs::StuckSignSeen;
use conductor_core::workflow::{
    estimation, ConductorWorkflowRun, OpenGate, WorkflowDef, WorkflowHistory,
    WorkflowResumeStandalone, WorkflowRunStatus, WorkflowRunStep, WorkflowStepStatus,
};

use crate::error::{ApiError, ErrorResponse};
use crate::events::ConductorEvent;
use crate::notify::{fire_workflow_notification, NotificationCtx, WorkflowNotificationArgs};
use crate::routes::paging::Page;
use crate::state::AppState;

/// The status a finished run is announced with: `completed`, `stopped` for a run that
/// stopped on purpose (#3747), else `failed`.
fn emit_status_for(res: &conductor_core::workflow::WorkflowResult) -> &'static str {
    if res.all_succeeded {
        "completed"
    } else if conductor_core::workflow::result_stop_reason(res).is_some() {
        "stopped"
    } else {
        "failed"
    }
}

/// Build a [`NotificationCtx`] and call [`fire_workflow_notification`], on a connection of its
/// own: a hook of a trusted repo runs `git`, and the API must not wait for that on the shared
/// one (#4305). Blocks, so call it from a blocking thread.
fn fire_notification_via_state(state: &AppState, args: &WorkflowNotificationArgs<'_>) {
    let conn = match conductor_core::db::open_database(&state.db_path) {
        Ok(conn) => conn,
        Err(e) => {
            tracing::warn!(
                run_id = args.run_id,
                "no notification for the ended run: can't open the database: {e}"
            );
            return;
        }
    };
    // Clone the config and drop the guard: the hooks run `git`, and a held read guard would
    // make a queued config writer, and every read after it, wait for them.
    let cfg = state.config.blocking_read().clone();
    let ctx = NotificationCtx {
        conn: &conn,
        config: &cfg.notifications,
        hooks: cfg.notify_hooks(),
        dedup_store: std::sync::Arc::new(conductor_core::notify::SqliteDedupStore::new(
            state.db_path.clone(),
        )),
    };
    fire_workflow_notification(&ctx, args);
}

// ── Response types ────────────────────────────────────────────────────

/// A run step plus its "attempt x of up to y" label, for the steps endpoint. Flattened,
/// so the JSON is the plain step with the attempt fields added only for a step that can
/// run more than once (a written-out repeat, a loop iteration or a retry).
#[derive(Serialize, utoipa::ToSchema)]
pub struct WorkflowRunStepView {
    #[serde(flatten)]
    step: WorkflowRunStep,
    /// The server key that answered the gate (#4536): its id, as `conductor server key list`
    /// shows it, and its name at the time of the answer. `null` for a gate not answered, or
    /// answered without a key (from the CLI, the TUI, MCP, or on a server without keys), and for
    /// a step that isn't a gate. `gate_approved_by` stays the user.
    gate_approved_key: Option<RecordedKey>,
    #[serde(skip_serializing_if = "Option::is_none")]
    attempt: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_attempts: Option<u32>,
    /// Set when the step is a retry of a repeat or loop attempt.
    #[serde(skip_serializing_if = "Option::is_none")]
    retry_attempt: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_retry_attempts: Option<u32>,
}

impl WorkflowRunStepView {
    fn new(
        step: WorkflowRunStep,
        attempt: Option<&conductor_core::workflow::StepAttempt>,
        gate_approved_key: Option<RecordedKey>,
    ) -> Self {
        Self {
            step,
            gate_approved_key,
            attempt: attempt.map(|a| a.attempt),
            max_attempts: attempt.map(|a| a.max_attempts),
            retry_attempt: attempt.and_then(|a| a.retry).map(|r| r.attempt),
            max_retry_attempts: attempt.and_then(|a| a.retry).map(|r| r.max_attempts),
        }
    }
}

/// One workflow run, with the gates that can be answered in it.
#[derive(Serialize, utoipa::ToSchema)]
pub struct WorkflowRunDetail {
    #[serde(flatten)]
    run: ConductorWorkflowRun,
    /// The gates waiting in the run or a child run, oldest first, with the run and step ID an
    /// answer needs. `blocked_on` describes the same gate without its ID. Left out when no gate
    /// is waiting.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    waiting_gates: Vec<OpenGate>,
    /// The run's running and waiting steps, each with its pool (#4189). Left out when there is
    /// none.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    active_steps: Vec<ActiveStep>,
    /// What a person is asked to answer about the run, as `GET /api/needs-you` reports it: its
    /// oldest gate waiting for a person (with the queue item as subject when the run is a queue
    /// item's), else the oldest pending agent question in its tree. `null` when there is none.
    person_request: Option<PersonRequest>,
    /// The one answer to what the run waits on (#3929): `{"person": …}`, the same request as
    /// `person_request`, or `{"resource": …}`, something that frees up without a person:
    /// `slot` while a queue's run waits for a place in a pool (with the `pool` and the `step`),
    /// `merge` while it lets another merge go first, `usage` for a run
    /// that resumes after a usage limit. `null` when it waits on nothing. `blocked_on` and
    /// `usage_limit` stay for older clients; during a slot or merge hold `blocked_on` can still
    /// name the answered gate.
    wait: Option<Wait>,
    /// The signs that an agent step of the run, or of a child run, is stuck (#4090), the first
    /// seen first: `no_change` when a step meant to change files took
    /// `[agents] stuck_no_change_turns` turns and its worktree stayed the same. Each is seen once
    /// per step occurrence. A sign only warns; the run's status doesn't change for it. Left out
    /// when there is none.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    stuck_signs: Vec<StuckSignSeen>,
}

/// A running or waiting step of a run, with the pool it is in (#4189).
#[derive(Serialize, utoipa::ToSchema)]
pub struct ActiveStep {
    #[serde(flatten)]
    step: WorkflowRunStep,
    /// The server key that answered the gate, as in `GET /api/workflows/runs/{id}/steps`
    /// (#4536). `null` when there is none.
    gate_approved_key: Option<RecordedKey>,
    /// The pool the step holds or waits for a place in, or works under: `agent`, `compute`,
    /// `simulator`, `check`, `merge:{repo}/{base}`, or a repo's own. `null` when it is in none.
    pool: Option<String>,
}

/// `steps`, each with its pool in `pools`. A lookup that fails is an error: the pool of a step
/// is `null` only when it is in none.
fn with_pools(
    db: &rusqlite::Connection,
    pools: &StepPools,
    keys: &HashMap<String, RecordedKey>,
    steps: Vec<WorkflowRunStep>,
) -> conductor_core::error::Result<Vec<ActiveStep>> {
    let run_ids: Vec<&str> = steps.iter().map(|s| s.workflow_run_id.as_str()).collect();
    pools.prefetch(db, &run_ids)?;
    steps
        .into_iter()
        .map(|step| {
            let pool = pools.pool_of(db, &step.workflow_run_id, &step.step_name)?;
            let gate_approved_key = keys.get(&step.id).cloned();
            Ok(ActiveStep {
                step,
                gate_approved_key,
                pool,
            })
        })
        .collect()
}

/// The server keys that answered the answered gates among `steps`, by step id (#4536): one
/// statement for the whole list, none when no gate in it was answered.
fn answer_keys<'a>(
    db: &rusqlite::Connection,
    steps: impl IntoIterator<Item = &'a WorkflowRunStep>,
) -> conductor_core::error::Result<HashMap<String, RecordedKey>> {
    let answered: Vec<(&str, &str)> = steps
        .into_iter()
        .filter(|step| step.gate_approved_by.is_some())
        .map(|step| (step.workflow_run_id.as_str(), step.id.as_str()))
        .collect();
    gate_keys(db, &answered)
}

/// Web-layer wrapper that attaches active steps to a `WorkflowRun` for the list endpoint.
/// Preserves the exact JSON shape clients expect (active_steps is omitted when empty).
#[derive(Serialize, utoipa::ToSchema)]
pub struct WorkflowRunResponse {
    // The run keeps its full type, so `total_steps` and `max_iterations` can be computed from
    // its definition; only its serialization leaves out what a list doesn't show (#4496).
    #[serde(
        flatten,
        serialize_with = "conductor_core::workflow::serialize_listed_conductor_run"
    )]
    #[schema(value_type = conductor_core::workflow::ListedConductorWorkflowRun)]
    run: ConductorWorkflowRun,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    active_steps: Vec<ActiveStep>,
    #[serde(skip_serializing_if = "Option::is_none")]
    repo_slug: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    worktree_slug: Option<String>,
    /// Total number of steps in the workflow definition, which the server reads from the run's
    /// definition. The list doesn't send the definition itself.
    #[serde(skip_serializing_if = "Option::is_none")]
    total_steps: Option<usize>,
    /// Position of the current (or last completed/failed) step (1-indexed).
    #[serde(skip_serializing_if = "Option::is_none")]
    current_step: Option<i64>,
    /// Name of the current active step (for display).
    #[serde(skip_serializing_if = "Option::is_none")]
    current_step_name: Option<String>,
    /// Current iteration for do-while loops (0 = first pass).
    #[serde(skip_serializing_if = "Option::is_none")]
    current_iteration: Option<i64>,
    /// Max iterations configured for the active do-while loop, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    max_iterations: Option<i64>,
    /// Estimated working time of the whole run in milliseconds (hybrid: LLM + historical). Like
    /// `active_duration_ms`, it leaves out the time a run waits.
    #[serde(skip_serializing_if = "Option::is_none")]
    estimated_duration_ms: Option<i64>,
    /// Estimated working time left in the whole run in milliseconds, for in-progress runs.
    /// Includes the steps that haven't started. It stands still while the run waits. For the time
    /// left in the current step, use `step_estimates` and the active step's `started_at`: a step's
    /// estimate less the time since its `started_at`, without the waits since other than for an
    /// outside source.
    #[serde(skip_serializing_if = "Option::is_none")]
    estimated_remaining_ms: Option<i64>,
    /// Confidence level for the remaining-time estimate.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    estimate_confidence: Option<conductor_core::workflow::Confidence>,
    /// Lower bound (p25) of `estimated_remaining_ms`, covering the same steps.
    #[serde(skip_serializing_if = "Option::is_none")]
    estimated_remaining_low_ms: Option<i64>,
    /// Upper bound (p75) of `estimated_remaining_ms`, covering the same steps.
    #[serde(skip_serializing_if = "Option::is_none")]
    estimated_remaining_high_ms: Option<i64>,
    /// Per-step estimates for active runs (step_name → estimate): the usual time from a step's
    /// start to its end, with its waits for an outside source (such as a step that waits for CI)
    /// and without other waits, from the completed runs of the workflow in the run's repo. Set
    /// whenever the workflow has step history in that repo. A step's estimate less the time since
    /// its `started_at`, without the waits since other than for an outside source, is the time left
    /// in that step. A step that only waits for something other than an outside source, such as a
    /// gate for a person, has no estimate.
    #[serde(skip_serializing_if = "Option::is_none")]
    step_estimates: Option<HashMap<String, conductor_core::workflow::Estimate>>,
    /// What a person is asked to answer about the run, as on `GET /api/workflows/runs/{id}`.
    /// Always present: `null` when there is none.
    person_request: Option<PersonRequest>,
    /// The one answer to what the run waits on, as on `GET /api/workflows/runs/{id}`: the
    /// person request, else a resource (`slot`, `merge` or `usage`). Always present: `null`
    /// when it waits on nothing. `blocked_on` and `usage_limit` stay for older clients.
    wait: Option<Wait>,
}

/// A run that was cancelled, is being resumed, or was dismissed or undismissed.
#[derive(Serialize, utoipa::ToSchema)]
pub struct RunActionResponse {
    /// `cancelled`, `resuming`, `dismissed` or `undismissed`.
    status: &'static str,
    run_id: String,
}

/// A recorded gate answer.
#[derive(Serialize, utoipa::ToSchema)]
pub struct GateAnswerResponse {
    /// `approved` or `rejected`.
    status: &'static str,
    /// The gate's step.
    step_id: String,
    /// True when the run belongs to a queue item and waits for a free slot before it goes on.
    waiting_for_slot: bool,
    /// True when the run merges a queue item's PR and lets another merge finish before it goes
    /// on.
    waiting_for_merge: bool,
    /// Says that the run waits. Only there when `waiting_for_slot` or `waiting_for_merge` is
    /// true.
    #[serde(skip_serializing_if = "Option::is_none")]
    message: Option<&'static str>,
}

impl GateAnswerResponse {
    fn new(status: &'static str, gate: AnsweredGate) -> Self {
        Self {
            status,
            step_id: gate.step_id,
            waiting_for_slot: gate.after == AfterAnswer::WaitsForSlot,
            waiting_for_merge: gate.after == AfterAnswer::WaitsForMerge,
            message: gate.after.message(),
        }
    }
}

/// A step's log, as text.
#[derive(Serialize, utoipa::ToSchema)]
pub struct StepLogResponse {
    log: String,
}

// ── Request types ─────────────────────────────────────────────────────

#[derive(Deserialize, utoipa::ToSchema)]
pub struct ResumeWorkflowRequest {
    pub from_step: Option<String>,
    pub model: Option<String>,
    pub restart: Option<bool>,
    /// Resume even if the usage admission check refuses; recorded on the run.
    pub force: Option<bool>,
    /// The turn limit of step `from_step` in this run, for each of its attempts, ahead of the
    /// step's `max_turns` in the `.wf` file and the config's. It needs `from_step`, an agent step,
    /// and is at least 1; either refused is a 400. A resume without it gives the run's steps
    /// their usual limits again. A queue item's run takes none: its retry does.
    pub max_turns: Option<u32>,
}

/// A usage admission refusal as a 409 with `admission` beside the message; other errors
/// pass through.
fn admission_api_error(e: ConductorError) -> ApiError {
    match e {
        ConductorError::UsageAdmissionRefused(d) => {
            let body = ErrorResponse::for_status(StatusCode::CONFLICT, d.message.clone())
                .with_admission(*d);
            ApiError::Conflict(Box::new(body))
        }
        e => ApiError::Core(e),
    }
}

/// A refusal that a person can act on is a 409 with a code (#3993), not the 500 that a plain
/// workflow error maps to.
fn resume_api_error(run_id: &str, e: ResumeError) -> ApiError {
    let (reason, message) = match e {
        ResumeError::Refused { reason, message } => (reason, message),
        ResumeError::Failed(e) => return admission_api_error(e),
    };
    tracing::warn!("resume of run {run_id} refused: {message}");
    let code = match reason {
        ResumeRefusal::Held | ResumeRefusal::RestartWithStep => {
            return ApiError::Core(ConductorError::Workflow(message));
        }
        ResumeRefusal::Dismissed => "run_dismissed",
        ResumeRefusal::Final
        | ResumeRefusal::BeingCancelled
        | ResumeRefusal::Queued
        | ResumeRefusal::StepNotFound
        | ResumeRefusal::NoTarget
        | ResumeRefusal::NoSnapshot
        | ResumeRefusal::Refused
        | ResumeRefusal::Replaced => "run_not_resumable",
    };
    ApiError::Conflict(Box::new(ErrorResponse::new(code, message)))
}

/// Check the resume of `run_id` and return what to start, with the run it starts; `None` when the
/// queue runner resumes it. Off the async runtime and on its own connection, because the usage
/// check (#3491) can take a minute.
async fn allowed_resume(
    state: &AppState,
    config: &conductor_core::config::Config,
    run_id: &str,
    options: ResumeOptions,
) -> Result<Option<(ResumeStart, ConductorWorkflowRun)>, ApiError> {
    let db_path = state.db_path.clone();
    let config = config.clone();
    let run_id = run_id.to_string();
    crate::timings::spawn_blocking(move || {
        let conn = conductor_core::db::open_database(&db_path)?;
        let resumed = resume_run(&conn, &config, &run_id, &options)
            .map_err(|e| resume_api_error(&run_id, e))?;
        let Ok(start) = resumed.into_caller() else {
            return Ok(None);
        };
        let run =
            conductor_core::workflow::get_workflow_run(&conn, &start.run_id)?.ok_or_else(|| {
                ConductorError::WorkflowRunNotFound {
                    id: start.run_id.clone(),
                }
            })?;
        Ok(Some((*start, run)))
    })
    .await?
}

#[derive(Deserialize, utoipa::ToSchema)]
pub struct GateActionRequest {
    /// The gate to answer, by its step ID. Required: without it the answer is refused with the
    /// 422 that names the waiting gate.
    #[schema(value_type = String)]
    pub step_id: Option<String>,
    pub feedback: Option<String>,
    pub selections: Option<Vec<String>>,
}

#[derive(Deserialize, Default, utoipa::ToSchema)]
pub struct GateRejectRequest {
    /// The gate to answer, by its step ID. Required: without it the answer is refused with the
    /// 422 that names the waiting gate.
    #[schema(value_type = String)]
    pub step_id: Option<String>,
    pub feedback: Option<String>,
}

// ── Endpoints ─────────────────────────────────────────────────────────

/// Query params for GET /api/workflows/runs
#[derive(Deserialize, utoipa::IntoParams)]
pub struct ListAllRunsQuery {
    /// Comma-separated list of statuses. Defaults to running, waiting, pending (owned by the manager layer),
    /// or with `min_percentile` to completed, failed, stopped.
    pub status: Option<String>,
    /// Filter by repo id or slug. When provided, only runs associated with this repo are returned.
    pub repo: Option<String>,
    /// Filter by worktree id. When provided, only that worktree's runs are returned.
    pub worktree: Option<String>,
    /// Maximum number of runs to return, newest first. Defaults to 50; values above 500 are clamped to 500.
    pub limit: Option<usize>,
    /// Number of runs to skip (for paging). Defaults to 0.
    pub offset: Option<usize>,
    /// Include runs on merged or abandoned worktrees. Defaults to true when `worktree` is given
    /// or every requested status is terminal (completed, failed, cancelled), otherwise false.
    pub include_inactive: Option<bool>,
    /// Include dry-run runs (`conductor workflow validate --dry-run` smokes and runs started with
    /// dry run) and their child runs. Defaults to false.
    pub include_dry_run: Option<bool>,
    /// Leave out child runs (those with a parent run). `limit` and `offset` then count only
    /// top-level runs. Defaults to false.
    pub top_level_only: Option<bool>,
    /// Find runs by ticket, linked to the run directly or through its worktree. Digits, with an
    /// optional leading `#`, match a whole number in the ticket's number, key or title, so `41`
    /// doesn't find 410. Other text matches any part of the key or title, ignoring case. Blank
    /// text doesn't filter.
    pub ticket: Option<String>,
    /// Find outliers: only finished runs whose `cost_percentile` or `duration_percentile` is at
    /// least this, from 0 to 100. Without a `status`, completed, failed and stopped runs are
    /// listed, because a run in progress has no percentiles.
    pub min_percentile: Option<f64>,
    /// Leave out runs dismissed with `POST /api/workflows/runs/{id}/dismiss`. Defaults to false.
    pub exclude_dismissed: Option<bool>,
}

/// Response header naming the filters applied to a run list, so a client can tell a filtered
/// answer from that of an older server, which ignores the parameters and never sends it.
const FILTERS_HEADER: &str = "x-conductor-filters";

/// The [`FILTERS_HEADER`] header, or no header when no filter is applied.
fn applied_filters_header(
    top_level_only: bool,
    ticket: bool,
    min_percentile: bool,
    exclude_dismissed: bool,
) -> HeaderMap {
    let applied: Vec<&str> = [
        ("top_level_only", top_level_only),
        ("ticket", ticket),
        ("min_percentile", min_percentile),
        ("exclude_dismissed", exclude_dismissed),
    ]
    .into_iter()
    .filter_map(|(name, applied)| applied.then_some(name))
    .collect();
    if applied.is_empty() {
        return HeaderMap::new();
    }
    HeaderMap::from_iter([(
        axum::http::HeaderName::from_static(FILTERS_HEADER),
        HeaderValue::from_str(&applied.join(", ")).expect("parameter names are visible ASCII"),
    )])
}

/// Resolve `include_inactive`: an explicit value wins; naming a worktree or asking
/// only for terminal statuses (run history) includes runs on inactive worktrees.
fn default_include_inactive(
    statuses: &[WorkflowRunStatus],
    worktree: Option<&str>,
    explicit: Option<bool>,
) -> bool {
    explicit.unwrap_or_else(|| {
        worktree.is_some() || (!statuses.is_empty() && statuses.iter().all(|s| s.is_terminal()))
    })
}

#[utoipa::path(
    get,
    path = "/api/workflows/runs",
    params(ListAllRunsQuery),
    responses(
        (status = 200, description = "List of workflow runs", body = Vec<WorkflowRunResponse>,
            headers(
                ("X-Conductor-Filters" = String, description = "The filters applied to this \
                    response, out of `top_level_only`, `ticket`, `min_percentile` and \
                    `exclude_dismissed`, in that order and separated by a comma and a space. Absent when none is applied. A \
                    filter that was asked for and isn't named was ignored by an older server.")
            )
        ),
        (status = 400, description = "Unknown or empty status or a `min_percentile` outside 0 to 100, or a malformed query string", body = ErrorResponse),
        (status = 404, description = "Repo not found", body = ErrorResponse),
        (status = 500, description = "Internal error", body = ErrorResponse),
    ),
    tag = "workflows",
)]
/// List workflow runs, newest first, with their active steps and time estimates.
///
/// Without a `status`, only runs that are running, waiting or pending are listed, or with
/// `min_percentile` only those that completed, failed or stopped.
///
/// Each run leaves out `definition_snapshot`, and the inputs longer than 1,000 characters,
/// which it names in `inputs_left_out`. `GET /api/workflows/runs/{id}` has both in full.
pub async fn list_all_workflow_runs_handler(
    State(state): State<AppState>,
    Query(params): Query<ListAllRunsQuery>,
) -> Result<(HeaderMap, Json<Vec<WorkflowRunResponse>>), ApiError> {
    let db = state.db.lock().await;
    let config = state.config.read().await;
    let runs = list_runs_page(&db, &config, &params)?;
    let responses = run_responses(&db, runs)?;
    Ok((
        applied_filters_header(
            params.top_level_only.unwrap_or(false),
            conductor_core::workflow::ticket_search_text(params.ticket.as_deref()).is_some(),
            params.min_percentile.is_some(),
            params.exclude_dismissed.unwrap_or(false),
        ),
        Json(responses),
    ))
}

/// The page of runs `params` asks for, enriched as core lists them.
fn list_runs_page(
    db: &rusqlite::Connection,
    config: &conductor_core::config::Config,
    params: &ListAllRunsQuery,
) -> Result<Vec<ConductorWorkflowRun>, ApiError> {
    use std::str::FromStr;

    // NaN is in no range.
    if params
        .min_percentile
        .is_some_and(|min| !(0.0..=100.0).contains(&min))
    {
        return Err(ApiError::Core(ConductorError::InvalidInput(
            "min_percentile must be a number from 0 to 100".into(),
        )));
    }

    let raw = params.status.as_deref().unwrap_or("");
    let statuses: Vec<WorkflowRunStatus> = if raw.is_empty() {
        vec![]
    } else {
        raw.split(',')
            .map(|token| {
                let trimmed = token.trim();
                if trimmed.is_empty() {
                    return Err(ApiError::Core(ConductorError::InvalidInput(
                        "empty status token in list".to_string(),
                    )));
                }
                WorkflowRunStatus::from_str(trimmed)
                    .map_err(|e| ApiError::Core(ConductorError::InvalidInput(e)))
            })
            .collect::<Result<Vec<_>, _>>()?
    };

    if !raw.is_empty() && statuses.is_empty() {
        return Err(ApiError::Core(ConductorError::InvalidInput(
            "status filter yielded no valid values — did you pass only commas?".into(),
        )));
    }

    let repo_id = match params.repo.as_deref() {
        Some(value) => {
            let mgr = RepoManager::new(db, config);
            let repo = match mgr.get_by_id(value) {
                Ok(r) => r,
                Err(ConductorError::RepoNotFound { .. }) => mgr.get_by_slug(value)?,
                Err(e) => return Err(e.into()),
            };
            Some(repo.id)
        }
        None => None,
    };
    // The statuses core will list, so that a default of finished runs counts as history.
    let listed = conductor_core::workflow::effective_run_statuses(
        &statuses,
        params.min_percentile.is_some(),
    );
    let include_inactive =
        default_include_inactive(listed, params.worktree.as_deref(), params.include_inactive);
    let top_level_only = params.top_level_only.unwrap_or(false);
    let exclude_dismissed = params.exclude_dismissed.unwrap_or(false);
    let ticket = conductor_core::workflow::ticket_search_text(params.ticket.as_deref());
    let page = Page::from_query(params.limit, params.offset);
    let runs = conductor_core::workflow::list_workflow_runs_page(
        db,
        &conductor_core::workflow::WorkflowRunListFilter {
            statuses: &statuses,
            repo_id: repo_id.as_deref(),
            worktree_id: params.worktree.as_deref(),
            ticket,
            min_percentile: params.min_percentile,
            include_inactive,
            include_dry_run: params.include_dry_run.unwrap_or(false),
            top_level_only,
            limit: page.limit,
            offset: page.offset,
            exclude_dismissed,
        },
    )?;

    Ok(runs)
}

/// The list's answer for `runs`: each run with its active steps, slugs, time estimates and wait.
/// Each kind of data is read once for all of them, so the statements don't grow with the runs
/// (#4495).
fn run_responses(
    db: &rusqlite::Connection,
    runs: Vec<ConductorWorkflowRun>,
) -> Result<Vec<WorkflowRunResponse>, ApiError> {
    let run_ids: Vec<&str> = runs.iter().map(|r| r.id.as_str()).collect();
    let active_run_ids: Vec<&str> = runs
        .iter()
        .filter(|r| {
            matches!(
                r.status,
                WorkflowRunStatus::Running | WorkflowRunStatus::Pending
            )
        })
        .map(|r| r.id.as_str())
        .collect();
    // One query for the running and waiting steps of every run, and for all the steps of the
    // active runs (for live remaining estimation).
    let conductor_core::workflow::ListSteps {
        active: mut steps_by_run,
        all: mut all_active_run_steps,
    } = conductor_core::workflow::get_list_steps_for_runs(db, &run_ids, &active_run_ids)?;
    // The queue and the pools are read once for the page, and the pools only when a step is
    // active. Each run's wait comes from there too (#4495).
    let with_steps: Vec<&str> = steps_by_run.keys().map(String::as_str).collect();
    let page = RunPage::read(db, &runs, &with_steps)?;
    // The ancestry of every run with an active step, in one query, so that the pool of each step
    // asks the database nothing more.
    page.step_pools().prefetch(db, &with_steps)?;
    // Each active step with its pool and the key of its answer, before the runs are built.
    let keys = answer_keys(db, steps_by_run.values().flatten())?;
    let mut pooled_by_run: HashMap<String, Vec<ActiveStep>> = HashMap::new();
    for (run_id, steps) in &steps_by_run {
        pooled_by_run.insert(
            run_id.clone(),
            with_pools(db, page.step_pools(), &keys, steps.clone())?,
        );
    }

    // The slugs of every repo and of the runs' worktrees, for repo_slug / worktree_slug, in one
    // query.
    let wt_ids: Vec<&str> = runs
        .iter()
        .filter_map(|r| r.worktree_id.as_deref())
        .collect();
    let conductor_core::workflow::RunListSlugs {
        repos: repo_slug_map,
        worktrees: wt_slug_map,
    } = conductor_core::workflow::run_list_slugs(db, &wt_ids)?;

    // ── Time estimation: workflow histories, and LLM estimates from the steps in hand ──
    let plan_estimates = conductor_core::workflow::plan_estimates_of_steps(&all_active_run_steps);

    // The unique (repo, workflow) pairs of the active runs: a run's history is its workflow's in
    // its repo.
    let mut active_history_keys: Vec<(Option<&str>, &str)> = runs
        .iter()
        .filter(|r| {
            matches!(
                r.status,
                WorkflowRunStatus::Running | WorkflowRunStatus::Pending
            )
        })
        .map(|r| (r.repo_id.as_deref(), r.workflow_name.as_str()))
        .collect();
    active_history_keys.sort_unstable();
    active_history_keys.dedup();

    // The histories of all the pairs, and the waits of the active runs, which don't count in
    // the time a run has spent so far (owned keys: `runs` is consumed while they are still in
    // use). The estimates do without them rather than fail the list.
    let (histories, waits_by_run) = match conductor_core::workflow::load_workflow_histories(
        db,
        &active_history_keys,
        &active_run_ids,
    ) {
        Ok(loaded) => (loaded.histories, loaded.waits),
        Err(e) => {
            tracing::warn!("load_workflow_histories failed: {e}");
            let waits = conductor_core::workflow::load_run_waits_or_none(
                db,
                &active_run_ids,
                chrono::Utc::now(),
            );
            (HashMap::new(), waits)
        }
    };
    let no_history = WorkflowHistory::default();
    let responses: Vec<WorkflowRunResponse> = runs
        .into_iter()
        .map(|run| {
            let active_steps = steps_by_run.remove(&run.id).unwrap_or_default();
            let repo_slug = run
                .repo_id
                .as_deref()
                .and_then(|id| repo_slug_map.get(id))
                .cloned();
            let worktree_slug = run
                .worktree_id
                .as_deref()
                .and_then(|id| wt_slug_map.get(id))
                .cloned();

            // Determine the "current" step — get first running step
            let current = active_steps
                .iter()
                .find(|s| matches!(s.status, WorkflowStepStatus::Running));
            let current_step = current.map(|s| s.position + 1); // 1-indexed
            let current_step_name = current.map(|s| s.step_name.clone());
            let current_iteration = current.map(|s| s.iteration);
            let active_steps = pooled_by_run.remove(&run.id).unwrap_or_default();

            // Compute total_steps and max_iterations from definition_snapshot
            let def: Option<WorkflowDef> = run.definition_snapshot.as_deref().and_then(|snap| {
                serde_json::from_str(snap).unwrap_or_else(|e| {
                    tracing::warn!(
                        run_id = %run.id,
                        "Failed to deserialize definition_snapshot: {e}"
                    );
                    None
                })
            });
            let total_steps = def.as_ref().map(|d| d.total_nodes());
            let max_iterations = current_step_name
                .as_deref()
                .and_then(|name| def.as_ref().and_then(|d| d.max_iterations_for_step(name)))
                .map(|v| v as i64);

            // Compute time estimates for active runs
            let is_active = matches!(
                run.status,
                WorkflowRunStatus::Running | WorkflowRunStatus::Pending
            );

            let (
                estimated_duration_ms,
                estimated_remaining_ms,
                estimate_confidence,
                estimated_remaining_low_ms,
                estimated_remaining_high_ms,
                step_estimates_out,
            ) = if is_active {
                let history = histories
                    .get(&(run.repo_id.clone(), run.workflow_name.clone()))
                    .unwrap_or(&no_history);
                let run_steps = all_active_run_steps.remove(&run.id).unwrap_or_default();
                let estimation::RunEstimate {
                    whole_run,
                    remaining,
                } = history.estimate_run(
                    &run_steps,
                    plan_estimates.get(&run.id).copied(),
                    &run.started_at,
                    conductor_core::workflow::waits_of(&waits_by_run, &run.id),
                );
                let step_ests = history.step_estimates();
                (
                    whole_run.map(|e| e.point_ms),
                    remaining.as_ref().map(|e| e.remaining_ms),
                    remaining.as_ref().map(|e| e.confidence),
                    remaining.as_ref().map(|e| e.low_remaining_ms),
                    remaining.as_ref().map(|e| e.high_remaining_ms),
                    (!step_ests.is_empty()).then(|| step_ests.clone()),
                )
            } else {
                (None, None, None, None, None, None)
            };
            // One run's lookup that fails is logged and gives no wait, so it can't fail the list.
            let wait = page.wait(db, &run);
            let person_request = person_of(&wait);
            WorkflowRunResponse {
                run,
                active_steps,
                repo_slug,
                worktree_slug,
                total_steps,
                current_step,
                current_step_name,
                current_iteration,
                max_iterations,
                estimated_duration_ms,
                estimated_remaining_ms,
                estimate_confidence,
                estimated_remaining_low_ms,
                estimated_remaining_high_ms,
                step_estimates: step_estimates_out,
                person_request,
                wait,
            }
        })
        .collect();
    Ok(responses)
}

/// What is recorded of a change of the run `run_id` (#4536), in the repo `repo_id` when known.
fn run_record(run_id: &str, repo_id: Option<&str>) -> ActionRecord {
    ActionRecord {
        run_id: Some(run_id.to_string()),
        repo_id: repo_id.map(str::to_string),
        ..ActionRecord::default()
    }
}

/// The person request inside `wait`, for the older `person_request` field.
fn person_of(wait: &Option<Wait>) -> Option<PersonRequest> {
    match wait {
        Some(Wait::Person(request)) => Some(request.clone()),
        _ => None,
    }
}

#[utoipa::path(
    get,
    path = "/api/workflows/runs/{id}",
    params(
        ("id" = String, Path, description = "Workflow run ID"),
    ),
    responses(
        (status = 200, description = "Workflow run", body = WorkflowRunDetail),
        (status = 404, description = "Workflow run not found", body = ErrorResponse),
        (status = 500, description = "Internal error", body = ErrorResponse),
    ),
    tag = "workflows",
)]
/// Get one workflow run, with the gates waiting in it.
pub async fn get_workflow_run(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<WorkflowRunDetail>, ApiError> {
    let db = state.db.lock().await;
    let run = conductor_core::workflow::get_workflow_run(&db, &id)?
        .ok_or_else(|| ApiError::Core(ConductorError::WorkflowRunNotFound { id: id.clone() }))?;
    let waiting_gates = conductor_core::workflow::gates_to_report(&db, &run)?;
    // A run that ended has no active step, whatever its rows say.
    let mut steps = if run.status.is_terminal() {
        Default::default()
    } else {
        conductor_core::workflow::get_active_steps_for_runs(&db, &[id.as_str()])?
    };
    let steps = steps.remove(&id).unwrap_or_default();
    // The live queue and the pools are read once, for the steps' pools and the run's wait.
    let reads = QueueReads::now(&db);
    let pools = StepPools::of_reads_if(&db, &reads, !steps.is_empty())?;
    let keys = answer_keys(&db, &steps)?;
    let active_steps = with_pools(&db, &pools, &keys, steps)?;
    let wait = run_wait_for_with(&db, &reads, &run);
    let person_request = person_of(&wait);
    let stuck_signs = conductor_core::workflow::stuck_signs::signs_of_run_tree_or_none(&db, &id);
    Ok(Json(WorkflowRunDetail {
        run,
        waiting_gates,
        active_steps,
        person_request,
        wait,
        stuck_signs,
    }))
}

#[utoipa::path(
    get,
    path = "/api/workflows/runs/{id}/steps",
    params(
        ("id" = String, Path, description = "Workflow run ID"),
    ),
    responses(
        (status = 200, description = "List of workflow run steps", body = Vec<WorkflowRunStepView>),
        (status = 500, description = "Internal error", body = ErrorResponse),
    ),
    tag = "workflows",
)]
/// List a workflow run's steps, with their attempt numbers.
///
/// An unknown run ID gives an empty list.
pub async fn get_workflow_steps(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Vec<WorkflowRunStepView>>, ApiError> {
    let (steps, snapshot, keys) = {
        let db = state.db.lock().await;
        let steps = conductor_core::workflow::get_workflow_steps(&db, &id)?;
        let keys = answer_keys(&db, &steps)?;
        // A failed snapshot read leaves the steps unlabelled rather than failing the request.
        let snapshot =
            conductor_core::workflow::run_definition_snapshot(&db, &id).unwrap_or_else(|e| {
                tracing::warn!("run {id}: step attempt labels failed: {e}");
                None
            });
        (steps, snapshot, keys)
    };
    // The definition parse happens after the DB lock is released.
    let attempts = snapshot
        .map(|snap| conductor_core::workflow::step_attempts_from_snapshot(&id, &snap, &steps))
        .unwrap_or_default();
    let views = steps
        .into_iter()
        .map(|s| {
            let attempt = attempts.get(&s.id);
            let key = keys.get(&s.id).cloned();
            WorkflowRunStepView::new(s, attempt, key)
        })
        .collect();
    Ok(Json(views))
}

/// Query parameters for the step-log route.
#[derive(Debug, Deserialize)]
pub struct StepLogQuery {
    mode: Option<String>,
    lines: Option<usize>,
}

#[utoipa::path(
    get,
    path = "/api/workflows/runs/{id}/steps/{step_name}/log",
    params(
        ("id" = String, Path, description = "Workflow run ID"),
        ("step_name" = String, Path, description = "Workflow step name"),
        ("mode" = Option<String>, Query, description = "`full` (default), `result`, `tail`, or `prompt` for the prompt the step's agent was started with"),
        ("lines" = Option<usize>, Query, description = "Messages for mode=tail (default 20, max 200)"),
    ),
    responses(
        (status = 200, description = "The step's log", body = StepLogResponse),
        (status = 400, description = "Malformed query string", body = ErrorResponse),
        (status = 404, description = "Workflow run not found, or the log recorded for an ended script step is gone", body = ErrorResponse),
        (status = 500, description = "The run has no such step, the step has no log, the `mode` is unknown, or an internal error", body = ErrorResponse),
    ),
    tag = "workflows",
)]
/// Read the log of a workflow run's step.
///
/// Unlike the MCP tool and CLI, this defaults to `mode=full` so existing API callers
/// keep receiving the whole log.
pub async fn get_workflow_step_log(
    State(state): State<AppState>,
    Path((run_id, step_name)): Path<(String, String)>,
    Query(query): Query<StepLogQuery>,
) -> Result<Json<StepLogResponse>, ApiError> {
    use conductor_core::workflow::{
        get_step_by_id, render_step_log, resolve_step_log_target, StepLogMode,
    };

    let mode = StepLogMode::parse(Some(query.mode.as_deref().unwrap_or("full")), query.lines)?;

    // Hold the DB lock only for the DB queries, then drop it before the file read.
    let target = {
        let db = state.db.lock().await;
        resolve_step_log_target(&db, &run_id, &step_name, mode)?
    };

    // File reads are blocking; keep them off the tokio worker thread. `blocking_lock` panics on
    // one too, so the second read of the step also belongs in here.
    let db = state.db.clone();
    let log = crate::timings::spawn_blocking(move || {
        render_step_log(&target, mode, |id| get_step_by_id(&db.blocking_lock(), id))
    })
    .await
    .map_err(|e| {
        ApiError::Core(ConductorError::Workflow(format!(
            "log read task failed: {e}"
        )))
    })??;

    Ok(Json(StepLogResponse { log }))
}

#[utoipa::path(
    get,
    path = "/api/workflows/runs/{id}/gate/plan",
    params(
        ("id" = String, Path, description = "Workflow run ID"),
    ),
    responses(
        (status = 200, description = "The plan the waiting gate asks to review", body = conductor_core::workflow::GatePlan),
        (status = 403, description = "plan_path is outside the run's worktree and git dir", body = ErrorResponse),
        (status = 404, description = "No waiting gate, no plan_path, or the file is missing", body = ErrorResponse),
        (status = 500, description = "Internal error", body = ErrorResponse),
    ),
    tag = "workflows",
)]
/// Read the plan that a run's waiting gate asks to review.
///
/// The contents of the waiting gate's `plan_path` (from the preceding step's structured
/// output), capped at 256 KiB. Only files inside the run's worktree or its git dir.
pub async fn get_gate_plan(
    State(state): State<AppState>,
    Path(run_id): Path<String>,
) -> Result<Json<conductor_core::workflow::GatePlan>, ApiError> {
    use conductor_core::workflow::{read_gate_plan, resolve_gate_plan_target};

    // Hold the DB lock only for the DB queries; the file and git work runs off it.
    let target = {
        let db = state.db.lock().await;
        resolve_gate_plan_target(&db, &run_id)?
    };
    let plan = crate::timings::spawn_blocking(move || read_gate_plan(&target))
        .await
        .map_err(|e| {
            ApiError::Core(ConductorError::Workflow(format!(
                "plan read task failed: {e}"
            )))
        })??;
    Ok(Json(plan))
}

#[utoipa::path(
    post,
    path = "/api/workflows/runs/{id}/cancel",
    params(
        ("id" = String, Path, description = "Workflow run ID"),
    ),
    responses(
        (status = 200, description = "Workflow cancelled", body = RunActionResponse),
        (status = 404, description = "Workflow run not found", body = ErrorResponse),
        (status = 500, description = "The run has already ended, or an internal error", body = ErrorResponse),
    ),
    tag = "workflows",
)]
/// Cancel a workflow run.
pub async fn cancel_workflow(
    State(state): State<AppState>,
    RequestCaller(caller): RequestCaller,
    Path(id): Path<String>,
) -> Result<Json<RunActionResponse>, ApiError> {
    // Its own connection: cancelling waits up to 5 seconds for each agent to exit.
    let run_id = id.clone();
    crate::timings::spawn_blocking(move || -> conductor_core::error::Result<()> {
        let conn = conductor_core::db::open_database(&state.db_path)?;
        let run = conductor_core::workflow::get_workflow_run(&conn, &run_id)?
            .ok_or_else(|| ConductorError::WorkflowRunNotFound { id: run_id.clone() })?;

        // A queue item's ticket run that waited for a usage reset stays failed (#4361).
        let status = conductor_core::workflow::cancel_run(&conn, &run_id, "Cancelled by user")?
            .status()
            .to_string();
        let record = run_record(&run_id, run.repo_id.as_deref());
        crate::recorded::record_on(&conn, &caller, QueueActionKind::RunCancel, record);

        // Announced from here, not after the await: when the client has gone, the cancel still
        // ends but the handler doesn't go on.
        state.events.emit(ConductorEvent::WorkflowRunStatusChanged {
            run_id,
            worktree_id: run.worktree_id.clone(),
            status,
            releases_milestone: run.releases_milestone.clone(),
        });
        Ok(())
    })
    .await??;

    Ok(Json(RunActionResponse {
        status: "cancelled",
        run_id: id,
    }))
}

/// The body of POST /api/workflows/runs/{id}/pause.
#[derive(Deserialize, utoipa::ToSchema)]
pub struct PauseWorkflowRequest {
    /// Why, shown with the pause.
    pub reason: Option<String>,
}

#[utoipa::path(
    post,
    path = "/api/workflows/runs/{id}/pause",
    params(
        ("id" = String, Path, description = "Workflow run ID"),
    ),
    request_body(content = PauseWorkflowRequest, description = "Why the run is paused"),
    responses(
        (status = 200, description = "The pause is asked for: `in_effect` says whether the run is paused already (it waited at a gate, for a pool place or for its engine) or pauses once its step `step` ends; `already_requested` that an earlier pause is kept, whose `by`, `reason` and `since` the answer gives", body = conductor_core::queue::RunPause),
        (status = 404, description = "Workflow run not found", body = ErrorResponse),
        (status = 409, description = "Refused, nothing changed: the run has ended or is being cancelled (`code` is `run_not_pausable`)", body = ErrorResponse),
    ),
    tag = "workflows",
)]
/// Pause a workflow run at its next step.
///
/// The step that runs finishes first (#3911), then the run waits, paused, and its process ends.
/// The pause is of the run's whole tree, kept on its root, and it isn't a failure or a wait for a
/// person. `POST /api/workflows/runs/{id}/resume` takes it back before it took effect, or goes on
/// from the step the run paused before. Who pauses is the user the server runs as.
pub async fn pause_workflow_run(
    State(state): State<AppState>,
    RequestCaller(caller): RequestCaller,
    Path(id): Path<String>,
    body: Bytes,
) -> Result<Json<conductor_core::queue::RunPause>, ApiError> {
    // As for a gate answer: an empty body with a JSON content type gives no reason.
    let reason = if body.trim_ascii().is_empty() {
        None
    } else {
        serde_json::from_slice::<Option<PauseWorkflowRequest>>(&body)
            .map_err(|e| ApiError::UnprocessableEntity(format!("invalid request body: {e}")))?
            .and_then(|b| b.reason)
    };
    let run_id = id.clone();
    let paused = crate::timings::spawn_blocking(move || {
        let conn = conductor_core::db::open_database(&state.db_path)
            .map_err(conductor_core::queue::PauseError::Failed)?;
        let by = conductor_core::queue::local_person("user");
        let paused = conductor_core::queue::pause_run(&conn, &run_id, &by, reason.as_deref())?;
        let record = run_record(&run_id, None).with_note(reason.as_deref());
        crate::recorded::record_on(&conn, &caller, QueueActionKind::RunPause, record);
        if paused.in_effect {
            let run = conductor_core::workflow::get_workflow_run(&conn, &paused.run_id)
                .ok()
                .flatten();
            let (worktree_id, releases_milestone) = run
                .map(|run| (run.worktree_id, run.releases_milestone))
                .unwrap_or_default();
            state.events.emit(ConductorEvent::WorkflowRunStatusChanged {
                run_id: paused.run_id.clone(),
                worktree_id,
                status: "waiting".to_string(),
                releases_milestone,
            });
        }
        Ok::<_, conductor_core::queue::PauseError>(paused)
    })
    .await
    .map_err(|e| ApiError::Internal(format!("pause task failed: {e}")))?;
    match paused {
        Ok(paused) => Ok(Json(paused)),
        Err(conductor_core::queue::PauseError::Refused { message, .. }) => Err(ApiError::Conflict(
            Box::new(ErrorResponse::new("run_not_pausable", message)),
        )),
        Err(conductor_core::queue::PauseError::Failed(e)) => Err(ApiError::Core(e)),
    }
}

/// Query params for POST /api/workflows/runs/{id}/dismiss
#[derive(Deserialize, utoipa::IntoParams)]
pub struct DismissRunQuery {
    /// Clear the dismissal instead of setting it. Defaults to false.
    pub undo: Option<bool>,
}

#[utoipa::path(
    post,
    path = "/api/workflows/runs/{id}/dismiss",
    params(
        ("id" = String, Path, description = "Workflow run ID"),
        DismissRunQuery,
    ),
    responses(
        (status = 200, description = "The run is dismissed (`status` is `dismissed`), or no longer dismissed (`undismissed`)", body = RunActionResponse),
        (status = 400, description = "Without a server key, not called from localhost, or a malformed query string", body = ErrorResponse),
        (status = 404, description = "Workflow run not found", body = ErrorResponse),
        (status = 409, description = "Refused, nothing changed: the run hasn't ended (it is pending, running, waiting or cancelling; `code` is `run_not_dismissable`)", body = ErrorResponse),
        (status = 500, description = "An internal error", body = ErrorResponse),
    ),
    tag = "workflows",
    extensions(("x-localhost-only" = json!(true))),
)]
/// Dismiss an ended workflow run, or undo the dismissal.
///
/// Run lists asked to leave out dismissed runs (`exclude_dismissed=true`) drop a dismissed run.
/// Only an ended run (completed, failed, stopped, needs_resume or cancelled) can be dismissed.
/// The run keeps its status and history, and a dismissed run can't be resumed until the
/// dismissal is undone. `undo=true` clears the flag, in any status.
///
/// Without a server key, only requests from localhost are accepted. With one, a key in use
/// may call it from any machine.
pub async fn dismiss_workflow_run(
    ConnectInfo(peer): ConnectInfo<std::net::SocketAddr>,
    caller: Option<Extension<Access>>,
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(query): Query<DismissRunQuery>,
) -> Result<Json<RunActionResponse>, ApiError> {
    super::ensure_local_without_key(caller.as_deref(), peer, "dismissing a run")?;
    let undo = query.undo.unwrap_or(false);
    let db = state.db.lock().await;

    let run = conductor_core::workflow::dismiss_run(&db, &id, !undo).map_err(|e| match e {
        ConductorError::RunNotDismissable(message) => {
            ApiError::Conflict(Box::new(ErrorResponse::new("run_not_dismissable", message)))
        }
        other => ApiError::Core(other),
    })?;
    let mut record = run_record(&id, run.repo_id.as_deref());
    if undo {
        record = record.with_detail("undo");
    }
    let by = crate::recorded::caller_of(caller.as_deref());
    crate::recorded::record_on(&db, &by, QueueActionKind::RunDismiss, record);

    // The status is unchanged; the event tells other clients to fetch the run again.
    state.events.emit(ConductorEvent::WorkflowRunStatusChanged {
        run_id: id.clone(),
        worktree_id: run.worktree_id.clone(),
        status: run.status.to_string(),
        releases_milestone: run.releases_milestone.clone(),
    });

    Ok(Json(RunActionResponse {
        status: if undo { "undismissed" } else { "dismissed" },
        run_id: id,
    }))
}

#[utoipa::path(
    post,
    path = "/api/workflows/runs/{id}/resume",
    params(
        ("id" = String, Path, description = "Workflow run ID"),
    ),
    request_body(content = ResumeWorkflowRequest, description = "Resume parameters"),
    responses(
        (status = 202, description = "Workflow resume started, by the queue runner when the run is a queue item's", body = RunActionResponse),
        (status = 400, description = "The body is not valid JSON, or `max_turns` is refused: it is 0, or it has no `from_step`, or `from_step` isn't an agent step", body = ErrorResponse),
        (status = 404, description = "Workflow run not found", body = ErrorResponse),
        (status = 409, description = "Refused, nothing changed: the usage check refused the run (`admission` has the details), the run is completed or cancelled, which is final (`code` is `run_not_resumable`, and `error` says why; start a new run instead), the run can't be resumed as asked (also `run_not_resumable`: it is being cancelled, it has no step `from_step`, no worktree or no saved definition, or it is the run of a queue item, which only the queue runner resumes, while the item is failed and offers a resume, and without `model`, `max_turns`, `restart` or `force`), or the run was refused on purpose, such as by a verify recipe (also `run_not_resumable`: its `refused` field gives the reason, and a resume would refuse again), or a newer run of its queue item replaced it (also `run_not_resumable`: its `replaced_by` names that run), or the run is dismissed (`code` is `run_dismissed`; undo the dismissal first with `POST /api/workflows/runs/{id}/dismiss?undo=true`)", body = ErrorResponse),
        (status = 415, description = "The request has no JSON `Content-Type`", body = ErrorResponse),
        (status = 422, description = "The JSON body lacks a field, or has one of the wrong type", body = ErrorResponse),
        (status = 500, description = "A process still runs the run, `restart` and `from_step` were given together, or an internal error", body = ErrorResponse),
    ),
    tag = "workflows",
)]
/// Resume a failed or stopped workflow run, or restart it.
///
/// It answers as soon as the run is accepted; the run then continues in the background.
/// A completed or cancelled run is final: it is refused with 409 (`run_not_resumable`), with or
/// without `restart`. So is a run refused on purpose (its `refused` field is set), which would
/// only refuse again, and a run that a newer run of its queue item replaced (its `replaced_by` is
/// set). A dismissed run is refused with 409 (`run_dismissed`) until the dismissal
/// is undone. A child run is resumed through the root run of its tree, and `from_step` is then a
/// step of the root.
pub async fn resume_workflow_endpoint(
    State(state): State<AppState>,
    RequestCaller(caller): RequestCaller,
    Path(id): Path<String>,
    Json(req): Json<ResumeWorkflowRequest>,
) -> Result<(StatusCode, Json<RunActionResponse>), ApiError> {
    let config = state.config.read().await.clone();
    let options = ResumeOptions {
        step: req.from_step,
        model: req.model,
        runtime: None,
        restart: req.restart.unwrap_or(false),
        force: req.force.unwrap_or(false),
        max_turns: req.max_turns,
    };
    let accepted = (
        StatusCode::ACCEPTED,
        Json(RunActionResponse {
            status: "resuming",
            run_id: id.clone(),
        }),
    );

    let allowed = allowed_resume(&state, &config, &id, options).await?;
    // Accepted: the run resumes, here or by the queue runner.
    let record = run_record(&id, None);
    let db_path = state.db_path.clone();
    crate::recorded::record(db_path, caller, QueueActionKind::RunResume, record).await;
    let Some((start, run)) = allowed else {
        return Ok(accepted);
    };

    // Spawn blocking task with its own DB connection
    let state_clone = state.clone();
    crate::timings::spawn_blocking(move || {
        let params = WorkflowResumeStandalone {
            usage_admission: start.usage_admission,
            config,
            workflow_run_id: start.run_id,
            model: start.options.model,
            runtime: start.options.runtime,
            from_step: start.options.step,
            restart: start.options.restart,
            db_path: Some(state_clone.db_path.clone()),
            conductor_bin_dir: conductor_core::workflow::resolve_conductor_bin_dir(),
            branch_build: None,
            shutdown: None,
            event_sinks: vec![],
        };

        let result = conductor_core::workflow::resume_workflow_standalone(&params);

        let (resume_repo_slug, resume_branch) =
            conductor_core::notify::parse_target_label(run.target_label.as_deref());

        // Determine run_id and outcome first, then acquire locks once for the
        // single notification call (one lock acquisition regardless of Ok/Err).
        if let Err(e) = &result {
            tracing::error!("Workflow resume failed: {e}");
        }
        let (notify_run_id, notify_succeeded, emit_run_id_opt, emit_wt_id_opt, emit_status_opt) =
            match &result {
                Ok(res) => {
                    let succeeded = res.all_succeeded;
                    (
                        res.workflow_run_id.clone(),
                        succeeded,
                        Some(res.workflow_run_id.clone()),
                        run.worktree_id.clone(),
                        Some(emit_status_for(res)),
                    )
                }
                Err(_) => (params.workflow_run_id.clone(), false, None, None, None),
            };
        fire_notification_via_state(
            &state_clone,
            &WorkflowNotificationArgs {
                run_id: &notify_run_id,
                workflow_name: &run.workflow_name,
                target_label: run.target_label.as_deref(),
                succeeded: notify_succeeded,
                parent_workflow_run_id: None, // workflows resumed from web are always root runs
                repo_slug: resume_repo_slug,
                branch: resume_branch,
                duration_ms: None,
                ticket_url: None,
                error: None,
                repo_id: run.repo_id.as_deref(),
                worktree_id: run.worktree_id.as_deref(),
            },
        );
        if let (Some(emit_run_id), Some(emit_status)) = (emit_run_id_opt, emit_status_opt) {
            state_clone
                .events
                .emit(ConductorEvent::WorkflowRunStatusChanged {
                    run_id: emit_run_id,
                    worktree_id: emit_wt_id_opt,
                    status: emit_status.to_string(),
                    // The resumed run is the same run.
                    releases_milestone: run.releases_milestone.clone(),
                });
        }
    });

    Ok(accepted)
}

#[utoipa::path(
    post,
    path = "/api/workflows/runs/{id}/gate/approve",
    params(
        ("id" = String, Path, description = "Workflow run ID"),
    ),
    request_body(content = GateActionRequest, description = "Gate approval details"),
    responses(
        (status = 200, description = "Gate approved. `waiting_for_slot` is true, and `message` says so, when the run belongs to a queue item and waits for a free slot before it continues. `waiting_for_merge` is true instead when it merges the item's PR and another merge finishes first", body = GateAnswerResponse),
        (status = 400, description = "Without a server key, not called from localhost, or the body is not valid JSON", body = ErrorResponse),
        (status = 404, description = "The run does not exist", body = ErrorResponse),
        (status = 409, description = "Refused, nothing changed: the gate was already answered (`code` is `gate_already_answered`, and `error` says by whom and when), or the step is not a waiting gate of this run (`gate_not_waiting`). `waiting_gates` lists the gates waiting now", body = ErrorResponse),
        (status = 415, description = "The request has no JSON `Content-Type`", body = ErrorResponse),
        (status = 422, description = "The body has no `step_id` (`code` is `gate_step_id_required`, and `waiting_gates` lists the gates waiting now), or a field of the wrong type", body = ErrorResponse),
        (status = 500, description = "An internal error", body = ErrorResponse),
    ),
    tag = "workflows",
    extensions(("x-localhost-only" = json!(true))),
)]
/// Approve the gate a workflow run is waiting at.
///
/// The body names the gate by its step ID, so an answer can't land on a later gate, and the
/// first answer to a gate is kept.
///
/// Without a server key, only requests from localhost are accepted. With one, a key in use
/// may call it from any machine.
pub async fn approve_gate(
    ConnectInfo(peer): ConnectInfo<std::net::SocketAddr>,
    caller: Option<Extension<Access>>,
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<GateActionRequest>,
) -> Result<Json<GateAnswerResponse>, ApiError> {
    super::ensure_local_without_key(caller.as_deref(), peer, "gate approval")?;
    let db = state.db.lock().await;

    let approved_by = std::env::var("USER").unwrap_or_else(|_| "user".to_string());
    let answer = GateAnswer::Approve {
        feedback: req.feedback.as_deref(),
        selections: req.selections.as_deref(),
    };
    let gate = answer_gate(
        &db,
        &id,
        req.step_id.as_deref(),
        &approved_by,
        answer,
        crate::recorded::caller_of(caller.as_deref()),
    )?;

    state
        .events
        .emit(ConductorEvent::WorkflowStepStatusChanged {
            run_id: id.clone(),
            step_id: gate.step_id.clone(),
            status: "completed".to_string(),
        });

    Ok(Json(GateAnswerResponse::new("approved", gate)))
}

#[utoipa::path(
    post,
    path = "/api/workflows/runs/{id}/gate/reject",
    params(
        ("id" = String, Path, description = "Workflow run ID"),
    ),
    request_body(
        content = GateRejectRequest,
        content_type = "application/json",
        description = "The gate to reject, and optional feedback",
    ),
    responses(
        (status = 200, description = "Gate rejected. `waiting_for_slot` is true, and `message` says so, when the run belongs to a queue item and waits for a free slot before it acts on the rejection. `waiting_for_merge` is true instead when it merges the item's PR and another merge finishes first", body = GateAnswerResponse),
        (status = 400, description = "Without a server key, not called from localhost", body = ErrorResponse),
        (status = 404, description = "The run does not exist", body = ErrorResponse),
        (status = 409, description = "Refused, nothing changed: the gate was already answered (`code` is `gate_already_answered`, and `error` says by whom and when), or the step is not a waiting gate of this run (`gate_not_waiting`). `waiting_gates` lists the gates waiting now", body = ErrorResponse),
        (status = 422, description = "Malformed request body, or one without a `step_id` (`code` is `gate_step_id_required`, and `waiting_gates` lists the gates waiting now); the gate is still waiting", body = ErrorResponse),
        (status = 500, description = "An internal error", body = ErrorResponse),
    ),
    tag = "workflows",
    extensions(("x-localhost-only" = json!(true))),
)]
/// Reject the gate a workflow run is waiting at.
///
/// The body names the gate by its step ID, so an answer can't land on a later gate, and the
/// first answer to a gate is kept.
///
/// Without a server key, only requests from localhost are accepted. With one, a key in use
/// may call it from any machine.
pub async fn reject_gate(
    ConnectInfo(peer): ConnectInfo<std::net::SocketAddr>,
    caller: Option<Extension<Access>>,
    State(state): State<AppState>,
    Path(id): Path<String>,
    body: Bytes,
) -> Result<Json<GateAnswerResponse>, ApiError> {
    super::ensure_local_without_key(caller.as_deref(), peer, "gate rejection")?;
    // Not `Option<Json<_>>`: that is `None` only without a Content-Type header, and
    // clients send an empty body with `Content-Type: application/json`. An empty body names no
    // gate, so it gets the refusal that names the waiting one.
    let req = if body.trim_ascii().is_empty() {
        GateRejectRequest::default()
    } else {
        serde_json::from_slice::<Option<GateRejectRequest>>(&body)
            .map_err(|e| ApiError::UnprocessableEntity(format!("invalid request body: {e}")))?
            .unwrap_or_default()
    };
    let db = state.db.lock().await;

    let rejected_by = std::env::var("USER").unwrap_or_else(|_| "user".to_string());
    let answer = GateAnswer::Reject {
        feedback: req.feedback.as_deref(),
    };
    let gate = answer_gate(
        &db,
        &id,
        req.step_id.as_deref(),
        &rejected_by,
        answer,
        crate::recorded::caller_of(caller.as_deref()),
    )?;

    state
        .events
        .emit(ConductorEvent::WorkflowStepStatusChanged {
            run_id: id.clone(),
            step_id: gate.step_id.clone(),
            status: "failed".to_string(),
        });

    Ok(Json(GateAnswerResponse::new("rejected", gate)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn step_for_view() -> WorkflowRunStep {
        WorkflowRunStep {
            id: "s1".into(),
            workflow_run_id: "r1".into(),
            step_name: "verify".into(),
            role: "actor".into(),
            status: WorkflowStepStatus::Completed,
            ..Default::default()
        }
    }

    #[test]
    fn step_view_serializes_attempt_fields_only_for_a_repeating_step() {
        use conductor_core::workflow::{AttemptKind, RetryAttempt, StepAttempt};
        let attempt = StepAttempt {
            attempt: 2,
            max_attempts: 3,
            kind: AttemptKind::Repeat,
            retry: Some(RetryAttempt {
                attempt: 2,
                max_attempts: 2,
            }),
        };
        let with = WorkflowRunStepView::new(step_for_view(), Some(&attempt), None);
        let with = serde_json::to_value(with).unwrap();
        assert_eq!(with["attempt"], 2);
        assert_eq!(with["max_attempts"], 3);
        assert_eq!(with["retry_attempt"], 2);
        assert_eq!(with["max_retry_attempts"], 2);
        assert_eq!(with["step_name"], "verify", "the step stays flattened");

        let without =
            serde_json::to_value(WorkflowRunStepView::new(step_for_view(), None, None)).unwrap();
        for key in [
            "attempt",
            "max_attempts",
            "retry_attempt",
            "max_retry_attempts",
        ] {
            assert!(without.get(key).is_none(), "{key} must be omitted");
        }
    }

    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use conductor_core::workflow::WorkflowStepStatus;
    use tower::ServiceExt;

    use crate::routes::api_router;
    use crate::test_helpers::{empty_state, seeded_state, seeded_state_with_agent_run};

    async fn get_response(uri: &str, state: AppState) -> (StatusCode, serde_json::Value) {
        let (status, _, json) = get_response_with_headers(uri, state).await;
        (status, json)
    }

    async fn get_response_with_headers(
        uri: &str,
        state: AppState,
    ) -> (StatusCode, HeaderMap, serde_json::Value) {
        let app = api_router().with_state(state);
        let response = app
            .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        (status, headers, json)
    }

    fn assert_error_contains(body: &serde_json::Value, substr: &str) {
        assert!(
            body["error"].as_str().unwrap_or("").contains(substr),
            "unexpected error body: {body}"
        );
    }

    // ── GET /api/workflows/runs paging and filters ──

    fn seed_runs(
        state: &AppState,
        wt: &str,
        status: WorkflowRunStatus,
        n: usize,
        start: usize,
    ) -> Vec<String> {
        let db = state.db.blocking_lock();
        (0..n)
            .map(|i| {
                let id = conductor_core::test_helpers::seed_workflow_run_on_worktree(
                    &db,
                    wt,
                    "wf",
                    status.clone(),
                    None,
                    None,
                );
                db.execute(
                    "UPDATE workflow_runs SET started_at = ?1 WHERE id = ?2",
                    rusqlite::params![format!("2025-01-01T00:{:02}:00Z", start + i), id],
                )
                .unwrap();
                id
            })
            .collect()
    }

    fn ids_of(body: &serde_json::Value) -> Vec<String> {
        body.as_array()
            .unwrap()
            .iter()
            .map(|r| r["id"].as_str().unwrap().to_string())
            .collect()
    }

    #[test]
    fn include_inactive_default_rules() {
        use WorkflowRunStatus::*;
        assert!(!default_include_inactive(&[], None, None));
        assert!(!default_include_inactive(&[Running], None, None));
        assert!(!default_include_inactive(&[Running, Completed], None, None));
        assert!(default_include_inactive(&[Completed, Failed], None, None));
        assert!(default_include_inactive(&[Running], Some("w1"), None));
        assert!(!default_include_inactive(&[Completed], None, Some(false)));
        assert!(default_include_inactive(&[Running], None, Some(true)));
    }

    #[test]
    fn runs_paging_has_no_overlap() {
        let (_db, state) = seeded_state();
        let seeded = seed_runs(&state, "w1", WorkflowRunStatus::Completed, 5, 0);
        let rt = tokio::runtime::Runtime::new().unwrap();
        let (_, p1) = rt.block_on(get_response(
            "/api/workflows/runs?status=completed&limit=2&offset=0",
            state.clone(),
        ));
        let (_, p2) = rt.block_on(get_response(
            "/api/workflows/runs?status=completed&limit=2&offset=2",
            state.clone(),
        ));
        let mut expected = seeded.clone();
        expected.reverse();
        assert_eq!(ids_of(&p1), expected[0..2]);
        assert_eq!(ids_of(&p2), expected[2..4]);
    }

    #[test]
    fn runs_default_limit_bounds_response() {
        let (_db, state) = seeded_state();
        seed_runs(&state, "w1", WorkflowRunStatus::Completed, 51, 0);
        let rt = tokio::runtime::Runtime::new().unwrap();
        let (status, body) =
            rt.block_on(get_response("/api/workflows/runs?status=completed", state));
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body.as_array().unwrap().len(), 50);
    }

    #[test]
    fn runs_hide_dry_runs_unless_include_dry_run() {
        let (_db, state) = seeded_state();
        let real = seed_runs(&state, "w1", WorkflowRunStatus::Completed, 1, 0);
        let dry = seed_runs(&state, "w1", WorkflowRunStatus::Completed, 2, 10);
        {
            let db = state.db.blocking_lock();
            for id in &dry {
                db.execute("UPDATE workflow_runs SET dry_run = 1 WHERE id = ?1", [id])
                    .unwrap();
            }
        }
        let rt = tokio::runtime::Runtime::new().unwrap();
        for base in [
            "/api/workflows/runs?status=completed",
            "/api/workflows/runs?status=completed&worktree=w1",
        ] {
            let sep = if base.contains('?') { '&' } else { '?' };
            let (status, body) = rt.block_on(get_response(base, state.clone()));
            assert_eq!(status, StatusCode::OK);
            assert_eq!(ids_of(&body), real, "{base}: dry runs hidden by default");

            let (_, body) = rt.block_on(get_response(
                &format!("{base}{sep}include_dry_run=true"),
                state.clone(),
            ));
            let mut got = ids_of(&body);
            got.sort();
            let mut want: Vec<String> = real.iter().chain(dry.iter()).cloned().collect();
            want.sort();
            assert_eq!(got, want, "{base}: include_dry_run shows them");
            let marked = body
                .as_array()
                .unwrap()
                .iter()
                .filter(|r| r["dry_run"] == serde_json::json!(true))
                .count();
            assert_eq!(marked, 2, "{base}: dry runs carry dry_run: true");
        }
    }

    #[test]
    fn runs_worktree_filter() {
        let (_db, state) = seeded_state();
        {
            let db = state.db.blocking_lock();
            conductor_core::test_helpers::insert_test_worktree(
                &db,
                "w9",
                "r1",
                "other",
                "/tmp/ws/other",
            );
        }
        let w1 = seed_runs(&state, "w1", WorkflowRunStatus::Completed, 2, 0);
        seed_runs(&state, "w9", WorkflowRunStatus::Completed, 2, 10);
        let rt = tokio::runtime::Runtime::new().unwrap();
        let (_, body) = rt.block_on(get_response(
            "/api/workflows/runs?status=completed&worktree=w1",
            state,
        ));
        let mut got = ids_of(&body);
        got.sort();
        let mut want = w1;
        want.sort();
        assert_eq!(got, want);
    }

    #[test]
    fn runs_on_merged_worktree_visibility() {
        let (_db, state) = seeded_state();
        let done = seed_runs(&state, "w1", WorkflowRunStatus::Completed, 1, 0);
        let running = seed_runs(&state, "w1", WorkflowRunStatus::Running, 1, 1);
        state
            .db
            .blocking_lock()
            .execute("UPDATE worktrees SET status = 'merged' WHERE id = 'w1'", [])
            .unwrap();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let (_, body) = rt.block_on(get_response(
            "/api/workflows/runs?status=completed",
            state.clone(),
        ));
        assert_eq!(ids_of(&body), done);
        let (_, body) = rt.block_on(get_response(
            "/api/workflows/runs?status=running",
            state.clone(),
        ));
        assert!(ids_of(&body).is_empty());
        let (_, body) = rt.block_on(get_response(
            "/api/workflows/runs?status=running&include_inactive=true",
            state,
        ));
        assert_eq!(ids_of(&body), running);
    }

    #[test]
    fn runs_repo_filter_accepts_id_or_slug() {
        let (_db, state) = seeded_state();
        let ids = seed_runs(&state, "w1", WorkflowRunStatus::Completed, 1, 0);
        let rt = tokio::runtime::Runtime::new().unwrap();
        for repo in ["r1", "test-repo"] {
            let (status, body) = rt.block_on(get_response(
                &format!("/api/workflows/runs?status=completed&repo={repo}"),
                state.clone(),
            ));
            assert_eq!(status, StatusCode::OK);
            assert_eq!(ids_of(&body), ids);
        }
        let (status, _) = rt.block_on(get_response("/api/workflows/runs?repo=nope", state));
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[test]
    fn runs_top_level_only_pages_are_full_and_do_not_overlap() {
        let (_db, state) = seeded_state();
        let parents = seed_runs(&state, "w1", WorkflowRunStatus::Completed, 5, 0);
        // Children start between and after their parents, so they'd land on every page.
        let mut children = Vec::new();
        for start in [0, 2, 4] {
            children.extend(seed_runs(
                &state,
                "w1",
                WorkflowRunStatus::Completed,
                2,
                start,
            ));
        }
        {
            let db = state.db.blocking_lock();
            for id in &children {
                db.execute(
                    "UPDATE workflow_runs SET parent_workflow_run_id = ?1 WHERE id = ?2",
                    [&parents[0], id],
                )
                .unwrap();
            }
        }
        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut joined = Vec::new();
        for (offset, len) in [(0, 2), (2, 2), (4, 1), (6, 0)] {
            let (status, body) = rt.block_on(get_response(
                &format!(
                    "/api/workflows/runs?status=completed&top_level_only=true&limit=2&offset={offset}"
                ),
                state.clone(),
            ));
            assert_eq!(status, StatusCode::OK);
            let ids = ids_of(&body);
            assert_eq!(ids.len(), len, "offset {offset}");
            joined.extend(ids);
        }
        let mut want = parents.clone();
        want.reverse();
        assert_eq!(joined, want);

        // Without the parameter, child runs are still listed.
        let (_, body) = rt.block_on(get_response("/api/workflows/runs?status=completed", state));
        assert_eq!(ids_of(&body).len(), parents.len() + children.len());
    }

    #[test]
    fn runs_ticket_search() {
        let (_db, state) = seeded_state();
        let runs = seed_runs(&state, "w1", WorkflowRunStatus::Running, 1, 0);
        {
            let db = state.db.blocking_lock();
            let syncer = conductor_core::tickets::TicketSyncer::new(&db);
            syncer
                .upsert_tickets(
                    "r1",
                    &[conductor_core::test_helpers::make_ticket(
                        "41",
                        "Web API: filter runs",
                    )],
                )
                .unwrap();
            let ticket = syncer.get_by_source_id("r1", "41").unwrap();
            db.execute(
                "UPDATE worktrees SET ticket_id = ?1 WHERE id = 'w1'",
                [&ticket.id],
            )
            .unwrap();
            conductor_core::test_helpers::insert_test_worktree(
                &db,
                "w9",
                "r1",
                "other",
                "/tmp/ws/other",
            );
        }
        seed_runs(&state, "w9", WorkflowRunStatus::Running, 1, 1);
        let rt = tokio::runtime::Runtime::new().unwrap();
        let search = |query: &str| {
            let uri = format!("/api/workflows/runs?{query}");
            let (status, body) = rt.block_on(get_response(&uri, state.clone()));
            assert_eq!(status, StatusCode::OK, "{query}");
            ids_of(&body)
        };
        for text in ["41", "%2341", "web%20api", "web+api"] {
            assert_eq!(search(&format!("ticket={text}")), runs, "{text}");
        }
        assert!(search("ticket=4").is_empty());

        state
            .db
            .blocking_lock()
            .execute("UPDATE worktrees SET status = 'merged' WHERE id = 'w1'", [])
            .unwrap();
        assert!(search("ticket=41").is_empty());
        assert_eq!(search("ticket=41&include_inactive=true"), runs);
    }

    /// Give a finished run its figures, as they are stored when it ends.
    fn set_percentiles(state: &AppState, id: &str, cost: Option<f64>, duration: Option<f64>) {
        state
            .db
            .blocking_lock()
            .execute(
                "UPDATE workflow_runs SET ended_at = '2025-01-01T01:00:00Z', \
                 figures_ended_at = '2025-01-01T01:00:00Z', tree_cost_usd = 1.5, \
                 active_duration_ms = 600000, cost_percentile = ?1, duration_percentile = ?2 \
                 WHERE id = ?3",
                rusqlite::params![cost, duration, id],
            )
            .unwrap();
    }

    #[test]
    fn runs_min_percentile_finds_outliers_on_either_measure() {
        use WorkflowRunStatus::*;
        let (_db, state) = seeded_state();
        let runs = seed_runs(&state, "w1", Completed, 7, 0);
        let figures = [
            (Some(95.0), Some(10.0)),
            (Some(10.0), Some(90.0)),
            (Some(89.96), Some(89.0)),
            (None, None),
            (None, Some(100.0)),
            (Some(99.0), None),
        ];
        for (id, (cost, duration)) in runs.iter().zip(figures) {
            set_percentiles(&state, id, cost, duration);
        }
        // Resumed and ended again since its figures were stored.
        set_percentiles(&state, &runs[6], Some(99.0), Some(99.0));
        state
            .db
            .blocking_lock()
            .execute(
                "UPDATE workflow_runs SET ended_at = '2025-01-02T00:00:00Z' WHERE id = ?1",
                [&runs[6]],
            )
            .unwrap();
        let failed = seed_runs(&state, "w1", Failed, 1, 10);
        set_percentiles(&state, &failed[0], Some(91.0), None);
        seed_runs(&state, "w1", Running, 1, 11);

        let rt = tokio::runtime::Runtime::new().unwrap();
        let list = |query: &str| {
            let uri = format!("/api/workflows/runs?{query}");
            let (status, body) = rt.block_on(get_response(&uri, state.clone()));
            assert_eq!(status, StatusCode::OK, "{query}");
            body
        };
        // Newest first. Without a status, every kind of finished run is listed.
        let want = [&failed[0], &runs[5], &runs[4], &runs[1], &runs[0]];
        assert_eq!(ids_of(&list("min_percentile=90")), want.map(String::clone));
        assert_eq!(
            ids_of(&list("min_percentile=90&status=failed")),
            [failed[0].clone()]
        );
        assert!(ids_of(&list("min_percentile=90&status=running")).is_empty());
        assert_eq!(ids_of(&list("min_percentile=90&repo=test-repo")).len(), 5);

        let mut paged = Vec::new();
        for (offset, len) in [(0, 2), (2, 2), (4, 1), (6, 0)] {
            let page = ids_of(&list(&format!("min_percentile=90&limit=2&offset={offset}")));
            assert_eq!(page.len(), len, "offset {offset}");
            paged.extend(page);
        }
        assert_eq!(paged, want.map(String::clone));

        // The default statuses are all finished, so merged worktrees' runs are still listed.
        let set_worktree_status = |status: &str| {
            state
                .db
                .blocking_lock()
                .execute("UPDATE worktrees SET status = ?1 WHERE id = 'w1'", [status])
                .unwrap();
        };
        set_worktree_status("merged");
        assert_eq!(ids_of(&list("min_percentile=90")), want.map(String::clone));
        set_worktree_status("active");

        // The fields, and none for figures that are out of date.
        let body = list("status=completed");
        let run = |id: &str| {
            let runs = body.as_array().unwrap();
            runs.iter().find(|r| r["id"] == id).unwrap().clone()
        };
        let outlier = run(&runs[0]);
        assert_eq!(outlier["total_cost_usd"], 1.5);
        assert_eq!(outlier["active_duration_ms"], 600_000);
        assert_eq!(outlier["cost_percentile"], 95.0);
        assert_eq!(outlier["duration_percentile"], 10.0);
        let resumed = run(&runs[6]);
        for key in [
            "total_cost_usd",
            "active_duration_ms",
            "cost_percentile",
            "duration_percentile",
        ] {
            assert!(resumed[key].is_null(), "{key}: {resumed}");
        }
    }

    #[test]
    fn a_run_in_progress_shows_how_long_it_has_waited() {
        let (_db, state) = seeded_state();
        let running = seed_runs(&state, "w1", WorkflowRunStatus::Running, 1, 0).remove(0);
        let ended = seed_runs(&state, "w1", WorkflowRunStatus::Completed, 1, 0).remove(0);
        {
            let db = state.db.blocking_lock();
            for run in [&running, &ended] {
                for (gate, from, to) in [("plan", "10", Some("15")), ("merge", "30", None)] {
                    let id = format!("{run}-{gate}");
                    let status = if to.is_some() { "completed" } else { "waiting" };
                    let from = format!("2025-01-01T00:{from}:00Z");
                    conductor_core::test_helpers::insert_test_wf_step(
                        &db, &id, run, gate, "gate", status, 0, &from, None, None,
                    );
                    db.execute(
                        "UPDATE workflow_run_steps SET gate_type = 'human_approval', \
                         ended_at = ?2 WHERE id = ?1",
                        rusqlite::params![id, to.map(|to| format!("2025-01-01T00:{to}:00Z"))],
                    )
                    .unwrap();
                }
            }
        }
        let rt = tokio::runtime::Runtime::new().unwrap();
        let get = |uri: &str| {
            let (status, body) = rt.block_on(get_response(uri, state.clone()));
            assert_eq!(status, StatusCode::OK, "{uri}");
            body
        };
        let list = get("/api/workflows/runs?status=running,completed");
        let listed = |id: &str| {
            let runs = list.as_array().unwrap();
            runs.iter().find(|r| r["id"] == id).unwrap().clone()
        };
        for run in [
            listed(&running),
            get(&format!("/api/workflows/runs/{running}")),
        ] {
            assert_eq!(run["waited_ms"], 5 * 60_000, "{run}");
            assert_eq!(run["waiting_since"], "2025-01-01T00:30:00+00:00", "{run}");
        }
        for run in [listed(&ended), get(&format!("/api/workflows/runs/{ended}"))] {
            for key in ["waited_ms", "waiting_since"] {
                assert_eq!(run.get(key), Some(&serde_json::Value::Null), "{key}: {run}");
            }
        }
    }

    #[tokio::test]
    async fn runs_min_percentile_outside_0_to_100_is_400() {
        for value in ["101", "-1", "NaN"] {
            let uri = format!("/api/workflows/runs?min_percentile={value}");
            let (status, body) = get_response(&uri, empty_state().1).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{value}");
            assert_error_contains(&body, "min_percentile");
        }
        for value in ["0", "100"] {
            let uri = format!("/api/workflows/runs?min_percentile={value}");
            let (status, _) = get_response(&uri, empty_state().1).await;
            assert_eq!(status, StatusCode::OK, "{value}");
        }
    }

    #[tokio::test]
    async fn runs_filters_header_names_the_applied_filters() {
        for (query, want) in [
            ("", None),
            ("?top_level_only=false", None),
            ("?ticket=", None),
            ("?ticket=%20", None),
            ("?top_level_only=true", Some("top_level_only")),
            ("?ticket=41", Some("ticket")),
            (
                "?ticket=41&top_level_only=true",
                Some("top_level_only, ticket"),
            ),
            ("?min_percentile=90", Some("min_percentile")),
            (
                "?min_percentile=0&ticket=41&top_level_only=true",
                Some("top_level_only, ticket, min_percentile"),
            ),
            ("?exclude_dismissed=false", None),
            ("?exclude_dismissed=true", Some("exclude_dismissed")),
            (
                "?exclude_dismissed=true&top_level_only=true",
                Some("top_level_only, exclude_dismissed"),
            ),
        ] {
            let uri = format!("/api/workflows/runs{query}");
            let (status, headers, _) = get_response_with_headers(&uri, seeded_state().1).await;
            assert_eq!(status, StatusCode::OK, "{query}");
            let got = headers.get(FILTERS_HEADER).map(|v| v.to_str().unwrap());
            assert_eq!(got, want, "{query}");
        }
    }

    #[tokio::test]
    async fn status_valid_returns_200() {
        let (status, _) = get_response("/api/workflows/runs?status=running", empty_state().1).await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn status_bogus_returns_400() {
        let (status, body) =
            get_response("/api/workflows/runs?status=bogus", empty_state().1).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_error_contains(&body, "unknown WorkflowRunStatus: bogus");
    }

    #[tokio::test]
    async fn status_mixed_valid_and_bogus_returns_400() {
        let (status, _) =
            get_response("/api/workflows/runs?status=running,bogus", empty_state().1).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn status_empty_param_returns_200() {
        let (status, _) = get_response("/api/workflows/runs?status=", empty_state().1).await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn status_absent_returns_200() {
        let (status, _) = get_response("/api/workflows/runs", empty_state().1).await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn status_trailing_comma_returns_400() {
        let (status, _) =
            get_response("/api/workflows/runs?status=running,", empty_state().1).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn status_leading_comma_returns_400() {
        let (status, _) =
            get_response("/api/workflows/runs?status=,running", empty_state().1).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn status_double_comma_returns_400() {
        let (status, _) = get_response(
            "/api/workflows/runs?status=running,,waiting",
            empty_state().1,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn status_all_commas_returns_400() {
        let (status, body) = get_response("/api/workflows/runs?status=,,,", empty_state().1).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_error_contains(&body, "empty status token in list");
    }

    #[tokio::test]
    async fn status_whitespace_only_param_returns_400() {
        let (status, body) = get_response("/api/workflows/runs?status=%20", empty_state().1).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_error_contains(&body, "empty status token in list");
    }

    #[tokio::test]
    async fn status_whitespace_only_token_in_csv_returns_400() {
        let (status, body) = get_response(
            "/api/workflows/runs?status=running,%20,waiting",
            empty_state().1,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_error_contains(&body, "empty status token in list");
    }

    #[tokio::test]
    async fn status_whitespace_only_tokens_only_returns_400() {
        let (status, _) = get_response("/api/workflows/runs?status=%20,%20", empty_state().1).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn repo_filter_by_ulid_returns_matching_run() {
        let (_db, state) = empty_state();
        let repo_id = "01TESTREPOULID0000000000001";
        {
            let db = state.db.lock().await;
            conductor_core::test_helpers::insert_test_repo(&db, repo_id, "test-repo", "/tmp/repo");
            conductor_core::test_helpers::insert_test_worktree(
                &db,
                "wt1",
                repo_id,
                "feat-test",
                "/tmp/ws/feat-test",
            );
            conductor_core::test_helpers::insert_test_agent_run(&db, "ar1", "wt1");
            let run = conductor_core::workflow::create_workflow_run(
                &db,
                "test-wf",
                Some("wt1"),
                "ar1",
                false,
                "manual",
                None,
            )
            .unwrap();
            conductor_core::workflow::update_workflow_status(
                &db,
                &run.id,
                WorkflowRunStatus::Running,
                None,
                None,
            )
            .unwrap();
        }

        // Filtering by ULID returns the run
        let (status, body) =
            get_response(&format!("/api/workflows/runs?repo={repo_id}"), state).await;
        assert_eq!(status, StatusCode::OK);
        let runs = body.as_array().unwrap();
        assert_eq!(runs.len(), 1, "should return exactly one run for the repo");
    }

    #[tokio::test]
    async fn a_finished_run_has_its_total_duration() {
        let (_db, state) = seeded_state_with_agent_run();
        let run_id = {
            let db = state.db.lock().await;
            let run = conductor_core::workflow::create_workflow_run(
                &db,
                "test-wf",
                Some("w1"),
                "ar1",
                false,
                "manual",
                None,
            )
            .unwrap();
            let ended = conductor_core::test_helpers::t0();
            let started = (ended - chrono::Duration::seconds(90)).to_rfc3339();
            db.execute(
                "UPDATE workflow_runs SET started_at = ?1 WHERE id = ?2",
                rusqlite::params![started, run.id],
            )
            .unwrap();
            conductor_core::workflow::update_workflow_status_at(
                &db,
                &run.id,
                WorkflowRunStatus::Completed,
                None,
                None,
                ended,
            )
            .unwrap();
            run.id.clone()
        };

        let (status, body) = get_response(&format!("/api/workflows/runs/{run_id}"), state).await;
        assert_eq!(status, StatusCode::OK);
        let duration = body["total_duration_ms"]
            .as_i64()
            .unwrap_or_else(|| panic!("no total_duration_ms: {body}"));
        assert_eq!(duration, 90_000, "{body}");
    }

    #[tokio::test]
    async fn repo_filter_nonexistent_ulid_returns_404() {
        let (status, _) = get_response(
            "/api/workflows/runs?repo=01NONEXISTENTREPO000000000",
            empty_state().1,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn active_steps_attached_filters_to_running_and_waiting() {
        let (_db, state) = seeded_state_with_agent_run();
        {
            let db = state.db.lock().await;
            // worktree_id = None so the run is visible without an active worktree join
            let run = conductor_core::workflow::create_workflow_run(
                &db, "test-wf", None, "ar1", false, "manual", None,
            )
            .unwrap();
            conductor_core::workflow::update_workflow_status(
                &db,
                &run.id,
                WorkflowRunStatus::Running,
                None,
                None,
            )
            .unwrap();

            // Insert 4 steps with mixed statuses
            let id_a = conductor_core::workflow::insert_step(
                &db,
                &run.id,
                "step-running",
                "actor",
                false,
                0,
                0,
            )
            .unwrap();
            conductor_core::workflow::update_step_status(
                &db,
                &id_a,
                WorkflowStepStatus::Running,
                None,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            let id_b = conductor_core::workflow::insert_step(
                &db,
                &run.id,
                "step-waiting",
                "actor",
                false,
                1,
                0,
            )
            .unwrap();
            conductor_core::workflow::update_step_status(
                &db,
                &id_b,
                WorkflowStepStatus::Waiting,
                None,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            let id_c = conductor_core::workflow::insert_step(
                &db,
                &run.id,
                "step-completed",
                "actor",
                false,
                2,
                0,
            )
            .unwrap();
            conductor_core::workflow::update_step_status(
                &db,
                &id_c,
                WorkflowStepStatus::Completed,
                None,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            let id_d = conductor_core::workflow::insert_step(
                &db,
                &run.id,
                "step-failed",
                "actor",
                false,
                3,
                0,
            )
            .unwrap();
            conductor_core::workflow::update_step_status(
                &db,
                &id_d,
                WorkflowStepStatus::Failed,
                None,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            conductor_core::queue::test_setters::give_step_a_place(
                &db,
                "compute",
                &run.id,
                "step-running",
            );
        }

        let (status, body) = get_response("/api/workflows/runs", state).await;
        assert_eq!(status, StatusCode::OK);

        let runs = body.as_array().unwrap();
        assert_eq!(runs.len(), 1);

        let active_steps = runs[0]["active_steps"].as_array().unwrap();
        assert_eq!(
            active_steps.len(),
            2,
            "only running and waiting steps should be attached"
        );

        let step_names: Vec<&str> = active_steps
            .iter()
            .map(|s| s["step_name"].as_str().unwrap())
            .collect();
        assert!(
            step_names.contains(&"step-running"),
            "running step should be included"
        );
        assert!(
            step_names.contains(&"step-waiting"),
            "waiting step should be included"
        );
        // Each one says its pool (#4189).
        for step in active_steps {
            assert!(step.get("pool").is_some(), "{step}");
        }
        let running = active_steps
            .iter()
            .find(|s| s["step_name"] == "step-running")
            .unwrap();
        assert_eq!(running["pool"], "compute");
    }

    /// The run detail has the active steps too, and a step in no pool says `null` (#4189).
    #[tokio::test]
    async fn the_run_detail_has_each_active_steps_pool() {
        let (_db, state) = seeded_state_with_agent_run();
        let run_id = {
            let db = state.db.lock().await;
            let run = conductor_core::workflow::create_workflow_run(
                &db, "test-wf", None, "ar1", false, "manual", None,
            )
            .unwrap();
            conductor_core::workflow::update_workflow_status(
                &db,
                &run.id,
                WorkflowRunStatus::Running,
                None,
                None,
            )
            .unwrap();
            let step =
                conductor_core::workflow::insert_step(&db, &run.id, "lint", "script", false, 0, 0)
                    .unwrap();
            conductor_core::workflow::update_step_status(
                &db,
                &step,
                WorkflowStepStatus::Running,
                None,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            run.id.clone()
        };

        let (status, body) = get_response(&format!("/api/workflows/runs/{run_id}"), state).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let steps = body["active_steps"].as_array().unwrap();
        assert_eq!(steps.len(), 1, "{body}");
        assert_eq!(steps[0]["step_name"], "lint");
        assert_eq!(steps[0]["pool"], serde_json::Value::Null);
    }

    #[tokio::test]
    async fn fire_workflow_notification_completes_without_panic() {
        let conn = conductor_core::test_helpers::create_test_conn();
        let (file_db, _) = conductor_core::test_helpers::create_file_test_db();
        let db_path = file_db.path().to_path_buf();
        let notifications = conductor_core::config::NotificationConfig::default(); // enabled=false

        crate::timings::spawn_blocking(move || {
            let ctx = NotificationCtx {
                conn: &conn,
                config: &notifications,
                hooks: conductor_core::notify::NotifyHooks::none(),
                dedup_store: Arc::new(conductor_core::notify::SqliteDedupStore::new(db_path)),
            };
            fire_workflow_notification(
                &ctx,
                &WorkflowNotificationArgs {
                    run_id: "test-run-id",
                    workflow_name: "test-wf",
                    target_label: None,
                    succeeded: false,
                    parent_workflow_run_id: None,
                    repo_slug: "",
                    branch: "",
                    duration_ms: None,
                    ticket_url: None,
                    error: None,
                    repo_id: None,
                    worktree_id: None,
                },
            );
        })
        .await
        .unwrap();
    }

    fn test_notification_config() -> conductor_core::config::NotificationConfig {
        conductor_core::config::NotificationConfig {
            enabled: true,
            workflows: Some(conductor_core::config::WorkflowNotificationConfig {
                on_success: true,
                on_failure: true,
                on_gate_human: true,
                on_gate_ci: false,
                on_gate_pr_review: true,
                on_stale: true,
            }),
            web_url: None,
            session_idle: Default::default(),
            idle_after_secs: 180,
            apns: None,
        }
    }

    #[tokio::test]
    async fn error_path_key_deduplicates() {
        let (file_db, _) = conductor_core::test_helpers::create_file_test_db();
        let db_path = file_db.path().to_path_buf();

        let (_state_db, state) = empty_state();
        let db = Arc::clone(&state.db);
        let notifications = test_notification_config();

        // The minute the key names: only part of the key, which the code under test doesn't read.
        let bucket = conductor_core::test_helpers::t0().timestamp() / 60;
        let key = format!("wf-err:my-workflow:repo/wt:{bucket}");

        // First call — simulates one web process observing the failure
        let db1 = Arc::clone(&db);
        let notifications1 = notifications.clone();
        let key1 = key.clone();
        let db_path1 = db_path.clone();
        crate::timings::spawn_blocking(move || {
            let conn = db1.blocking_lock();
            let ctx = NotificationCtx {
                conn: &conn,
                config: &notifications1,
                hooks: conductor_core::notify::NotifyHooks::none(),
                dedup_store: Arc::new(conductor_core::notify::SqliteDedupStore::new(db_path1)),
            };
            fire_workflow_notification(
                &ctx,
                &WorkflowNotificationArgs {
                    run_id: &key1,
                    workflow_name: "my-workflow",
                    target_label: Some("repo/wt"),
                    succeeded: false,
                    parent_workflow_run_id: None,
                    repo_slug: "",
                    branch: "",
                    duration_ms: None,
                    ticket_url: None,
                    error: None,
                    repo_id: None,
                    worktree_id: None,
                },
            );
        })
        .await
        .unwrap();

        // Second call — simulates a concurrent web process observing the same failure
        let db2 = Arc::clone(&db);
        let key2 = key.clone();
        let db_path2 = db_path.clone();
        crate::timings::spawn_blocking(move || {
            let conn = db2.blocking_lock();
            let ctx = NotificationCtx {
                conn: &conn,
                config: &notifications,
                hooks: conductor_core::notify::NotifyHooks::none(),
                dedup_store: Arc::new(conductor_core::notify::SqliteDedupStore::new(db_path2)),
            };
            fire_workflow_notification(
                &ctx,
                &WorkflowNotificationArgs {
                    run_id: &key2,
                    workflow_name: "my-workflow",
                    target_label: Some("repo/wt"),
                    succeeded: false,
                    parent_workflow_run_id: None,
                    repo_slug: "",
                    branch: "",
                    duration_ms: None,
                    ticket_url: None,
                    error: None,
                    repo_id: None,
                    worktree_id: None,
                },
            );
        })
        .await
        .unwrap();

        // Dedup: only one row should exist despite two calls with the same key
        let conn2 = rusqlite::Connection::open(&db_path).unwrap();
        let count: i64 = conn2
            .query_row(
                "SELECT COUNT(*) FROM notification_log WHERE entity_id = ?1 AND event_type = 'failed'",
                [&key],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            count, 1,
            "duplicate error-path notifications must be deduped to a single log row"
        );
    }

    #[tokio::test]
    async fn fire_workflow_notification_with_notifications_enabled_claims_log_row() {
        let (file_db, conn) = conductor_core::test_helpers::create_file_test_db();
        let db_path = file_db.path().to_path_buf();
        let notifications = test_notification_config();

        crate::timings::spawn_blocking(move || {
            let ctx = NotificationCtx {
                conn: &conn,
                config: &notifications,
                hooks: conductor_core::notify::NotifyHooks::none(),
                dedup_store: Arc::new(conductor_core::notify::SqliteDedupStore::new(
                    db_path.clone(),
                )),
            };
            fire_workflow_notification(
                &ctx,
                &WorkflowNotificationArgs {
                    run_id: "run-notify-1",
                    workflow_name: "my-workflow",
                    target_label: None,
                    succeeded: true,
                    parent_workflow_run_id: None,
                    repo_slug: "",
                    branch: "",
                    duration_ms: None,
                    ticket_url: None,
                    error: None,
                    repo_id: None,
                    worktree_id: None,
                },
            );

            // Verify the dedup row was inserted into notification_log
            let conn2 = rusqlite::Connection::open(&db_path).unwrap();
            let count: i64 = conn2
                .query_row(
                    "SELECT COUNT(*) FROM notification_log WHERE entity_id = ?1 AND event_type = ?2",
                    rusqlite::params!["run-notify-1", "completed"],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(
                count, 1,
                "notification_log must contain exactly one dedup row"
            );
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn a_resumed_runs_notification_does_not_need_the_shared_connection() {
        let (_db, state) = seeded_state();
        state.config.write().await.notifications = test_notification_config();
        let shared = state.db.lock().await;

        let notifier = state.clone();
        let fired = crate::timings::spawn_blocking(move || {
            fire_notification_via_state(
                &notifier,
                &WorkflowNotificationArgs {
                    run_id: "run-notify-2",
                    workflow_name: "my-workflow",
                    target_label: None,
                    succeeded: true,
                    parent_workflow_run_id: None,
                    repo_slug: "",
                    branch: "",
                    duration_ms: None,
                    ticket_url: None,
                    error: None,
                    repo_id: None,
                    worktree_id: None,
                },
            );
        });
        tokio::time::timeout(std::time::Duration::from_secs(20), fired)
            .await
            .expect("it doesn't wait for the shared connection")
            .unwrap();

        let claimed: i64 = shared
            .query_row(
                "SELECT COUNT(*) FROM notification_log WHERE entity_id = 'run-notify-2'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(claimed, 1, "the notification was fired");
    }

    /// Cancelling waits for the run's agent to exit; other routes answer meanwhile.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_api_answers_while_a_cancel_waits_for_an_agent() {
        use conductor_core::agent::{AgentManager, AgentRunStatus};
        use std::io::BufRead;
        use std::os::unix::process::CommandExt;
        use std::time::Duration;

        // The agent ignores SIGTERM. It has its own process group, because a cancel signals the
        // whole group.
        let mut agent = std::process::Command::new("sh")
            .args(["-c", "trap '' TERM; echo ready; sleep 30"])
            .stdout(std::process::Stdio::piped())
            .process_group(0)
            .spawn()
            .unwrap();
        let mut ready = String::new();
        std::io::BufReader::new(agent.stdout.take().unwrap())
            .read_line(&mut ready)
            .unwrap();
        assert_eq!(ready, "ready\n");

        let (_db, state) = seeded_state_with_agent_run();
        let run_id = {
            let db = state.db.lock().await;
            AgentManager::new(&db)
                .update_run_subprocess_pid("ar1", agent.id())
                .unwrap();
            let run_id = conductor_core::test_helpers::seed_workflow_run_on_worktree(
                &db,
                "w1",
                "wf",
                WorkflowRunStatus::Running,
                None,
                None,
            );
            let step =
                conductor_core::workflow::insert_step(&db, &run_id, "build", "actor", false, 0, 0)
                    .unwrap();
            conductor_core::workflow::update_step_status(
                &db,
                &step,
                WorkflowStepStatus::Running,
                Some("ar1"),
                None,
                None,
                None,
                None,
            )
            .unwrap();
            run_id
        };

        let request = Request::builder()
            .method("POST")
            .uri(format!("/api/workflows/runs/{run_id}/cancel"))
            .body(Body::empty())
            .unwrap();
        let cancel = tokio::spawn(api_router().with_state(state.clone()).oneshot(request));

        // The agent's run is stored as cancelled just before the agent is signalled.
        let own = conductor_core::db::open_database(&state.db_path).unwrap();
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let run = AgentManager::new(&own).get_run("ar1").unwrap().unwrap();
                if run.status == AgentRunStatus::Cancelled {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the cancel reaches the agent");

        let (status, _) =
            tokio::time::timeout(Duration::from_secs(1), get_response("/api/repos", state))
                .await
                .expect("GET /api/repos answers in under 1 second");
        assert_eq!(status, StatusCode::OK);
        assert!(!cancel.is_finished(), "the cancel still waits");

        agent.kill().unwrap();
        agent.wait().unwrap();
        let response = cancel.await.unwrap().unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    // --- get_workflow_step_log tests ---

    /// Seed the minimum FK chain needed for workflow run tests via AgentManager.
    /// Returns the generated run id.
    fn insert_agent_run(
        db: &rusqlite::Connection,
        worktree_id: &str,
        prompt: &str,
        status: &str,
        log_file: &str,
    ) -> String {
        use conductor_core::agent::AgentManager;
        let mgr = AgentManager::new(db);
        let run = mgr
            .create_run(Some(worktree_id), prompt, None)
            .expect("create agent run");
        mgr.update_run_log_file(&run.id, log_file)
            .expect("set log_file");
        if status == "completed" {
            mgr.update_run_completed(
                &run.id, None, None, None, None, None, None, None, None, None,
            )
            .expect("complete run");
        } else if status != "running" {
            panic!(
                "insert_agent_run: unsupported status {status:?}; use \"running\" or \"completed\""
            );
        }
        run.id
    }

    async fn seed_workflow_fixtures(state: &AppState) -> String {
        let db = state.db.lock().await;
        conductor_core::test_helpers::insert_test_repo(&db, "r1", "test-repo", "/tmp/repo");
        conductor_core::test_helpers::insert_test_worktree(
            &db,
            "w1",
            "r1",
            "feat-test",
            "/tmp/ws/feat-test",
        );
        conductor_core::test_helpers::insert_test_agent_run(&db, "ar1", "w1");
        conductor_core::workflow::create_workflow_run(
            &db, "test-wf", None, "ar1", false, "manual", None,
        )
        .unwrap()
        .id
        .clone()
    }

    // --- get_gate_plan tests ---

    /// A run waiting at a gate whose preceding step emitted `plan_path`; the run's
    /// worktree is `root`.
    async fn seed_plan_gate(state: &AppState, root: &std::path::Path, plan_path: &str) -> String {
        let run_id = seed_workflow_fixtures(state).await;
        let db = state.db.lock().await;
        db.execute(
            "UPDATE worktrees SET path = ?1 WHERE id = 'w1'",
            [root.to_str().unwrap()],
        )
        .unwrap();
        db.execute(
            "UPDATE workflow_runs SET worktree_id = 'w1' WHERE id = ?1",
            [&run_id],
        )
        .unwrap();
        let out = serde_json::json!({ "plan_path": plan_path }).to_string();
        db.execute(
            "INSERT INTO workflow_run_steps \
             (id, workflow_run_id, step_name, role, position, status, started_at, structured_output) \
             VALUES ('p1', ?1, 'plan', 'actor', 0, 'completed', '2026-01-01T00:00:00Z', ?2)",
            rusqlite::params![run_id, out],
        )
        .unwrap();
        db.execute(
            "INSERT INTO workflow_run_steps \
             (id, workflow_run_id, step_name, role, position, status, started_at, gate_type) \
             VALUES ('g1', ?1, 'human_review', 'gate', 1, 'waiting', '2026-01-01T00:00:01Z', 'human_review')",
            [&run_id],
        )
        .unwrap();
        run_id
    }

    #[tokio::test]
    async fn gate_plan_without_waiting_gate_is_404() {
        let (_db, state) = empty_state();
        let run_id = seed_workflow_fixtures(&state).await;
        let (status, _) =
            get_response(&format!("/api/workflows/runs/{run_id}/gate/plan"), state).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn gate_plan_returns_the_file_inside_the_worktree() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("PLAN.md"), "# the plan").unwrap();
        let (_db, state) = empty_state();
        let plan = tmp.path().join("PLAN.md");
        let run_id = seed_plan_gate(&state, tmp.path(), plan.to_str().unwrap()).await;
        let (status, body) =
            get_response(&format!("/api/workflows/runs/{run_id}/gate/plan"), state).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        // The exact JSON the iPhone app decodes (#3805).
        assert_eq!(
            body,
            serde_json::json!({
                "run_id": run_id,
                "step_id": "g1",
                "step_name": "human_review",
                "plan_path": plan.to_str().unwrap(),
                "content": "# the plan",
                "size_bytes": 10,
                "truncated": false,
            })
        );
    }

    #[tokio::test]
    async fn gate_plan_without_plan_path_is_404() {
        let tmp = tempfile::tempdir().unwrap();
        let (_db, state) = empty_state();
        let run_id = seed_plan_gate(&state, tmp.path(), "PLAN.md").await;
        state
            .db
            .lock()
            .await
            .execute(
                "UPDATE workflow_run_steps SET structured_output = '{}' WHERE id = 'p1'",
                [],
            )
            .unwrap();
        let (status, _) =
            get_response(&format!("/api/workflows/runs/{run_id}/gate/plan"), state).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn gate_plan_for_a_run_with_no_worktree_or_repo_is_404() {
        let tmp = tempfile::tempdir().unwrap();
        let (_db, state) = empty_state();
        let run_id = seed_plan_gate(&state, tmp.path(), "PLAN.md").await;
        state
            .db
            .lock()
            .await
            .execute(
                "UPDATE workflow_runs SET worktree_id = NULL, repo_id = NULL WHERE id = ?1",
                [&run_id],
            )
            .unwrap();
        let (status, _) =
            get_response(&format!("/api/workflows/runs/{run_id}/gate/plan"), state).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn gate_plan_with_a_missing_file_is_404() {
        let tmp = tempfile::tempdir().unwrap();
        let (_db, state) = empty_state();
        let run_id = seed_plan_gate(&state, tmp.path(), "NOPE.md").await;
        let (status, body) =
            get_response(&format!("/api/workflows/runs/{run_id}/gate/plan"), state).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    }

    #[tokio::test]
    async fn gate_plan_over_the_cap_is_truncated() {
        let cap = conductor_core::workflow::GATE_PLAN_MAX_BYTES as usize;
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("PLAN.md"), vec![b'a'; cap + 10]).unwrap();
        let (_db, state) = empty_state();
        let run_id = seed_plan_gate(&state, tmp.path(), "PLAN.md").await;
        let (status, body) =
            get_response(&format!("/api/workflows/runs/{run_id}/gate/plan"), state).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["truncated"], true);
        assert_eq!(body["content"].as_str().unwrap().len(), cap);
        assert_eq!(body["size_bytes"], (cap + 10) as u64);
    }

    #[tokio::test]
    async fn gate_plan_outside_the_worktree_is_403() {
        let wt = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        std::fs::write(other.path().join("secret.txt"), "s").unwrap();
        let (_db, state) = empty_state();
        let secret = other.path().join("secret.txt");
        let run_id = seed_plan_gate(&state, wt.path(), secret.to_str().unwrap()).await;
        let (status, _) =
            get_response(&format!("/api/workflows/runs/{run_id}/gate/plan"), state).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }

    // --- get_workflow_steps tests ---

    /// The iPhone app reads a review round's numbers from here (#3833).
    #[tokio::test]
    async fn steps_return_the_review_stop_counts_in_structured_output() {
        let (_db, state) = empty_state();
        let run_id = seed_workflow_fixtures(&state).await;
        let out = serde_json::json!({
            "markers": ["stop_for_review"],
            "review_rounds": "2",
            "review_blocking": "1",
            "review_repeated": "1",
            "review_max_rounds": "3",
        })
        .to_string();
        state
            .db
            .lock()
            .await
            .execute(
                "INSERT INTO workflow_run_steps \
                 (id, workflow_run_id, step_name, role, position, status, started_at, structured_output) \
                 VALUES ('rs1', ?1, 'review-stop', 'script', 0, 'completed', '2026-01-01T00:00:00Z', ?2)",
                rusqlite::params![run_id, out],
            )
            .unwrap();
        let (status, body) =
            get_response(&format!("/api/workflows/runs/{run_id}/steps"), state).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let step = body
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["step_name"] == "review-stop")
            .expect("review-stop step");
        let output: serde_json::Value =
            serde_json::from_str(step["structured_output"].as_str().unwrap()).unwrap();
        assert_eq!(output["review_blocking"], "1");
        assert_eq!(output["review_repeated"], "1");
        assert_eq!(output["review_max_rounds"], "3");
    }

    #[tokio::test]
    async fn step_log_run_not_found_returns_error() {
        let (status, _) = get_response(
            "/api/workflows/runs/nonexistent-run/steps/my-step/log",
            empty_state().1,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn step_log_step_not_found_returns_error() {
        let (_db, state) = empty_state();
        let run_id = seed_workflow_fixtures(&state).await;
        let (status, body) = get_response(
            &format!("/api/workflows/runs/{run_id}/steps/missing-step/log"),
            state,
        )
        .await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_error_contains(&body, "not found in run");
    }

    #[tokio::test]
    async fn step_log_no_child_run_returns_error() {
        let (_db, state) = empty_state();
        let run_id = seed_workflow_fixtures(&state).await;
        {
            let db = state.db.lock().await;
            conductor_core::workflow::insert_step(&db, &run_id, "gate-step", "actor", false, 0, 0)
                .unwrap();
            // step is left with child_run_id = NULL (pending, no agent launched)
        }
        let (status, body) = get_response(
            &format!("/api/workflows/runs/{run_id}/steps/gate-step/log"),
            state,
        )
        .await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_error_contains(&body, "has no agent run");
    }

    #[tokio::test]
    async fn step_log_missing_file_returns_io_error() {
        let (_db, state) = empty_state();
        let run_id = seed_workflow_fixtures(&state).await;
        {
            let db = state.db.lock().await;
            // Insert a second agent run to act as the child
            let log_dir = conductor_core::test_helpers::ensure_agent_log_dir();
            let nonexistent = log_dir
                .join("test-web-nonexistent-missing.log")
                .to_str()
                .unwrap()
                .to_string();
            let ar2 = insert_agent_run(&db, "w1", "child", "running", &nonexistent);
            let step_id = conductor_core::workflow::insert_step(
                &db, &run_id, "my-step", "actor", false, 0, 0,
            )
            .unwrap();
            conductor_core::workflow::update_step_status(
                &db,
                &step_id,
                conductor_core::workflow::WorkflowStepStatus::Running,
                Some(&ar2),
                None,
                None,
                None,
                None,
            )
            .unwrap();
        }
        let (status, body) = get_response(
            &format!("/api/workflows/runs/{run_id}/steps/my-step/log"),
            state,
        )
        .await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_error_contains(&body, "test-web-nonexistent-missing.log");
        assert_error_contains(&body, &run_id);
        assert_error_contains(&body, "my-step");
    }

    /// While a script step runs, its log path is recorded before the file exists (#4306).
    #[tokio::test]
    async fn step_log_of_script_step_without_its_file() {
        let (_db, state) = empty_state();
        let run_id = seed_workflow_fixtures(&state).await;
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("verify.log").to_str().unwrap().to_string();
        let step_id = {
            let db = state.db.lock().await;
            let id = conductor_core::workflow::insert_step_running(
                &db, &run_id, "verify", "script", false, 0, 0, 0,
            )
            .unwrap();
            conductor_core::workflow::set_step_output_file(&db, &id, &log).unwrap();
            id
        };
        let url = format!("/api/workflows/runs/{run_id}/steps/verify/log");

        let (status, body) = get_response(&url, state.clone()).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let text = body["log"].as_str().unwrap();
        assert!(text.contains("status: running"), "{text}");
        assert!(
            text.contains("Script step 'verify' has no log yet: it is still running."),
            "{text}"
        );

        state
            .db
            .lock()
            .await
            .execute(
                "UPDATE workflow_run_steps SET status = 'completed' WHERE id = ?1",
                [&step_id],
            )
            .unwrap();
        let (status, body) = get_response(&url, state).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_error_contains(&body, "Log file not found for script step 'verify'");
        assert_error_contains(&body, &log);
    }

    #[tokio::test]
    async fn step_log_happy_path_returns_log_content() {
        let (_db, state) = empty_state();
        let run_id = seed_workflow_fixtures(&state).await;

        // Write a temp log file inside agent_log_dir so validation passes.
        let log_dir = conductor_core::test_helpers::ensure_agent_log_dir();
        let log_file = tempfile::Builder::new().tempfile_in(&log_dir).unwrap();
        std::fs::write(log_file.path(), "hello from the agent").unwrap();
        let log_path = log_file.path().to_str().unwrap().to_string();

        {
            let db = state.db.lock().await;
            let ar2 = insert_agent_run(&db, "w1", "child", "running", &log_path);
            let step_id = conductor_core::workflow::insert_step(
                &db, &run_id, "my-step", "actor", false, 0, 0,
            )
            .unwrap();
            conductor_core::workflow::update_step_status(
                &db,
                &step_id,
                conductor_core::workflow::WorkflowStepStatus::Running,
                Some(&ar2),
                None,
                None,
                None,
                None,
            )
            .unwrap();
        }

        let (status, body) = get_response(
            &format!("/api/workflows/runs/{run_id}/steps/my-step/log"),
            state,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, serde_json::json!({ "log": "hello from the agent" }));
    }

    #[tokio::test]
    async fn step_log_mode_result_returns_only_final_result() {
        let (_db, state) = empty_state();
        let run_id = seed_workflow_fixtures(&state).await;

        let log_dir = conductor_core::test_helpers::ensure_agent_log_dir();
        let log_file = tempfile::Builder::new().tempfile_in(&log_dir).unwrap();
        std::fs::write(
            log_file.path(),
            "{\"type\":\"assistant\",\"note\":\"chatter\"}\n{\"type\":\"result\",\"result\":\"final answer\"}\n",
        )
        .unwrap();
        let log_path = log_file.path().to_str().unwrap().to_string();

        {
            let db = state.db.lock().await;
            let ar2 = insert_agent_run(&db, "w1", "child", "completed", &log_path);
            let step_id = conductor_core::workflow::insert_step(
                &db, &run_id, "my-step", "actor", false, 0, 0,
            )
            .unwrap();
            conductor_core::workflow::update_step_status(
                &db,
                &step_id,
                conductor_core::workflow::WorkflowStepStatus::Completed,
                Some(&ar2),
                None,
                None,
                None,
                None,
            )
            .unwrap();
        }

        let (status, body) = get_response(
            &format!("/api/workflows/runs/{run_id}/steps/my-step/log?mode=result"),
            state,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let log = body["log"].as_str().unwrap();
        assert!(log.contains("final answer"), "got: {log}");
        assert!(!log.contains("chatter"), "got: {log}");
    }

    /// Seed a completed step `my-step` whose agent log holds `content`. Returns the
    /// run id and the log file, which must outlive the request.
    async fn seed_step_with_log(
        state: &AppState,
        content: &str,
    ) -> (String, tempfile::NamedTempFile) {
        let run_id = seed_workflow_fixtures(state).await;
        let log_dir = conductor_core::test_helpers::ensure_agent_log_dir();
        let log_file = tempfile::Builder::new().tempfile_in(&log_dir).unwrap();
        std::fs::write(log_file.path(), content).unwrap();
        let log_path = log_file.path().to_str().unwrap().to_string();
        let db = state.db.lock().await;
        let ar2 = insert_agent_run(&db, "w1", "child", "completed", &log_path);
        let step_id =
            conductor_core::workflow::insert_step(&db, &run_id, "my-step", "actor", false, 0, 0)
                .unwrap();
        conductor_core::workflow::update_step_status(
            &db,
            &step_id,
            conductor_core::workflow::WorkflowStepStatus::Completed,
            Some(&ar2),
            None,
            None,
            None,
            None,
        )
        .unwrap();
        (run_id, log_file)
    }

    #[tokio::test]
    async fn step_log_mode_tail_returns_last_lines() {
        let (_db, state) = empty_state();
        let content: String = (0..5).map(|i| format!("{{\"i\":{i}}}\n")).collect();
        let (run_id, _log) = seed_step_with_log(&state, &content).await;

        let (status, body) = get_response(
            &format!("/api/workflows/runs/{run_id}/steps/my-step/log?mode=tail&lines=1"),
            state,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let log = body["log"].as_str().unwrap();
        assert!(log.contains("last 1 of 5 messages"), "got: {log}");
        assert!(log.contains("{\"i\":4}"), "got: {log}");
        assert!(!log.contains("{\"i\":3}"), "got: {log}");
    }

    #[tokio::test]
    async fn step_log_without_mode_returns_full_log() {
        let (_db, state) = empty_state();
        let content = "{\"type\":\"assistant\"}\n{\"type\":\"result\",\"result\":\"done\"}\n";
        let (run_id, _log) = seed_step_with_log(&state, content).await;

        let (status, body) = get_response(
            &format!("/api/workflows/runs/{run_id}/steps/my-step/log"),
            state,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        // Full mode is the raw file, with no header.
        assert_eq!(body["log"], content);
    }

    #[tokio::test]
    async fn step_log_invalid_mode_returns_error() {
        let (_db, state) = empty_state();
        let (run_id, _log) = seed_step_with_log(&state, "x\n").await;

        let (status, body) = get_response(
            &format!("/api/workflows/runs/{run_id}/steps/my-step/log?mode=bogus"),
            state,
        )
        .await;
        assert!(
            status.is_client_error() || status.is_server_error(),
            "{status}"
        );
        assert_error_contains(&body, "Invalid mode 'bogus'");
    }

    #[tokio::test]
    async fn step_log_multi_iteration_returns_last_iteration() {
        let (_db, state) = empty_state();
        let run_id = seed_workflow_fixtures(&state).await;

        // Write two log files inside agent_log_dir so validation passes.
        let log_dir = conductor_core::test_helpers::ensure_agent_log_dir();
        let log_iter0 = tempfile::Builder::new().tempfile_in(&log_dir).unwrap();
        std::fs::write(log_iter0.path(), "iteration 0 log").unwrap();
        let log_iter1 = tempfile::Builder::new().tempfile_in(&log_dir).unwrap();
        std::fs::write(log_iter1.path(), "iteration 1 log").unwrap();
        let path0 = log_iter0.path().to_str().unwrap().to_string();
        let path1 = log_iter1.path().to_str().unwrap().to_string();

        {
            let db = state.db.lock().await;
            // Agent run for iteration 0
            let ar_iter0 = insert_agent_run(&db, "w1", "child-iter0", "completed", &path0);
            // Agent run for iteration 1
            let ar_iter1 = insert_agent_run(&db, "w1", "child-iter1", "running", &path1);
            // Insert iteration 0 step
            let step0_id = conductor_core::workflow::insert_step(
                &db, &run_id, "my-step", "actor", false, 0, 0,
            )
            .unwrap();
            conductor_core::workflow::update_step_status(
                &db,
                &step0_id,
                conductor_core::workflow::WorkflowStepStatus::Completed,
                Some(&ar_iter0),
                None,
                None,
                None,
                None,
            )
            .unwrap();
            // Insert iteration 1 step (same step_name, higher iteration)
            let step1_id = conductor_core::workflow::insert_step(
                &db, &run_id, "my-step", "actor", false, 0, 1,
            )
            .unwrap();
            conductor_core::workflow::update_step_status(
                &db,
                &step1_id,
                conductor_core::workflow::WorkflowStepStatus::Running,
                Some(&ar_iter1),
                None,
                None,
                None,
                None,
            )
            .unwrap();
        }

        let (status, body) = get_response(
            &format!("/api/workflows/runs/{run_id}/steps/my-step/log"),
            state,
        )
        .await;
        // Should return the log for the highest iteration (iteration 1)
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["log"], "iteration 1 log");
    }

    #[tokio::test]
    async fn step_log_three_iterations_returns_last() {
        let (_db, state) = empty_state();
        let run_id = seed_workflow_fixtures(&state).await;

        // Write log files inside agent_log_dir so validation passes.
        let log_dir = conductor_core::test_helpers::ensure_agent_log_dir();
        let log_iter0 = tempfile::Builder::new().tempfile_in(&log_dir).unwrap();
        std::fs::write(log_iter0.path(), "iteration 0 log").unwrap();
        let log_iter1 = tempfile::Builder::new().tempfile_in(&log_dir).unwrap();
        std::fs::write(log_iter1.path(), "iteration 1 log").unwrap();
        let log_iter2 = tempfile::Builder::new().tempfile_in(&log_dir).unwrap();
        std::fs::write(log_iter2.path(), "iteration 2 log").unwrap();
        let path0 = log_iter0.path().to_str().unwrap().to_string();
        let path1 = log_iter1.path().to_str().unwrap().to_string();
        let path2 = log_iter2.path().to_str().unwrap().to_string();

        {
            let db = state.db.lock().await;
            for (path, iter) in [
                (path0.as_str(), 0i64),
                (path1.as_str(), 1i64),
                (path2.as_str(), 2i64),
            ] {
                let run_id_iter = insert_agent_run(&db, "w1", "child", "completed", path);
                let step_id = conductor_core::workflow::insert_step(
                    &db, &run_id, "tri-step", "actor", false, 0, iter,
                )
                .unwrap();
                conductor_core::workflow::update_step_status(
                    &db,
                    &step_id,
                    conductor_core::workflow::WorkflowStepStatus::Completed,
                    Some(&run_id_iter),
                    None,
                    None,
                    None,
                    None,
                )
                .unwrap();
            }
        }

        let (status, body) = get_response(
            &format!("/api/workflows/runs/{run_id}/steps/tri-step/log"),
            state,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["log"], "iteration 2 log");
    }

    #[tokio::test]
    async fn step_log_multi_step_name_isolation() {
        let (_db, state) = empty_state();
        let run_id = seed_workflow_fixtures(&state).await;

        // Write log files inside agent_log_dir so validation passes.
        let log_dir = conductor_core::test_helpers::ensure_agent_log_dir();
        let log_build = tempfile::Builder::new().tempfile_in(&log_dir).unwrap();
        std::fs::write(log_build.path(), "build step log").unwrap();
        let log_deploy0 = tempfile::Builder::new().tempfile_in(&log_dir).unwrap();
        std::fs::write(log_deploy0.path(), "deploy iteration 0 log").unwrap();
        let log_deploy1 = tempfile::Builder::new().tempfile_in(&log_dir).unwrap();
        std::fs::write(log_deploy1.path(), "deploy iteration 1 log").unwrap();
        let path_build = log_build.path().to_str().unwrap().to_string();
        let path_deploy0 = log_deploy0.path().to_str().unwrap().to_string();
        let path_deploy1 = log_deploy1.path().to_str().unwrap().to_string();

        {
            let db = state.db.lock().await;
            // build step (iteration 0)
            let ar_iso_build = insert_agent_run(&db, "w1", "build", "completed", &path_build);
            let build_step_id =
                conductor_core::workflow::insert_step(&db, &run_id, "build", "actor", false, 0, 0)
                    .unwrap();
            conductor_core::workflow::update_step_status(
                &db,
                &build_step_id,
                conductor_core::workflow::WorkflowStepStatus::Completed,
                Some(&ar_iso_build),
                None,
                None,
                None,
                None,
            )
            .unwrap();

            // deploy step iteration 0
            let ar_iso_dep0 = insert_agent_run(&db, "w1", "deploy0", "completed", &path_deploy0);
            let dep0_id =
                conductor_core::workflow::insert_step(&db, &run_id, "deploy", "actor", false, 0, 0)
                    .unwrap();
            conductor_core::workflow::update_step_status(
                &db,
                &dep0_id,
                conductor_core::workflow::WorkflowStepStatus::Completed,
                Some(&ar_iso_dep0),
                None,
                None,
                None,
                None,
            )
            .unwrap();

            // deploy step iteration 1
            let ar_iso_dep1 = insert_agent_run(&db, "w1", "deploy1", "running", &path_deploy1);
            let dep1_id =
                conductor_core::workflow::insert_step(&db, &run_id, "deploy", "actor", false, 0, 1)
                    .unwrap();
            conductor_core::workflow::update_step_status(
                &db,
                &dep1_id,
                conductor_core::workflow::WorkflowStepStatus::Running,
                Some(&ar_iso_dep1),
                None,
                None,
                None,
                None,
            )
            .unwrap();
        }

        let (status, body) = get_response(
            &format!("/api/workflows/runs/{run_id}/steps/deploy/log"),
            state,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["log"], "deploy iteration 1 log");
    }

    // --- POST /api/workflows/runs/{id}/pause (#3911) ---

    async fn post_pause(
        state: AppState,
        uri: String,
        body: &str,
    ) -> (StatusCode, serde_json::Value) {
        let req = Request::builder()
            .method("POST")
            .uri(uri)
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let response = api_router().with_state(state).oneshot(req).await.unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, serde_json::from_slice(&bytes).unwrap_or_default())
    }

    #[test]
    fn pause_a_live_run_asks_for_the_pause_and_says_so() {
        let (_db, state) = seeded_state();
        let id = seed_runs(&state, "w1", WorkflowRunStatus::Running, 1, 0).remove(0);
        let uri = format!("/api/workflows/runs/{id}/pause");
        let rt = tokio::runtime::Runtime::new().unwrap();

        let (status, body) = rt.block_on(post_pause(
            state.clone(),
            uri.clone(),
            r#"{"reason": "an upgrade"}"#,
        ));
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["run_id"], id.as_str());
        assert_eq!(body["reason"], "an upgrade");
        assert_eq!(body["already_requested"], false);
        assert!(body["in_effect"].is_boolean(), "{body}");
        assert!(body["message"].as_str().unwrap().contains(&id), "{body}");
        let stored = {
            let db = state.db.blocking_lock();
            conductor_core::workflow::get_workflow_run(&db, &id)
                .unwrap()
                .unwrap()
        };
        let pause = stored.pause.clone().expect("the request is stored");
        assert_eq!(pause.reason.as_deref(), Some("an upgrade"));

        // A second pause keeps the first, and an empty body is no reason.
        let (status, body) = rt.block_on(post_pause(state.clone(), uri, ""));
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["already_requested"], true);
        assert_eq!(body["reason"], "an upgrade");
    }

    #[test]
    fn pause_an_ended_run_is_409() {
        let (_db, state) = seeded_state();
        let id = seed_runs(&state, "w1", WorkflowRunStatus::Failed, 1, 0).remove(0);
        let rt = tokio::runtime::Runtime::new().unwrap();
        let (status, body) = rt.block_on(post_pause(
            state.clone(),
            format!("/api/workflows/runs/{id}/pause"),
            "{}",
        ));
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["code"], "run_not_pausable");
        let db = state.db.blocking_lock();
        let run = conductor_core::workflow::get_workflow_run(&db, &id)
            .unwrap()
            .unwrap();
        assert!(run.pause.is_none(), "nothing stored");
    }

    #[tokio::test]
    async fn pause_unknown_run_is_404() {
        // The route opens its own connection to the file, so the database is held to the end.
        let (_db, state) = empty_state();
        let (status, _) =
            post_pause(state, "/api/workflows/runs/nope/pause".to_string(), "{}").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    // --- POST /api/workflows/runs/{id}/dismiss (#4078) ---

    async fn post_dismiss(
        state: AppState,
        uri: String,
        peer: &str,
    ) -> (StatusCode, serde_json::Value) {
        let mut req = Request::builder()
            .method("POST")
            .uri(uri)
            .body(Body::empty())
            .unwrap();
        let peer: std::net::SocketAddr = peer.parse().unwrap();
        req.extensions_mut().insert(ConnectInfo(peer));
        let response = api_router().with_state(state).oneshot(req).await.unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, serde_json::from_slice(&bytes).unwrap_or_default())
    }

    fn stored_dismissed(state: &AppState, run_id: &str) -> bool {
        let db = state.db.blocking_lock();
        conductor_core::workflow::get_workflow_run(&db, run_id)
            .unwrap()
            .unwrap()
            .dismissed
    }

    fn dismiss_on(state: &AppState, id: &str) {
        let db = state.db.blocking_lock();
        conductor_core::workflow::dismiss_run(&db, id, true).unwrap();
    }

    #[test]
    fn dismiss_run_and_undo() {
        let (_db, state) = seeded_state();
        let id = seed_runs(&state, "w1", WorkflowRunStatus::Failed, 1, 0).remove(0);
        let uri = format!("/api/workflows/runs/{id}/dismiss");
        let rt = tokio::runtime::Runtime::new().unwrap();

        let (status, body) = rt.block_on(post_dismiss(state.clone(), uri.clone(), "127.0.0.1:0"));
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            body,
            serde_json::json!({"status": "dismissed", "run_id": id})
        );
        assert!(stored_dismissed(&state, &id));

        let (status, body) = rt.block_on(post_dismiss(
            state.clone(),
            format!("{uri}?undo=true"),
            "127.0.0.1:0",
        ));
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["status"], "undismissed");
        assert!(!stored_dismissed(&state, &id));
    }

    #[test]
    fn dismiss_running_run_is_409() {
        let (_db, state) = seeded_state();
        let id = seed_runs(&state, "w1", WorkflowRunStatus::Running, 1, 0).remove(0);
        let rt = tokio::runtime::Runtime::new().unwrap();
        let (status, body) = rt.block_on(post_dismiss(
            state.clone(),
            format!("/api/workflows/runs/{id}/dismiss"),
            "127.0.0.1:0",
        ));
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["code"], "run_not_dismissable");
        assert!(!stored_dismissed(&state, &id));
    }

    #[tokio::test]
    async fn dismiss_unknown_run_is_404() {
        let (status, _) = post_dismiss(
            empty_state().1,
            "/api/workflows/runs/nope/dismiss".to_string(),
            "127.0.0.1:0",
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[test]
    fn dismiss_rejects_non_loopback_request() {
        let (_db, state) = seeded_state();
        let id = seed_runs(&state, "w1", WorkflowRunStatus::Failed, 1, 0).remove(0);
        let rt = tokio::runtime::Runtime::new().unwrap();
        let (status, body) = rt.block_on(post_dismiss(
            state.clone(),
            format!("/api/workflows/runs/{id}/dismiss"),
            "192.168.1.100:0",
        ));
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(!stored_dismissed(&state, &id));
    }

    #[test]
    fn runs_exclude_dismissed_drops_only_dismissed_runs() {
        let (_db, state) = seeded_state();
        let ids = seed_runs(&state, "w1", WorkflowRunStatus::Failed, 2, 0);
        dismiss_on(&state, &ids[0]);
        let rt = tokio::runtime::Runtime::new().unwrap();
        let (status, body) = rt.block_on(get_response(
            "/api/workflows/runs?status=failed",
            state.clone(),
        ));
        assert_eq!(status, StatusCode::OK);
        let all = ids_of(&body);
        assert!(all.contains(&ids[0]) && all.contains(&ids[1]), "{all:?}");
        let (status, body) = rt.block_on(get_response(
            "/api/workflows/runs?status=failed&exclude_dismissed=true",
            state,
        ));
        assert_eq!(status, StatusCode::OK);
        assert_eq!(ids_of(&body), vec![ids[1].clone()]);
    }

    #[test]
    fn resume_dismissed_run_is_409() {
        let (_db, state) = seeded_state();
        let id = seed_runs(&state, "w1", WorkflowRunStatus::Failed, 1, 0).remove(0);
        dismiss_on(&state, &id);
        let req = Request::builder()
            .method("POST")
            .uri(format!("/api/workflows/runs/{id}/resume"))
            .header("content-type", "application/json")
            .body(Body::from("{}"))
            .unwrap();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let body: serde_json::Value = rt.block_on(async {
            let response = api_router().with_state(state).oneshot(req).await.unwrap();
            assert_eq!(response.status(), StatusCode::CONFLICT);
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            serde_json::from_slice(&bytes).unwrap()
        });
        assert_eq!(body["code"], "run_dismissed", "{body}");
        assert_error_contains(&body, &format!("conductor workflow dismiss {id} --undo"));
    }

    #[test]
    fn resume_refused_run_is_409_naming_the_reason() {
        let (_db, state) = seeded_state();
        let id = seed_runs(&state, "w1", WorkflowRunStatus::Stopped, 1, 0).remove(0);
        {
            let db = state.db.blocking_lock();
            db.execute(
                "UPDATE workflow_runs SET error = 'refused: QA merges release PRs' WHERE id = ?1",
                [&id],
            )
            .unwrap();
        }
        let req = Request::builder()
            .method("POST")
            .uri(format!("/api/workflows/runs/{id}/resume"))
            .header("content-type", "application/json")
            .body(Body::from("{}"))
            .unwrap();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let body: serde_json::Value = rt.block_on(async {
            let response = api_router().with_state(state).oneshot(req).await.unwrap();
            assert_eq!(response.status(), StatusCode::CONFLICT);
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            serde_json::from_slice(&bytes).unwrap()
        });
        assert_eq!(body["code"], "run_not_resumable", "{body}");
        assert_error_contains(&body, "refused on purpose: QA merges release PRs");
    }

    // --- gate loopback guard tests ---

    #[tokio::test]
    async fn approve_gate_rejects_non_loopback_request() {
        use axum::extract::ConnectInfo;
        use std::net::SocketAddr;

        let (_db, state) = empty_state();
        let app = api_router().with_state(state);
        let non_loopback: SocketAddr = "192.168.1.100:0".parse().unwrap();
        let mut req = Request::builder()
            .method("POST")
            .uri("/api/workflows/runs/any-run-id/gate/approve")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::json!({}).to_string()))
            .unwrap();
        req.extensions_mut().insert(ConnectInfo(non_loopback));

        let response = app.oneshot(req).await.unwrap();
        assert_eq!(
            response.status(),
            StatusCode::BAD_REQUEST,
            "non-loopback approve_gate must be rejected with 400"
        );
    }

    #[tokio::test]
    async fn reject_gate_rejects_non_loopback_request() {
        use axum::extract::ConnectInfo;
        use std::net::SocketAddr;

        let (_db, state) = empty_state();
        let app = api_router().with_state(state);
        let non_loopback: SocketAddr = "192.168.1.100:0".parse().unwrap();
        let mut req = Request::builder()
            .method("POST")
            .uri("/api/workflows/runs/any-run-id/gate/reject")
            .header("content-type", "application/json")
            .body(Body::empty())
            .unwrap();
        req.extensions_mut().insert(ConnectInfo(non_loopback));

        let response = app.oneshot(req).await.unwrap();
        assert_eq!(
            response.status(),
            StatusCode::BAD_REQUEST,
            "non-loopback reject_gate must be rejected with 400"
        );
    }

    // --- reject_gate body tests ---

    /// Reject the waiting gate `g1` from loopback; returns the response status and the
    /// step's `(status, gate_feedback)` afterwards.
    async fn reject_seeded_gate(
        content_type: Option<&str>,
        body: &str,
    ) -> (StatusCode, String, Option<String>) {
        let tmp = tempfile::tempdir().unwrap();
        let (_db, state) = empty_state();
        let run_id = seed_plan_gate(&state, tmp.path(), "PLAN.md").await;

        let mut builder = Request::builder()
            .method("POST")
            .uri(format!("/api/workflows/runs/{run_id}/gate/reject"));
        if let Some(ct) = content_type {
            builder = builder.header("content-type", ct);
        }
        let mut req = builder.body(Body::from(body.to_string())).unwrap();
        let loopback: std::net::SocketAddr = "127.0.0.1:0".parse().unwrap();
        req.extensions_mut().insert(ConnectInfo(loopback));
        let response = api_router()
            .with_state(state.clone())
            .oneshot(req)
            .await
            .unwrap();

        let db = state.db.lock().await;
        let (step_status, feedback) = db
            .query_row(
                "SELECT status, gate_feedback FROM workflow_run_steps WHERE id = 'g1'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        (response.status(), step_status, feedback)
    }

    #[tokio::test]
    async fn reject_gate_stores_feedback() {
        let (status, step_status, feedback) = reject_seeded_gate(
            Some("application/json"),
            r#"{"step_id":"g1","feedback":"split the PR"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(step_status, "failed");
        assert_eq!(feedback.as_deref(), Some("split the PR"));
    }

    #[tokio::test]
    async fn reject_gate_without_feedback_still_rejects() {
        for (content_type, body) in [
            (Some("application/json"), r#"{"step_id":"g1"}"#),
            (None, r#"{"step_id":"g1"}"#),
            (
                Some("application/json"),
                r#"{"step_id":"g1","feedback":null}"#,
            ),
        ] {
            let (status, step_status, feedback) = reject_seeded_gate(content_type, body).await;
            let case = format!("content type {content_type:?}, body {body:?}");
            assert_eq!(status, StatusCode::OK, "{case}");
            assert_eq!(step_status, "failed", "{case}");
            assert_eq!(feedback, None, "{case}");
        }
    }

    #[tokio::test]
    async fn reject_gate_without_a_step_id_leaves_the_gate_waiting() {
        for (content_type, body) in [
            (Some("application/json"), ""),
            (None, ""),
            (Some("application/json"), "null"),
            (Some("application/json"), r#"{"feedback":"no"}"#),
        ] {
            let (status, step_status, feedback) = reject_seeded_gate(content_type, body).await;
            let case = format!("content type {content_type:?}, body {body:?}");
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{case}");
            assert_eq!(step_status, "waiting", "{case}");
            assert_eq!(feedback, None, "{case}");
        }
    }

    #[tokio::test]
    async fn reject_gate_with_malformed_body_leaves_the_gate_waiting() {
        let (status, step_status, feedback) =
            reject_seeded_gate(Some("application/json"), r#"{"feedback":"#).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(step_status, "waiting");
        assert_eq!(feedback, None);
    }

    #[test]
    fn openapi_documents_the_required_reject_body() {
        use utoipa::OpenApi;

        let doc = serde_json::to_value(crate::openapi::ApiDoc::openapi()).unwrap();
        let body = &doc["paths"]["/api/workflows/runs/{id}/gate/reject"]["post"]["requestBody"];
        let schema = body["content"]["application/json"]["schema"].to_string();
        assert!(
            schema.contains("#/components/schemas/GateRejectRequest"),
            "unexpected request body: {body}"
        );
        assert_eq!(body["required"], true, "the body names the gate");
        for request in ["GateActionRequest", "GateRejectRequest"] {
            let schema = &doc["components"]["schemas"][request];
            assert!(schema["properties"]["feedback"].is_object(), "{schema}");
            assert_eq!(schema["required"], serde_json::json!(["step_id"]));
        }
    }
}

/// `GET /api/workflows/runs` reads each kind of data once for its page (#4495): the statements it
/// runs, and its answer against the assembly it had before, run by run.
#[cfg(test)]
mod list_page_tests {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Arc;

    use axum::body::Body;
    use axum::http::Request;
    use conductor_core::queue;
    use conductor_core::test_helpers as th;
    use conductor_core::worktree::WorktreeManager;
    use rusqlite::Connection;
    use tower::ServiceExt;

    use super::*;
    use crate::routes::api_router;
    use crate::test_helpers::seeded_state;

    /// The most statements the list may run, whatever the number of runs and queue items.
    const MAX_STATEMENTS: u64 = 50;

    /// The difference allowed in a field worked out from the current time, in milliseconds: the
    /// two answers compared are made a moment apart.
    const TIME_TOLERANCE_MS: f64 = 5_000.0;

    /// Every run status, for a list of all runs.
    fn all_statuses() -> String {
        use WorkflowRunStatus::*;
        [
            Pending,
            Running,
            Completed,
            Failed,
            Cancelled,
            Waiting,
            Stopped,
            NeedsResume,
            Cancelling,
        ]
        .map(|s| s.to_string())
        .join(",")
    }

    /// `minute` minutes into a day in the past, as runs store a time.
    fn at(minute: u32) -> String {
        format!("2026-12-20T{:02}:{:02}:00Z", 8 + minute / 60, minute % 60)
    }

    /// A run `id` of `workflow` with `status`, under `parent`, on `worktree` of `repo`, started at
    /// `minute`. A finished run ended ten minutes later.
    #[allow(clippy::too_many_arguments)]
    fn wf_run(
        conn: &Connection,
        id: &str,
        workflow: &str,
        status: &str,
        parent: Option<&str>,
        repo: Option<&str>,
        worktree: Option<&str>,
        minute: u32,
    ) {
        th::insert_test_wf_run(conn, id, workflow, status, None);
        let ended = ["completed", "failed", "cancelled", "stopped"]
            .contains(&status)
            .then(|| at(minute + 10));
        conn.execute(
            "UPDATE workflow_runs SET parent_workflow_run_id = ?2, repo_id = ?3, \
             worktree_id = ?4, started_at = ?5, ended_at = ?6 WHERE id = ?1",
            rusqlite::params![id, parent, repo, worktree, at(minute), ended],
        )
        .unwrap();
    }

    /// A step `id` of `run` with `role` and `status`, at `position`, started at `minute`.
    #[allow(clippy::too_many_arguments)]
    fn step(
        conn: &Connection,
        id: &str,
        run: &str,
        name: &str,
        role: &str,
        status: &str,
        position: i64,
        minute: u32,
    ) {
        th::insert_test_wf_step(
            conn,
            id,
            run,
            name,
            role,
            status,
            position,
            &at(minute),
            None,
            None,
        );
        if !["running", "waiting", "pending"].contains(&status) {
            conn.execute(
                "UPDATE workflow_run_steps SET ended_at = ?2 WHERE id = ?1",
                rusqlite::params![id, at(minute + 1)],
            )
            .unwrap();
        }
    }

    /// A gate step `id` of `gate_type` in `run`, waiting since `minute`.
    fn gate(conn: &Connection, id: &str, run: &str, gate_type: &str, position: i64, minute: u32) {
        step(conn, id, run, id, "gate", "waiting", position, minute);
        conn.execute(
            "UPDATE workflow_run_steps SET gate_type = ?2 WHERE id = ?1",
            [id, gate_type],
        )
        .unwrap();
    }

    /// The gate `id` answered by a person, its run still waiting.
    fn answer(conn: &Connection, id: &str, minute: u32) {
        conn.execute(
            "UPDATE workflow_run_steps SET status = 'completed', gate_approved_at = ?2, \
             gate_approved_by = 'someone', ended_at = ?2 WHERE id = ?1",
            rusqlite::params![id, at(minute)],
        )
        .unwrap();
    }

    fn set(conn: &Connection, sql: &str, id: &str) {
        conn.execute(sql, [id]).unwrap();
    }

    /// A queue item for ticket `label` in `state`, with its ticket run, `prepare-merge` run and
    /// merge run.
    fn item(
        conn: &Connection,
        label: &str,
        state: &str,
        run: Option<&str>,
        prepare: Option<&str>,
        merge: Option<&str>,
    ) -> String {
        let id = queue::insert_item(conn, "r1", label);
        let (run, prepare, merge) = (
            run.map(String::from),
            prepare.map(String::from),
            merge.map(String::from),
        );
        queue::edit_item(conn, &id, |item| {
            item.state = state.parse().unwrap();
            item.workflow_run_id = run.clone();
            item.prepare_run_id = prepare.clone();
            item.merge_run_id = merge.clone();
        })
        .unwrap();
        id
    }

    /// Runs and queue items in every state: two repos, an inactive worktree, child runs two
    /// levels deep (unless `children` is false), failed and stopped chains, a refused stop,
    /// person gates of several kinds (one without a start), an agent question, a paused tree, a
    /// run that waits for a place after an answered gate, queue items in each live state, full
    /// pools, history runs, a plan estimate, a dry run, a dismissed run, tickets and percentiles.
    fn seed_core(conn: &Connection, children: bool) {
        let now = chrono::Utc::now();
        let r1 = Some("r1");
        let w1 = Some("w1");
        th::insert_test_worktree(conn, "w2", "r1", "gone", "/tmp/ws/gone");
        set(
            conn,
            "UPDATE worktrees SET status = 'merged' WHERE id = ?1",
            "w2",
        );
        th::insert_test_repo(conn, "r2", "other-repo", "/tmp/other-repo");
        th::insert_test_worktree(conn, "w3", "r2", "feat-other", "/tmp/ws/feat-other");
        // A tree's work happens in its child when there are children, else in the run itself.
        let under = |parent: &str, child: &str, workflow: &str, status: &str, minute: u32| {
            if children {
                wf_run(conn, child, workflow, status, Some(parent), r1, w1, minute);
                child.to_string()
            } else {
                parent.to_string()
            }
        };

        // A running item whose agent step holds the one place of the agent pool.
        wf_run(conn, "qa", "ticket-to-pr", "running", None, r1, w1, 1);
        let qa = under("qa", "qa-c", "iterate-pr", "running", 2);
        let qa = under(qa.as_str(), "qa-cc", "review-pr", "running", 3);
        step(conn, "qa-s", &qa, "implement", "actor", "running", 0, 3);
        queue::give_step_a_place_in(conn, "agent", &qa, "implement", now);
        let item_a = item(conn, "11", "running", Some("qa"), None, None);

        // A gated item whose run waits at a person's gate.
        wf_run(conn, "qb", "ticket-to-pr", "waiting", None, r1, w1, 4);
        let qb = under("qb", "qb-c", "iterate-pr", "waiting", 5);
        gate(conn, "qb-g", &qb, "human_approval", 1, 5);
        item(conn, "12", "gated", Some("qb"), None, None);

        // A gated item answered at its gate, waiting for a place in the agent pool.
        wf_run(conn, "qc", "ticket-to-pr", "waiting", None, r1, w1, 6);
        let qc = under("qc", "qc-c", "iterate-pr", "waiting", 7);
        gate(conn, "qc-g", &qc, "human_approval", 1, 7);
        answer(conn, "qc-g", 8);
        queue::suspend_for_named_place(conn, &qc, "agent", "implement");
        if children {
            queue::inherit_wait(conn, "qc", &qc);
        }
        item(conn, "13", "gated", Some("qc"), None, None);

        // A merge held behind another that has the place in its base's merge pool.
        let merge_pool = queue::merge_pool_name("test-repo", "main");
        let ahead = item(conn, "14", "merging", Some("old-14"), None, None);
        queue::set_pr_number(conn, &ahead, 77).unwrap();
        queue::give_item_a_place_in(conn, &merge_pool, &ahead, "merge", now);
        wf_run(conn, "md", "verify-and-merge", "waiting", None, r1, w1, 9);
        gate(conn, "md-g", "md", "human_review", 1, 9);
        answer(conn, "md-g", 10);
        queue::suspend_for_named_place(conn, "md", &merge_pool, "merge");
        let held = item(conn, "15", "merging", Some("old-15"), None, Some("md"));
        queue::set_pr_number(conn, &held, 55).unwrap();

        // A preparing item, and a ready one.
        wf_run(conn, "qp", "prepare-merge", "running", None, r1, w1, 11);
        step(conn, "qp-s", "qp", "sync-base", "script", "running", 0, 11);
        item(conn, "16", "preparing", Some("old-16"), Some("qp"), None);
        item(conn, "17", "ready", None, None, None);

        // Outside the queue: a plan gate after the plan, on a ticket.
        wf_run(conn, "o1", "ticket-to-pr", "waiting", None, r1, w1, 12);
        step(
            conn,
            "o1-p",
            "o1",
            "show-plan-decisions",
            "script",
            "completed",
            0,
            12,
        );
        set(
            conn,
            r#"UPDATE workflow_run_steps SET structured_output = '{"plan_path":"/tmp/plan.md"}' WHERE id = ?1"#,
            "o1-p",
        );
        gate(conn, "o1-g", "o1", "human_review", 1, 13);
        let ticket = queue::get_item(conn, &item_a).unwrap().ticket_id;
        conn.execute(
            "UPDATE workflow_runs SET ticket_id = ?2 WHERE id = ?1",
            ["o1", ticket.as_str()],
        )
        .unwrap();
        // A merge gate after merge-gate asked for a sign-off, on the other repo.
        wf_run(
            conn,
            "o2",
            "verify-and-merge",
            "waiting",
            None,
            Some("r2"),
            Some("w3"),
            14,
        );
        step(
            conn,
            "o2-m",
            "o2",
            "merge-gate",
            "script",
            "completed",
            0,
            14,
        );
        set(
            conn,
            r#"UPDATE workflow_run_steps SET structured_output = '{"asked_sign_off":"true","shown_criteria":"[\"a\",\"b\"]"}' WHERE id = ?1"#,
            "o2-m",
        );
        gate(conn, "o2-g", "o2", "human_review", 1, 15);
        // A gate that has no start time.
        wf_run(conn, "o3", "ticket-to-pr", "waiting", None, r1, w1, 16);
        gate(conn, "o3-g", "o3", "human_approval", 0, 16);
        set(
            conn,
            "UPDATE workflow_run_steps SET started_at = NULL WHERE id = ?1",
            "o3-g",
        );
        // An agent that asked a question.
        wf_run(conn, "o4", "ticket-to-pr", "running", None, r1, w1, 17);
        let o4 = under("o4", "o4-c", "iterate-pr", "running", 18);
        th::insert_test_agent_run(conn, "a1", "w1");
        th::insert_test_wf_step(
            conn,
            "o4-s",
            &o4,
            "plan",
            "actor",
            "running",
            0,
            &at(18),
            Some("a1"),
            None,
        );
        conductor_core::agent::AgentManager::new(conn)
            .request_feedback("a1", "Which base?", None)
            .unwrap();
        // A paused tree, at a gate.
        wf_run(conn, "o5", "ticket-to-pr", "waiting", None, r1, w1, 19);
        gate(conn, "o5-g", "o5", "human_review", 0, 19);
        conn.execute(
            "UPDATE workflow_runs SET blocked_on = ?2 WHERE id = ?1",
            ["o5", &th::paused_by("o5", "someone", "o5-g", &at(19))],
        )
        .unwrap();
        // Started outside the queue, answered, waiting for a place.
        wf_run(conn, "o6", "ticket-to-pr", "waiting", None, r1, w1, 20);
        gate(conn, "o6-g", "o6", "human_approval", 0, 20);
        answer(conn, "o6-g", 21);
        queue::suspend_for_named_place(conn, "o6", "agent", "implement");
        conductor_core::workflow::set_run_place(
            conn,
            "o6",
            queue::assignments::Runs::Outside,
            None,
        )
        .unwrap();
        // Waiting at a PR gate.
        wf_run(conn, "o7", "iterate-pr", "waiting", None, r1, w1, 22);
        set(
            conn,
            r#"UPDATE workflow_runs SET blocked_on = '{"type":"pr_checks","gate_name":"ci"}' WHERE id = ?1"#,
            "o7",
        );
        // A failed run whose chain ends in a deliberate stop below it.
        wf_run(conn, "o8", "ticket-to-pr", "failed", None, r1, w1, 23);
        if children {
            wf_run(conn, "o8-c", "iterate-pr", "failed", Some("o8"), r1, w1, 24);
            th::insert_test_wf_step(
                conn,
                "o8-s",
                "o8",
                "workflow:iterate-pr",
                "workflow",
                "failed",
                0,
                &at(24),
                Some("o8-c"),
                Some("Sub-workflow 'iterate-pr' failed"),
            );
            th::insert_test_wf_step(
                conn,
                "o8-cs",
                "o8-c",
                "check",
                "script",
                "failed",
                0,
                &at(25),
                None,
                Some("exited 1\nconductor-stop: not merged: review is stale"),
            );
        } else {
            th::insert_test_wf_step(
                conn,
                "o8-s",
                "o8",
                "check",
                "script",
                "failed",
                0,
                &at(24),
                None,
                Some("exited 1\nconductor-stop: not merged: review is stale"),
            );
        }
        // Stopped: refused, with an error, and without one.
        wf_run(conn, "o9", "verify-and-merge", "stopped", None, r1, w1, 26);
        set(
            conn,
            "UPDATE workflow_runs SET error = 'refused: QA merges release PRs' WHERE id = ?1",
            "o9",
        );
        wf_run(conn, "o10", "verify-and-merge", "stopped", None, r1, w1, 27);
        th::insert_test_wf_step(
            conn,
            "o10-s",
            "o10",
            "check-pr-ready",
            "script",
            "stopped",
            0,
            &at(27),
            None,
            Some("not merged: stale"),
        );
        // Failed on the usage limit, resuming later.
        wf_run(conn, "o11", "ticket-to-pr", "failed", None, r1, w1, 28);
        set(
            conn,
            "UPDATE workflow_runs SET resume_after = '2026-12-20T13:00:00Z' WHERE id = ?1",
            "o11",
        );
        // History: completed runs with steps, one with percentiles.
        for (i, id) in ["h1", "h2", "h3"].into_iter().enumerate() {
            let minute = 30 + 15 * i as u32;
            wf_run(conn, id, "ticket-to-pr", "completed", None, r1, w1, minute);
            step(
                conn,
                &format!("{id}-p"),
                id,
                "plan",
                "actor",
                "completed",
                0,
                minute,
            );
            step(
                conn,
                &format!("{id}-i"),
                id,
                "implement",
                "actor",
                "completed",
                1,
                minute + 2,
            );
        }
        set(
            conn,
            "UPDATE workflow_runs SET cost_percentile = 95, duration_percentile = 40, \
             tree_cost_usd = 1.5, active_duration_ms = 60000, figures_ended_at = ended_at \
             WHERE id = ?1",
            "h2",
        );
        // Pending, cancelled, a dry run, a dismissed run.
        wf_run(conn, "o13", "ticket-to-pr", "pending", None, r1, w1, 80);
        wf_run(conn, "o14", "ticket-to-pr", "cancelled", None, r1, w1, 81);
        wf_run(conn, "o15", "ticket-to-pr", "running", None, r1, w1, 82);
        set(
            conn,
            "UPDATE workflow_runs SET dry_run = 1 WHERE id = ?1",
            "o15",
        );
        wf_run(conn, "o16", "ticket-to-pr", "completed", None, r1, w1, 83);
        set(
            conn,
            "UPDATE workflow_runs SET dismissed = 1 WHERE id = ?1",
            "o16",
        );
        // On the inactive worktree, and with a plan estimate on the other repo.
        wf_run(
            conn,
            "o17",
            "ticket-to-pr",
            "running",
            None,
            r1,
            Some("w2"),
            84,
        );
        step(conn, "o17-s", "o17", "implement", "actor", "running", 0, 84);
        wf_run(
            conn,
            "o18",
            "ticket-to-pr",
            "running",
            None,
            Some("r2"),
            Some("w3"),
            85,
        );
        step(conn, "o18-p", "o18", "plan", "actor", "completed", 0, 85);
        set(
            conn,
            r#"UPDATE workflow_run_steps SET structured_output = '{"estimated_minutes": 30}' WHERE id = ?1"#,
            "o18-p",
        );
        step(conn, "o18-i", "o18", "implement", "actor", "running", 1, 86);
    }

    /// `n` more runs, five kinds in turn, each no deeper than [`seed_core`]'s: running at a step,
    /// failed at a deliberate stop, waiting at a person's gate, stopped at a step, completed.
    fn seed_filler(conn: &Connection, n: usize) {
        let (r1, w1) = (Some("r1"), Some("w1"));
        for i in 0..n {
            let id = format!("f{i:03}");
            let minute = 100 + i as u32;
            let (status, kind) = match i % 5 {
                0 => ("running", "actor"),
                1 => ("failed", "script"),
                2 => ("waiting", "gate"),
                3 => ("stopped", "script"),
                _ => ("completed", "actor"),
            };
            wf_run(conn, &id, "fill-wf", status, None, r1, w1, minute);
            let step_id = format!("{id}-s");
            match status {
                "waiting" => gate(conn, &step_id, &id, "human_approval", 0, minute),
                "failed" | "stopped" => th::insert_test_wf_step(
                    conn,
                    &step_id,
                    &id,
                    "check",
                    kind,
                    status,
                    0,
                    &at(minute),
                    None,
                    Some("conductor-stop: not merged: check failing"),
                ),
                _ => step(conn, &step_id, &id, "work", kind, status, 0, minute),
            }
        }
    }

    /// A state with [`seed_core`] and `filler` more runs.
    fn state_with(children: bool, filler: usize) -> (th::TestDb, AppState) {
        let (db, state) = seeded_state();
        {
            let conn = state.db.blocking_lock();
            seed_core(&conn, children);
            seed_filler(&conn, filler);
        }
        (db, state)
    }

    /// The answer to `uri`, and the statements the request ran.
    fn get_counted(
        rt: &tokio::runtime::Runtime,
        uri: &str,
        state: &AppState,
    ) -> (serde_json::Value, u64) {
        let sink = Arc::new(AtomicU64::new(0));
        let app = api_router().with_state(state.clone());
        let request = Request::builder().uri(uri).body(Body::empty()).unwrap();
        let response = rt
            .block_on(crate::timings::Counted::new(
                app.oneshot(request),
                Arc::clone(&sink),
            ))
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{uri}");
        let bytes = rt
            .block_on(axum::body::to_bytes(response.into_body(), usize::MAX))
            .unwrap();
        let json = serde_json::from_slice(&bytes).unwrap();
        (json, sink.load(Ordering::Relaxed))
    }

    /// The answer to `uri` from the assembly the list had before #4495, run by run.
    fn reference(state: &AppState, uri: &str) -> serde_json::Value {
        let conn = state.db.blocking_lock();
        let config = state.config.blocking_read();
        let uri: axum::http::Uri = uri.parse().unwrap();
        let Query(params) = Query::<ListAllRunsQuery>::try_from_uri(&uri).unwrap();
        let runs = list_runs_page(&conn, &config, &params).unwrap();
        serde_json::to_value(reference_responses(&conn, &config, runs)).unwrap()
    }

    /// The list's assembly before #4495: the pools read for the steps, a wait read run by run,
    /// the slugs, plan estimates and histories each read on their own.
    fn reference_responses(
        db: &Connection,
        config: &conductor_core::config::Config,
        runs: Vec<ConductorWorkflowRun>,
    ) -> Vec<WorkflowRunResponse> {
        let run_ids: Vec<&str> = runs.iter().map(|r| r.id.as_str()).collect();
        let mut steps_by_run =
            conductor_core::workflow::get_active_steps_for_runs(db, &run_ids).unwrap();
        let step_pools = StepPools::now_if(db, !steps_by_run.is_empty()).unwrap();
        let keys = answer_keys(db, steps_by_run.values().flatten()).unwrap();
        let mut pooled_by_run: HashMap<String, Vec<ActiveStep>> = HashMap::new();
        for (run_id, steps) in &steps_by_run {
            pooled_by_run.insert(
                run_id.clone(),
                with_pools(db, &step_pools, &keys, steps.clone()).unwrap(),
            );
        }
        let repo_slug_map: HashMap<String, String> = RepoManager::new(db, config)
            .list()
            .unwrap()
            .into_iter()
            .map(|r| (r.id, r.slug))
            .collect();
        let wt_ids: Vec<&str> = runs
            .iter()
            .filter_map(|r| r.worktree_id.as_deref())
            .collect();
        let wt_slug_map: HashMap<String, String> = WorktreeManager::new(db, config)
            .get_by_ids(&wt_ids)
            .unwrap()
            .into_iter()
            .map(|wt| (wt.id, wt.slug))
            .collect();
        let is_active = |r: &&ConductorWorkflowRun| {
            matches!(
                r.status,
                WorkflowRunStatus::Running | WorkflowRunStatus::Pending
            )
        };
        let active_run_ids: Vec<&str> = runs
            .iter()
            .filter(is_active)
            .map(|r| r.id.as_str())
            .collect();
        let plan_estimates =
            conductor_core::workflow::get_plan_estimates_for_runs(db, &active_run_ids).unwrap();
        let keys: std::collections::HashSet<(Option<&str>, &str)> = runs
            .iter()
            .filter(is_active)
            .map(|r| (r.repo_id.as_deref(), r.workflow_name.as_str()))
            .collect();
        let histories: HashMap<conductor_core::workflow::HistoryKey, WorkflowHistory> = keys
            .into_iter()
            .map(|(repo, name)| {
                let history =
                    conductor_core::workflow::load_workflow_history(db, repo, name).unwrap();
                ((repo.map(str::to_owned), name.to_owned()), history)
            })
            .collect();
        let no_history = WorkflowHistory::default();
        let waits_by_run = conductor_core::workflow::load_run_waits_or_none(
            db,
            &active_run_ids,
            chrono::Utc::now(),
        );
        let mut all_active_run_steps =
            conductor_core::workflow::get_steps_for_runs(db, &active_run_ids).unwrap();
        runs.into_iter()
            .map(|run| {
                let active_steps = steps_by_run.remove(&run.id).unwrap_or_default();
                let repo_slug = run
                    .repo_id
                    .as_deref()
                    .and_then(|id| repo_slug_map.get(id))
                    .cloned();
                let worktree_slug = run
                    .worktree_id
                    .as_deref()
                    .and_then(|id| wt_slug_map.get(id))
                    .cloned();
                let current = active_steps
                    .iter()
                    .find(|s| matches!(s.status, WorkflowStepStatus::Running));
                let current_step = current.map(|s| s.position + 1);
                let current_step_name = current.map(|s| s.step_name.clone());
                let current_iteration = current.map(|s| s.iteration);
                let active_steps = pooled_by_run.remove(&run.id).unwrap_or_default();
                let def: Option<WorkflowDef> = run
                    .definition_snapshot
                    .as_deref()
                    .and_then(|snap| serde_json::from_str(snap).unwrap_or(None));
                let total_steps = def.as_ref().map(|d| d.total_nodes());
                let max_iterations = current_step_name
                    .as_deref()
                    .and_then(|name| def.as_ref().and_then(|d| d.max_iterations_for_step(name)))
                    .map(|v| v as i64);
                let active = is_active(&&run);
                let (duration, remaining, confidence, low, high, step_estimates) = if active {
                    let history = histories
                        .get(&(run.repo_id.clone(), run.workflow_name.clone()))
                        .unwrap_or(&no_history);
                    let run_steps = all_active_run_steps.remove(&run.id).unwrap_or_default();
                    let estimation::RunEstimate {
                        whole_run,
                        remaining,
                    } = history.estimate_run(
                        &run_steps,
                        plan_estimates.get(&run.id).copied(),
                        &run.started_at,
                        conductor_core::workflow::waits_of(&waits_by_run, &run.id),
                    );
                    let step_ests = history.step_estimates();
                    (
                        whole_run.map(|e| e.point_ms),
                        remaining.as_ref().map(|e| e.remaining_ms),
                        remaining.as_ref().map(|e| e.confidence),
                        remaining.as_ref().map(|e| e.low_remaining_ms),
                        remaining.as_ref().map(|e| e.high_remaining_ms),
                        (!step_ests.is_empty()).then(|| step_ests.clone()),
                    )
                } else {
                    (None, None, None, None, None, None)
                };
                let wait = queue::run_wait_for(db, &run);
                let person_request = person_of(&wait);
                WorkflowRunResponse {
                    run,
                    active_steps,
                    repo_slug,
                    worktree_slug,
                    total_steps,
                    current_step,
                    current_step_name,
                    current_iteration,
                    max_iterations,
                    estimated_duration_ms: duration,
                    estimated_remaining_ms: remaining,
                    estimate_confidence: confidence,
                    estimated_remaining_low_ms: low,
                    estimated_remaining_high_ms: high,
                    step_estimates,
                    person_request,
                    wait,
                }
            })
            .collect()
    }

    /// Whether the value at `path` is worked out from the current time.
    fn from_the_clock(path: &str) -> bool {
        path.contains("waits_so_far")
            || [
                "estimated_remaining_ms",
                "estimated_remaining_low_ms",
                "estimated_remaining_high_ms",
            ]
            .iter()
            .any(|key| path.ends_with(key))
    }

    /// `got` is `want`: every field, value and order, but for a value from the clock, which may
    /// be [`TIME_TOLERANCE_MS`] off.
    fn assert_same(got: &serde_json::Value, want: &serde_json::Value, path: &str) {
        use serde_json::Value;
        match (got, want) {
            (Value::Object(g), Value::Object(w)) => {
                let keys =
                    |m: &serde_json::Map<String, Value>| m.keys().cloned().collect::<Vec<_>>();
                assert_eq!(keys(g), keys(w), "{path}: fields");
                for (key, value) in g {
                    assert_same(value, &w[key], &format!("{path}.{key}"));
                }
            }
            (Value::Array(g), Value::Array(w)) => {
                assert_eq!(g.len(), w.len(), "{path}: length");
                for (i, (g, w)) in g.iter().zip(w).enumerate() {
                    assert_same(g, w, &format!("{path}[{i}]"));
                }
            }
            (Value::Number(g), Value::Number(w)) if from_the_clock(path) => {
                let (g, w) = (g.as_f64().unwrap(), w.as_f64().unwrap());
                assert!((g - w).abs() <= TIME_TOLERANCE_MS, "{path}: {g} vs {w}");
            }
            _ => assert_eq!(got, want, "{path}"),
        }
    }

    /// The ids of the runs in an answer.
    fn ids(body: &serde_json::Value) -> Vec<&str> {
        body.as_array()
            .unwrap()
            .iter()
            .map(|r| r["id"].as_str().unwrap())
            .collect()
    }

    /// The fixture's waits are all there: each kind the list tells apart shows on some run.
    #[test]
    fn the_fixture_has_runs_in_every_state() {
        let (_db, state) = state_with(true, 5);
        let rt = tokio::runtime::Runtime::new().unwrap();
        let uri = format!("/api/workflows/runs?status={}&limit=200", all_statuses());
        let (body, _) = get_counted(&rt, &uri, &state);
        let runs = body.as_array().unwrap();
        let wait_of = |id: &str| {
            let run = runs
                .iter()
                .find(|r| r["id"] == id)
                .unwrap_or_else(|| panic!("{id}"));
            run["wait"].clone()
        };
        for id in ["qb", "o1", "o2", "o3", "o4"] {
            assert!(wait_of(id)["person"].is_object(), "{id}: {}", wait_of(id));
        }
        for id in ["o5", "qc", "qc-c", "md", "o6", "o7", "o11"] {
            assert!(wait_of(id)["resource"].is_object(), "{id}: {}", wait_of(id));
        }
        let run = |id: &str| runs.iter().find(|r| r["id"] == id).unwrap().clone();
        assert!(run("o8")["stop_reason"].is_string());
        assert!(run("o9")["refused"].is_object());
        assert!(run("o10")["stop_reason"].is_string());
        assert!(run("qa-cc")["active_steps"][0]["pool"].is_string());
    }

    /// The list runs at most [`MAX_STATEMENTS`] statements, and the same number with 5 and with 50
    /// runs more on the page, by default and with every status.
    #[test]
    fn the_list_runs_the_same_few_statements_for_5_and_50_runs() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let all = format!("/api/workflows/runs?status={}&limit=200", all_statuses());
        for uri in ["/api/workflows/runs?limit=200", all.as_str()] {
            let mut counts = Vec::new();
            for filler in [5, 50] {
                let (_db, state) = state_with(true, filler);
                let (body, statements) = get_counted(&rt, uri, &state);
                let fillers = ids(&body).iter().filter(|id| id.starts_with('f')).count();
                assert!(
                    fillers >= filler * 2 / 5,
                    "{uri}: {fillers} filler runs listed"
                );
                assert!(
                    statements <= MAX_STATEMENTS,
                    "{uri} with {filler} runs more: {statements} statements"
                );
                counts.push(statements);
            }
            assert_eq!(counts[0], counts[1], "{uri}: 5 runs and 50 runs");
        }
    }

    /// The statements don't grow with the runs either on a page of only the five kinds of runs.
    #[test]
    fn a_page_of_5_runs_and_one_of_50_run_as_many_statements() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let all = format!("/api/workflows/runs?status={}&limit=200", all_statuses());
        let mut counts = Vec::new();
        for filler in [5, 50] {
            let (_db, state) = seeded_state();
            seed_filler(&state.db.blocking_lock(), filler);
            let (body, statements) = get_counted(&rt, &all, &state);
            assert_eq!(ids(&body).len(), filler);
            assert!(statements <= MAX_STATEMENTS, "{filler} runs: {statements}");
            counts.push(statements);
        }
        assert_eq!(counts[0], counts[1]);
    }

    /// Running runs under a run that holds a place in a pool, each with a running step in no
    /// pool of its own: the pool of each comes from its ancestor, and the ancestry of all of them
    /// is read once for the page, not once for each.
    #[test]
    fn runs_under_a_held_pool_run_as_many_statements_as_one() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let uri = "/api/workflows/runs?limit=200";
        let mut counts = Vec::new();
        for n in [2, 20] {
            let (_db, state) = state_with(true, 0);
            {
                let conn = state.db.blocking_lock();
                for i in 0..n {
                    let id = format!("h{i:03}");
                    let minute = 200 + i as u32;
                    wf_run(
                        &conn,
                        &id,
                        "held-wf",
                        "running",
                        Some("qa-cc"),
                        Some("r1"),
                        Some("w1"),
                        minute,
                    );
                    step(
                        &conn,
                        &format!("{id}-s"),
                        &id,
                        "work",
                        "actor",
                        "running",
                        0,
                        minute,
                    );
                }
            }
            let (body, statements) = get_counted(&rt, uri, &state);
            let listed = ids(&body).iter().filter(|id| id.starts_with('h')).count();
            assert_eq!(listed, n, "{uri}");
            assert!(statements <= MAX_STATEMENTS, "{n} runs: {statements}");
            counts.push(statements);
        }
        assert_eq!(counts[0], counts[1], "2 runs and 20 runs");
    }

    /// The answer, compared to the assembly from before for `uris`.
    fn assert_same_answers(state: &AppState, uris: &[String]) {
        let rt = tokio::runtime::Runtime::new().unwrap();
        for uri in uris {
            let (got, _) = get_counted(&rt, uri, state);
            let want = reference(state, uri);
            assert_same(&got, &want, uri);
        }
    }

    /// With runs and queue items in every state, the answer is the same as before (#4495).
    #[test]
    fn the_answer_is_the_same_as_before() {
        let (_db, state) = state_with(true, 5);
        let uris = [
            "/api/workflows/runs".to_string(),
            format!("/api/workflows/runs?status={}&limit=200", all_statuses()),
        ];
        assert_same_answers(&state, &uris);
    }

    /// The same with each filter, with `limit` and `offset`, and without child runs.
    #[test]
    fn the_answer_is_the_same_as_before_with_each_filter() {
        let (_db, state) = state_with(true, 5);
        let all = all_statuses();
        let mut uris: Vec<String> = all
            .split(',')
            .map(|s| format!("/api/workflows/runs?status={s}"))
            .collect();
        uris.extend(
            [
                "status=running,waiting",
                "repo=r1",
                "repo=test-repo",
                "repo=other-repo",
                "worktree=w1",
                "worktree=w2",
                "include_inactive=true",
                "include_inactive=false",
                "include_dry_run=true",
                "top_level_only=true",
                "ticket=11",
                "ticket=%2311",
                "min_percentile=90",
                "exclude_dismissed=true&status=completed",
                "limit=3",
                "limit=3&offset=2",
                "offset=4",
                "limit=5&offset=1000",
            ]
            .map(|q| format!("/api/workflows/runs?{q}")),
        );
        uris.extend(
            [
                "top_level_only=true&limit=4&offset=1",
                "include_inactive=true&include_dry_run=true&limit=200",
            ]
            .map(|q| format!("/api/workflows/runs?status={all}&{q}")),
        );
        assert_same_answers(&state, &uris);
    }

    /// Without child runs, the answer is the same as before.
    #[test]
    fn the_answer_is_the_same_as_before_without_child_runs() {
        let (_db, state) = state_with(false, 5);
        let all = all_statuses();
        let uris = [
            "/api/workflows/runs".to_string(),
            format!("/api/workflows/runs?status={all}&limit=200"),
            format!("/api/workflows/runs?status={all}&top_level_only=true"),
        ];
        assert_same_answers(&state, &uris);
    }
}
