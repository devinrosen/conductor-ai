//! The milestone queue, read-only (#3817).

use axum::extract::State;
use axum::Json;
use conductor_core::error::Result as CoreResult;
use conductor_core::queue::{self, runner, QueueStatus};

use crate::error::{ApiError, ErrorResponse};
use crate::state::AppState;

#[utoipa::path(
    get,
    path = "/api/queue",
    responses(
        (status = 200, description = "The queue runner's state and the unfinished items in queue order. Merged and cancelled items are left out. The `queue_changed` event on `/api/events` says when to fetch it again", body = QueueStatus),
        (status = 500, description = "Internal error", body = ErrorResponse),
    ),
    tag = "queue",
)]
/// Show the milestone queue: the runner's state and the unfinished items.
///
/// The fields of `conductor queue status --json`, read from the database alone: a request never
/// asks GitHub and changes nothing. So `waiting_on[].reason` is always `not_merged`, and readiness
/// is what the queue runner or `conductor queue status` last stored.
pub async fn get_queue(State(state): State<AppState>) -> Result<Json<QueueStatus>, ApiError> {
    let config = state.config.read().await.clone();
    // Its own connection: the shared one can be locked by a background job that runs git or gh.
    let db_path = state.db_path.clone();
    let status = tokio::task::spawn_blocking(move || -> CoreResult<QueueStatus> {
        let conn = conductor_core::db::open_database(&db_path)?;
        let entries = queue::snapshot(&conn, &config)?;
        Ok(QueueStatus::new(
            &entries,
            &runner::runner_status(&conn, &config)?,
        ))
    })
    .await??;
    Ok(Json(status))
}
