use axum::extract::{Path, Query, State};
use axum::Json;
use serde::Deserialize;

use conductor_core::agent::{AgentManager, AgentRun, AgentRunStatus, FeedbackRequest};
use conductor_core::error::ConductorError;

use crate::error::ApiError;
use crate::events::ConductorEvent;
use crate::state::AppState;

// ── Agent runs ────────────────────────────────────────────────────────

#[derive(serde::Deserialize, utoipa::IntoParams)]
pub struct ListAllAgentRunsQuery {
    pub status: Option<String>,
}

/// List all agent runs globally, with optional `?status=` filter.
#[utoipa::path(
    get,
    path = "/api/agent/runs",
    params(ListAllAgentRunsQuery),
    responses(
        (status = 200, description = "List of all agent runs", body = Vec<AgentRun>),
    ),
    tag = "agents",
)]
pub async fn list_all_agent_runs(
    State(state): State<AppState>,
    Query(params): Query<ListAllAgentRunsQuery>,
) -> Result<Json<Vec<AgentRun>>, ApiError> {
    use std::str::FromStr;
    let status: Option<AgentRunStatus> = params
        .status
        .as_deref()
        .filter(|s| !s.is_empty())
        .map(|s| {
            AgentRunStatus::from_str(s).map_err(|e| ApiError::Core(ConductorError::InvalidInput(e)))
        })
        .transpose()?;

    let db = state.db.lock().await;
    let mgr = AgentManager::new(&db);
    let runs = mgr.list_agent_runs(None, None, status.as_ref(), 500, 0, false)?;
    Ok(Json(runs))
}

/// Get a single agent run by its ID (globally scoped, no worktree required).
#[utoipa::path(
    get,
    path = "/api/agent/runs/{id}",
    params(
        ("id" = String, Path, description = "Agent run ID"),
    ),
    responses(
        (status = 200, description = "Agent run", body = AgentRun),
        (status = 404, description = "Agent run not found"),
    ),
    tag = "agents",
)]
pub async fn get_agent_run_by_id(
    State(state): State<AppState>,
    Path(run_id): Path<String>,
) -> Result<Json<AgentRun>, ApiError> {
    let db = state.db.lock().await;
    let mgr = AgentManager::new(&db);
    let run = mgr.get_run(&run_id)?.ok_or_else(|| {
        ApiError::Core(ConductorError::Agent(format!(
            "agent run {run_id} not found"
        )))
    })?;
    Ok(Json(run))
}

// ── Feedback (human-in-the-loop) ──────────────────────────────────────

/// List all feedback requests for a given agent run ID (globally scoped).
#[utoipa::path(
    get,
    path = "/api/agent/runs/{id}/feedback",
    params(
        ("id" = String, Path, description = "Agent run ID"),
    ),
    responses(
        (status = 200, description = "List of feedback requests for the run", body = Vec<FeedbackRequest>),
    ),
    tag = "agents",
)]
pub async fn get_agent_run_feedback_by_run_id(
    State(state): State<AppState>,
    Path(run_id): Path<String>,
) -> Result<Json<Vec<FeedbackRequest>>, ApiError> {
    let db = state.db.lock().await;
    let mgr = AgentManager::new(&db);
    let feedback = mgr.list_feedback_for_run(&run_id)?;
    Ok(Json(feedback))
}

#[derive(Deserialize, utoipa::ToSchema)]
pub struct SubmitFeedbackBody {
    pub response: String,
}

/// Submit a response to a pending feedback request (resumes the agent).
#[utoipa::path(
    post,
    path = "/api/worktrees/{id}/agent/feedback/{feedback_id}/respond",
    params(
        ("id" = String, Path, description = "Worktree ID"),
        ("feedback_id" = String, Path, description = "Feedback request ID"),
    ),
    request_body(content = SubmitFeedbackBody, description = "Feedback response"),
    responses(
        (status = 200, description = "Updated feedback request", body = FeedbackRequest),
        (status = 404, description = "Feedback request not found"),
    ),
    tag = "agents",
)]
pub async fn submit_feedback(
    State(state): State<AppState>,
    Path((worktree_id, feedback_id)): Path<(String, String)>,
    Json(body): Json<SubmitFeedbackBody>,
) -> Result<Json<FeedbackRequest>, ApiError> {
    let db = state.db.lock().await;
    let mgr = AgentManager::new(&db);

    // Verify the feedback belongs to this worktree
    verify_feedback_ownership(&mgr, &feedback_id, &worktree_id)?;

    let feedback = mgr.submit_feedback(&feedback_id, &body.response)?;

    state.events.emit(ConductorEvent::FeedbackSubmitted {
        run_id: feedback.run_id.clone(),
        worktree_id: worktree_id.clone(),
        feedback_id: feedback.id.clone(),
    });

    Ok(Json(feedback))
}

/// Verify that a feedback request belongs to the given worktree (via its run).
fn verify_feedback_ownership(
    mgr: &AgentManager,
    feedback_id: &str,
    worktree_id: &str,
) -> Result<(), ApiError> {
    let fb = mgr.get_feedback(feedback_id)?.ok_or_else(|| {
        ApiError::Core(ConductorError::FeedbackNotFound {
            id: feedback_id.to_string(),
        })
    })?;
    let run = mgr.get_run(&fb.run_id)?.ok_or_else(|| {
        ApiError::Core(ConductorError::AgentRunNotFound {
            id: fb.run_id.clone(),
        })
    })?;
    if run.worktree_id.as_deref() != Some(worktree_id) {
        return Err(ApiError::Core(ConductorError::Agent(
            "feedback request does not belong to this worktree".into(),
        )));
    }
    Ok(())
}
