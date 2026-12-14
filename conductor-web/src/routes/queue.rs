//! The milestone queue: its status (#3817) and the retry of a failed item (#3848). Adding,
//! moving and removing items stay with the CLI and MCP.

use axum::body::Bytes;
use axum::extract::{ConnectInfo, Path, State};
use axum::Json;
use conductor_core::error::Result as CoreResult;
use conductor_core::queue::{self, runner, QueueStatus, RetryAction, RetryRequest};
use serde::{Deserialize, Serialize};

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

/// What a retry should do. Send an option of the item's `retry` in `/api/queue`.
#[derive(Debug, Default, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct QueueRetryRequest {
    /// Refused when it doesn't apply to the item any more. Without it, and without `from_step`,
    /// the retry does what `conductor queue retry` does: it runs the merge checks again for an
    /// item that failed in the merge, and starts any other ticket over.
    pub action: Option<RetryAction>,
    /// The step to resume the run from, only with the action `resume` (or alone, which means
    /// `resume`). Without it, `resume` takes the recommended step.
    pub from_step: Option<String>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct QueueRetryResponse {
    /// Always `retrying`.
    pub status: &'static str,
    pub item_id: String,
    /// What the retry does.
    pub action: RetryAction,
    /// The step the run resumes from; `null` unless `action` is `resume`.
    pub from_step: Option<String>,
    /// `<repo>#<n>` of the items that waited behind this one and go back to pending.
    pub unparked: Vec<String>,
    /// Whether the queue runner is running. Without it the retry is recorded, but nothing starts.
    pub runner_running: bool,
    /// What happens now, in words for a person.
    pub message: String,
}

#[utoipa::path(
    post,
    path = "/api/queue/{item_id}/retry",
    params(
        ("item_id" = String, Path, description = "Queue item ID (`id` in `/api/queue`)"),
    ),
    request_body(
        content = Option<QueueRetryRequest>,
        content_type = "application/json",
        description = "What the retry should do; the body may be left out",
    ),
    responses(
        (status = 200, description = "The retry is recorded, and the queue runner picks it up. `message` says what happens, also when no runner is running", body = QueueRetryResponse),
        (status = 400, description = "Not called from localhost", body = ErrorResponse),
        (status = 404, description = "No queue item has this ID (`code` is `queue_item_not_found`)", body = ErrorResponse),
        (status = 409, description = "Refused, nothing changed, and `error` says why. `code` is `queue_item_not_failed` (the item is in another state), `queue_item_waiting` (it waits behind another item, which `error` names), `queue_item_needs_sign_off`, `queue_retry_unavailable` (the action or step doesn't apply, or the run can't be resumed) or `queue_item_changed` (it changed during the retry: fetch the queue again)", body = ErrorResponse),
        (status = 422, description = "Malformed request body, an unknown field, or a `from_step` that doesn't fit the action; nothing changed", body = ErrorResponse),
        (status = 500, description = "Internal error", body = ErrorResponse),
    ),
    tag = "queue",
    extensions(("x-localhost-only" = json!(true))),
)]
/// Retry a failed item of the milestone queue.
///
/// Only requests from localhost are accepted. `retry` of the item in `/api/queue` lists what a
/// retry can do. The request starts no run itself: the queue runner does.
pub async fn retry_queue_item(
    ConnectInfo(peer): ConnectInfo<std::net::SocketAddr>,
    State(state): State<AppState>,
    Path(item_id): Path<String>,
    body: Bytes,
) -> Result<Json<QueueRetryResponse>, ApiError> {
    super::ensure_loopback(peer, "queue retry")?;
    let invalid = |e: String| ApiError::UnprocessableEntity(format!("invalid request body: {e}"));
    // Not `Option<Json<_>>`: see `reject_gate`.
    let req = if body.trim_ascii().is_empty() {
        QueueRetryRequest::default()
    } else {
        serde_json::from_slice::<Option<QueueRetryRequest>>(&body)
            .map_err(|e| invalid(e.to_string()))?
            .unwrap_or_default()
    };
    let request = RetryRequest::new(req.action, req.from_step).map_err(invalid)?;

    let config = state.config.read().await.clone();
    // Its own connection, as in `get_queue`.
    let db_path = state.db_path.clone();
    let response = tokio::task::spawn_blocking(move || -> CoreResult<QueueRetryResponse> {
        let conn = conductor_core::db::open_database(&db_path)?;
        // Read first: once the retry is recorded, nothing may report it as failed.
        let runner_running = runner::runner_status(&conn, &config)?.running;
        let outcome = queue::retry_item_by_id(&conn, &item_id, &request)?;
        Ok(QueueRetryResponse {
            status: "retrying",
            message: outcome.message(runner_running),
            item_id: outcome.item.id,
            action: outcome.action,
            from_step: outcome.resume_from_step,
            unparked: outcome.unparked,
            runner_running,
        })
    })
    .await??;
    // No event: the queue watcher sends `queue_changed`.
    Ok(Json(response))
}
