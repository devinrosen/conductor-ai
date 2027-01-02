use axum::extract::{ConnectInfo, Path, Query, State};
use axum::{Extension, Json};
use serde::Deserialize;

use conductor_core::queue::{ActionRecord, QueueActionKind};
use conductor_core::repo::RepoManager;
use conductor_core::server_keys::Access;
use conductor_core::worktree::{
    DeleteWorktree, WorktreeKey, WorktreeManager, WorktreeRemoval, WorktreeWithStatus,
};

use crate::error::{ApiError, ErrorResponse};
use crate::recorded::RequestCaller;
use crate::state::{on_database, AppState};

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
        (status = 400, description = "Malformed query string", body = ErrorResponse),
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

#[utoipa::path(
    get,
    path = "/api/worktrees/{id}/removal",
    params(("id" = String, Path, description = "The worktree's id")),
    responses(
        (status = 200, description = "What deleting the worktree would lose, and what uses it now", body = WorktreeRemoval),
        (status = 404, description = "No worktree has this id (`not_found`)", body = ErrorResponse),
        (status = 500, description = "Internal error", body = ErrorResponse),
    ),
    tag = "worktrees",
)]
/// Show what deleting a worktree would lose, and what is in the way.
///
/// It changes nothing. `uncommitted_files` counts the files `git status` shows (0 when the folder is gone).
/// `unpushed_commits` lists the commits that are on no remote and in no merged PR of the branch,
/// newest first, at most 20; `unpushed_commit_count` counts all of them. Each is `null` when git
/// couldn't say. `blockers` lists the runs in it that haven't ended (one at a gate or paused
/// included) and the queue items that aren't finished and have it: empty when it can be deleted.
/// It may ask GitHub for a merged PR of the branch.
pub async fn get_removal(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<WorktreeRemoval>, ApiError> {
    let config = state.config.read().await.clone();
    let removal = on_database(state.db_path.clone(), move |conn| {
        conductor_core::worktree::removal(conn, &config, WorktreeKey::Id(&id))
    })
    .await?;
    Ok(Json(removal))
}

#[derive(Debug, Default, Deserialize, utoipa::IntoParams, utoipa::ToSchema)]
pub struct DeleteWorktreeQuery {
    /// Delete it also when its uncommitted files and unpushed commits are lost with it: only
    /// once the person saw them in `GET /api/worktrees/{id}/removal` and agreed. Defaults to
    /// false.
    #[serde(default)]
    pub discard_work: bool,
}

#[utoipa::path(
    delete,
    path = "/api/worktrees/{id}",
    params(
        ("id" = String, Path, description = "The worktree's id"),
        DeleteWorktreeQuery,
    ),
    responses(
        (status = 200, description = "The worktree is deleted; its `status` is now `merged` or `abandoned`", body = WorktreeWithStatus),
        (status = 400, description = "A malformed query string; or, without a server key, not called from localhost", body = ErrorResponse),
        (status = 404, description = "No worktree has this id (`not_found`)", body = ErrorResponse),
        (status = 409, description = "Refused, and nothing was changed: `worktree_in_use` and `worktree_has_work`, with `removal`, or `worktree_already_removed`", body = ErrorResponse),
        (status = 500, description = "Internal error", body = ErrorResponse),
    ),
    tag = "worktrees",
    extensions(("x-localhost-only" = json!(true))),
)]
/// Delete a worktree's folder and local branch.
///
/// The branch on GitHub stays, and the record stays as `merged` or `abandoned`. Refused with a 409, which changes nothing: `worktree_in_use` while a run in it hasn't ended
/// (one at a gate or paused included) or a queue item that isn't finished has it, also with
/// `discard_work`; `worktree_has_work` when it has uncommitted files or commits that are on no
/// remote and in no merged PR of its branch, or git couldn't say, unless `discard_work` is true;
/// and `worktree_already_removed` for one that is `merged` or `abandoned` already. The first two
/// carry `removal`, as `GET /api/worktrees/{id}/removal` gives it. `worktrees_changed` follows a
/// delete.
///
/// Without a server key, only requests from localhost are accepted. With one, a key in use may
/// call it from any machine.
pub async fn delete_worktree(
    ConnectInfo(peer): ConnectInfo<std::net::SocketAddr>,
    access: Option<Extension<Access>>,
    State(state): State<AppState>,
    RequestCaller(caller): RequestCaller,
    Path(id): Path<String>,
    Query(query): Query<DeleteWorktreeQuery>,
) -> Result<Json<WorktreeWithStatus>, ApiError> {
    super::ensure_local_without_key(access.as_deref(), peer, "deleting a worktree")?;
    let config = state.config.read().await.clone();
    let before = state.before_worktree_delete.clone();
    let deleted = on_database(state.db_path.clone(), move |conn| {
        if let Some(hook) = before {
            hook();
        }
        let request = DeleteWorktree {
            discard_work: query.discard_work,
        };
        let wt = conductor_core::worktree::delete_worktree(
            conn,
            &config,
            WorktreeKey::Id(&id),
            request,
        )?;
        let record = ActionRecord {
            repo_id: Some(wt.repo_id.clone()),
            ..ActionRecord::default()
        }
        .with_detail(wt.slug.clone());
        crate::recorded::record_on(conn, &caller, QueueActionKind::WorktreeDelete, record);
        WorktreeManager::new(conn, &config).get_by_id_enriched(&wt.id)
    })
    .await?;
    // `worktrees_changed` comes from the database watcher, which sees a delete by any process.
    Ok(Json(deleted))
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
