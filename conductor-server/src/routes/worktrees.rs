use axum::extract::{Path, Query, State};
use axum::Json;
use serde::Deserialize;

use conductor_core::repo::RepoManager;
use conductor_core::worktree::{WorktreeManager, WorktreeWithStatus};

use crate::error::{ApiError, ErrorResponse};
use crate::state::AppState;

#[derive(Debug, Deserialize, utoipa::IntoParams, utoipa::ToSchema)]
pub struct WorktreeListQuery {
    /// When true, include merged/abandoned worktrees. Defaults to false (completed worktrees hidden).
    #[serde(default)]
    pub show_completed: bool,
}

/// List a repo's worktrees, without the merged and abandoned ones unless asked for.
#[utoipa::path(
    get,
    path = "/api/repos/{id}/worktrees",
    params(
        ("id" = String, Path, description = "Repo ID"),
        WorktreeListQuery,
    ),
    responses(
        (status = 200, description = "List of worktrees for repo", body = Vec<WorktreeWithStatus>),
        (status = 400, description = "Malformed query string, answered as plain text", body = String, content_type = "text/plain"),
        (status = 404, description = "Repo not found", body = ErrorResponse),
        (status = 500, description = "Internal error", body = ErrorResponse),
    ),
    tag = "worktrees",
)]
pub async fn list_worktrees(
    State(state): State<AppState>,
    Path(repo_id): Path<String>,
    Query(params): Query<WorktreeListQuery>,
) -> Result<Json<Vec<WorktreeWithStatus>>, ApiError> {
    let db = state.db.lock().await;
    let config = state.config.read().await;
    // Verify repo exists
    RepoManager::new(&db, &config).get_by_id(&repo_id)?;
    let mgr = WorktreeManager::new(&db, &config);
    let active_only = !params.show_completed;
    let worktrees = mgr.list_by_repo_id_enriched(&repo_id, active_only)?;
    Ok(Json(worktrees))
}

/// Get one worktree.
#[utoipa::path(
    get,
    path = "/api/worktrees/{id}",
    params(
        ("id" = String, Path, description = "Worktree ID"),
    ),
    responses(
        (status = 200, description = "Worktree detail", body = WorktreeWithStatus),
        (status = 404, description = "Worktree not found", body = ErrorResponse),
        (status = 500, description = "Internal error", body = ErrorResponse),
    ),
    tag = "worktrees",
)]
pub async fn get_worktree(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<WorktreeWithStatus>, ApiError> {
    let db = state.db.lock().await;
    let config = state.config.read().await;
    let mgr = WorktreeManager::new(&db, &config);
    let wt = mgr.get_by_id_enriched(&id)?;
    Ok(Json(wt))
}

#[cfg(test)]
mod tests {
    use super::*;

    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use tower::ServiceExt;

    use crate::routes::api_router;
    use crate::test_helpers::seeded_state;

    async fn send_get(uri: &str, state: AppState) -> (StatusCode, Vec<u8>) {
        let app = api_router().with_state(state);
        let response = app
            .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec();
        (status, body)
    }

    #[tokio::test]
    async fn get_worktree_returns_200_with_worktree() {
        let (_tmp, state) = seeded_state();
        let (status, body) = send_get("/api/worktrees/w1", state).await;
        assert_eq!(status, StatusCode::OK);
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["id"], "w1");
        assert_eq!(json["repo_id"], "r1");
        assert_eq!(json["slug"], "feat-test");
    }

    #[tokio::test]
    async fn get_worktree_returns_404_when_not_found() {
        let (_tmp, state) = seeded_state();
        let (status, _) = send_get("/api/worktrees/nonexistent", state).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }
}
