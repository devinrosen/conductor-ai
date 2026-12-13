use axum::extract::State;
use axum::Json;

use conductor_core::repo::{Repo, RepoManager};

use crate::error::ApiError;
use crate::state::AppState;

#[utoipa::path(
    get,
    path = "/api/repos",
    responses(
        (status = 200, description = "List of registered repos", body = Vec<Repo>),
    ),
    tag = "repos",
)]
pub async fn list_repos(State(state): State<AppState>) -> Result<Json<Vec<Repo>>, ApiError> {
    let db = state.db.lock().await;
    let config = state.config.read().await;
    let mgr = RepoManager::new(&db, &config);
    let repos = mgr.list()?;
    Ok(Json(repos))
}
