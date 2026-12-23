//! The milestone queue: its status (#3817), the retry of a failed item (#3848), moving an
//! item before or after another (#4023), and pausing and resuming the queue (#4040). Adding and
//! removing items stay with the CLI and MCP.

use axum::body::Bytes;
use axum::extract::{ConnectInfo, Path, Query, State};
use axum::Json;
use conductor_core::error::{ConductorError, Result as CoreResult};
use conductor_core::queue::{self, runner, QueueReport, QueueStatus, RetryAction, RetryRequest};
use serde::{Deserialize, Serialize};

use crate::error::{ApiError, ErrorResponse};
use crate::state::AppState;

#[utoipa::path(
    get,
    path = "/api/queue",
    responses(
        (status = 200, description = "The queue runner's state and the unfinished items in queue order. Merged, closed and cancelled items are left out. `runner.pause` is the queue pause in force, null when the queue isn't paused; `in_flight` is true while an item is running, preparing or merging, a ticket check is running, or an approved or prepared one can still merge. Each item has a `stage` from a closed set and a `display` (`label`, `detail`, `tone`, `icon`): a client shows an item whose `state` it doesn't know by those, and matches a run to its item through `active_run_id` and `run_ids`. The `queue_changed` event on `/api/events` says when to fetch it again", body = QueueStatus),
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
    let status = tokio::task::spawn_blocking(move || queue_status(&db_path, &config)).await??;
    Ok(Json(status))
}

/// Which milestone to report on.
#[derive(Debug, Deserialize, utoipa::IntoParams)]
#[serde(deny_unknown_fields)]
#[into_params(parameter_in = Query)]
pub struct QueueReportQuery {
    /// The milestone, such as `0.42.0`: the tickets whose base is `release/<milestone>`.
    pub milestone: String,
    /// The repo's slug.
    pub repo: String,
}

#[utoipa::path(
    get,
    path = "/api/queue/report",
    params(QueueReportQuery),
    responses(
        (status = 200, description = "The report. `waits_ms.pool` is null, not 0, unless `pool_waits_recorded` is `all`", body = QueueReport),
        (status = 400, description = "`milestone` or `repo` is missing or the milestone is empty, or there is an unknown parameter",
            content((ErrorResponse = "application/json"), (String = "text/plain"))),
        (status = 404, description = "No repo has this slug, or the queue has no item and no run for the milestone", body = ErrorResponse),
        (status = 500, description = "Internal error", body = ErrorResponse),
    ),
    tag = "queue",
)]
/// Show how long a milestone took and where the time went.
///
/// How long its runs were going, working and waiting, the stretches with nothing running and why,
/// each ticket's times, and the chain of tickets that set the end. Read from the database alone.
/// Same as `conductor queue report --json`.
pub async fn get_queue_report(
    State(state): State<AppState>,
    Query(query): Query<QueueReportQuery>,
) -> Result<Json<QueueReport>, ApiError> {
    let config = state.config.read().await.clone();
    // Its own connection, as in `get_queue`.
    let db_path = state.db_path.clone();
    let report = tokio::task::spawn_blocking(move || -> Result<QueueReport, ApiError> {
        let conn = conductor_core::db::open_database(&db_path)?;
        let QueueReportQuery { milestone, repo } = &query;
        queue::milestone_report(&conn, &config, repo, milestone, chrono::Utc::now())?
            .ok_or_else(|| ApiError::NotFound(queue::nothing_to_report(repo, milestone)))
    })
    .await??;
    Ok(Json(report))
}

/// What a retry should do. Send an option of the item's `retry` in `/api/queue`.
#[derive(Debug, Default, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct QueueRetryRequest {
    /// Refused when it doesn't apply to the item any more. Without it, and without `from_step`,
    /// the retry does what `conductor queue retry` does: it runs the merge checks again for an
    /// item that failed in the merge, and starts any other ticket over. `close_as_fixed`, for an
    /// item whose run found it already fixed, closes its GitHub issue as completed with a link to
    /// the evidence and finishes the item (state `closed`); the items waiting on it become
    /// ready. `check_again`, for an item its check held as not ready (`check.state` `held`),
    /// checks the ticket again; it is the only action such an item takes, and also what it does
    /// without one. `fix_from_note`, for an item whose merge stopped at the `human_review` gate a
    /// person rejected with a note, runs the merge again and first has an agent make the change
    /// the note asks for; it is refused when the rejection has no note.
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
    /// `close_as_fixed` closed the ticket's GitHub issue. False for any other action, and for a
    /// ticket of another tracker, which a person closes there.
    pub issue_closed: bool,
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
        (status = 200, description = "The retry is recorded, and the queue runner picks it up; or, for `close_as_fixed`, the issue is closed and the item is `closed`. `message` says what happens, also when no runner is running", body = QueueRetryResponse),
        (status = 400, description = "Not called from localhost", body = ErrorResponse),
        (status = 404, description = "No queue item has this ID (`code` is `queue_item_not_found`)", body = ErrorResponse),
        (status = 409, description = "Refused, nothing changed, and `error` says why. `code` is `queue_item_not_failed` (the item is in another state), `queue_item_waiting` (it waits behind another item, which `error` names), `queue_item_needs_sign_off`, `queue_retry_unavailable` (the action or step doesn't apply, such as `close_as_fixed` for an item that wasn't found already fixed, or the run can't be resumed) or `queue_item_changed` (it changed during the retry: fetch the queue again; after `close_as_fixed` the issue may already be closed, which `error` says)", body = ErrorResponse),
        (status = 502, description = "`close_as_fixed` couldn't close the GitHub issue; nothing changed", body = ErrorResponse),
        (status = 422, description = "Malformed request body, an unknown field, or a `from_step` that doesn't fit the action; nothing changed", body = ErrorResponse),
        (status = 500, description = "Internal error", body = ErrorResponse),
    ),
    tag = "queue",
    extensions(("x-localhost-only" = json!(true))),
)]
/// Retry a failed item of the milestone queue, or close one its run found already fixed.
///
/// Only requests from localhost are accepted. `retry` of the item in `/api/queue` lists what a
/// retry can do. The request starts no run itself: the queue runner does. `close_as_fixed` closes
/// the GitHub issue before it records anything.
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

    // Its own connection, as in `get_queue`.
    let db_path = state.db_path.clone();
    let response = tokio::task::spawn_blocking(move || -> CoreResult<QueueRetryResponse> {
        let conn = conductor_core::db::open_database(&db_path)?;
        // Read first: once the retry is recorded, nothing may report it as failed.
        let runner_running = runner::runner_status(&conn)?.running;
        let outcome = queue::retry_item_by_id(&conn, &item_id, &request, &queue::GhIssueCloser)?;
        Ok(QueueRetryResponse {
            status: "retrying",
            message: outcome.message(runner_running),
            item_id: outcome.item.id,
            action: outcome.action,
            issue_closed: outcome.issue_closed,
            from_step: outcome.resume_from_step,
            unparked: outcome.unparked,
            runner_running,
        })
    })
    .await??;
    // No event: the queue watcher sends `queue_changed`.
    Ok(Json(response))
}

/// Where to move the item: give exactly one of `before`, `after`, `first` and `last`.
#[derive(Debug, Default, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct QueueMoveRequest {
    /// Put the item directly before this queue item (`id` in `/api/queue`).
    pub before: Option<String>,
    /// Put the item directly after this queue item (`id` in `/api/queue`).
    pub after: Option<String>,
    /// Put the item ahead of every item not yet started (`pending` or `ready`); running, gated,
    /// approved, preparing, prepared and merging items keep their places. `false` counts as
    /// absent.
    #[serde(default)]
    pub first: bool,
    /// Put the item behind every item. `false` counts as absent.
    #[serde(default)]
    pub last: bool,
}

#[utoipa::path(
    post,
    path = "/api/queue/{item_id}/move",
    params(
        ("item_id" = String, Path, description = "Queue item ID (`id` in `/api/queue`)"),
    ),
    request_body(
        content = QueueMoveRequest,
        content_type = "application/json",
        description = "`{\"before\": \"<item_id>\"}`, `{\"after\": \"<item_id>\"}`, `{\"first\": true}` or `{\"last\": true}`",
    ),
    responses(
        (status = 200, description = "The item moved; the new queue, as `GET /api/queue` returns it", body = QueueStatus),
        (status = 400, description = "Nothing moved: a malformed body, an unknown field, more or fewer than one of `before`, `after`, `first` and `last`, an anchor that isn't queued or is the item itself, or not called from localhost", body = ErrorResponse),
        (status = 404, description = "No queue item has this ID", body = ErrorResponse),
        (status = 500, description = "Internal error", body = ErrorResponse),
    ),
    tag = "queue",
    extensions(("x-localhost-only" = json!(true))),
)]
/// Move a milestone queue item before or after another, first or last, and renumber the queue.
///
/// `first` means ahead of every item not yet started, not ahead of the whole queue.
///
/// Only requests from localhost are accepted. Order matters only for items not yet started:
/// moving a running, gated, preparing or merging item changes nothing until it is retried, and the queue
/// runner's ready check still runs before any start. Same as `conductor queue move`.
pub async fn move_queue_item(
    ConnectInfo(peer): ConnectInfo<std::net::SocketAddr>,
    State(state): State<AppState>,
    Path(item_id): Path<String>,
    body: Bytes,
) -> Result<Json<QueueStatus>, ApiError> {
    super::ensure_loopback(peer, "queue move")?;
    let invalid = |e: serde_json::Error| {
        ApiError::Core(ConductorError::InvalidInput(format!(
            "invalid request body: {e}"
        )))
    };
    let req = serde_json::from_slice::<QueueMoveRequest>(&body).map_err(invalid)?;
    // Not `resolve_place`: it also takes ticket specs, and this route takes item IDs only.
    let place = queue::place_spec(
        req.before.as_deref(),
        req.after.as_deref(),
        req.first,
        req.last,
    )?
    .ok_or_else(|| ConductorError::InvalidInput(queue::NO_ANCHOR.into()))?
    .into_place(|id| Ok((id.to_string(), id.to_string())))?;

    let config = state.config.read().await.clone();
    // Its own connection, as in `get_queue`.
    let db_path = state.db_path.clone();
    let status = tokio::task::spawn_blocking(move || -> Result<QueueStatus, ApiError> {
        let conn = conductor_core::db::open_database(&db_path)?;
        if let Err(e) = queue::get_item(&conn, &item_id) {
            return Err(match e {
                // `get_item`'s error for an unknown id.
                ConductorError::InvalidInput(_) => {
                    ApiError::NotFound(format!("queue item {item_id} not found"))
                }
                other => other.into(),
            });
        }
        queue::move_items_to(&conn, &[item_id], &place)?;
        let entries = queue::snapshot(&conn, &config)?;
        Ok(QueueStatus::new(&entries, &runner::runner_status(&conn)?))
    })
    .await??;
    // No event: the queue watcher sends `queue_changed`.
    Ok(Json(status))
}

/// How to pause the queue. Every field may be left out, and so may the body.
#[derive(Debug, Default, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct QueuePauseRequest {
    /// Why the queue is paused, at most 200 characters.
    pub reason: Option<String>,
    /// End the pause by itself after this long: `30m`, `2h`, `1d` (at most 30 days). Without it
    /// the pause lasts until `POST /api/queue/resume`.
    #[serde(rename = "for")]
    pub for_: Option<String>,
    /// Still merge approved items while paused, so the queue drains. Without it they wait too.
    #[serde(default)]
    pub let_merges_finish: bool,
}

/// The queue as `GET /api/queue` returns it, on its own connection.
fn queue_status(
    db_path: &std::path::Path,
    config: &conductor_core::config::Config,
) -> CoreResult<QueueStatus> {
    let conn = conductor_core::db::open_database(db_path)?;
    let entries = queue::snapshot(&conn, config)?;
    Ok(QueueStatus::new(&entries, &runner::runner_status(&conn)?))
}

#[utoipa::path(
    post,
    path = "/api/queue/pause",
    request_body(
        content = Option<QueuePauseRequest>,
        content_type = "application/json",
        description = "The reason, the length and whether merges finish; the body may be left out",
    ),
    responses(
        (status = 200, description = "The queue is paused; the queue, as `GET /api/queue` returns it, with the pause in `runner.pause`", body = QueueStatus),
        (status = 400, description = "Nothing changed: a malformed body, an unknown field, a reason over 200 characters, a `for` that can't be read or is zero or over 30 days, or not called from localhost", body = ErrorResponse),
        (status = 500, description = "Internal error", body = ErrorResponse),
    ),
    tag = "queue",
    extensions(("x-localhost-only" = json!(true))),
)]
/// Pause the milestone queue without stopping its runner.
///
/// Only requests from localhost are accepted. Runs in flight keep going, and the queue runner
/// still records the ones that end, resumes runs after a usage limit or a dead engine and keeps
/// its claim, but starts no ticket run and no ticket check, and no merge unless
/// `let_merges_finish` is set. The pause is stored: it holds with no runner running and outlasts
/// a runner restart. Pausing a paused queue replaces the pause. Same as `conductor queue pause`.
pub async fn pause_queue(
    ConnectInfo(peer): ConnectInfo<std::net::SocketAddr>,
    State(state): State<AppState>,
    body: Bytes,
) -> Result<Json<QueueStatus>, ApiError> {
    super::ensure_loopback(peer, "queue pause")?;
    let invalid = |e: serde_json::Error| {
        ApiError::Core(ConductorError::InvalidInput(format!(
            "invalid request body: {e}"
        )))
    };
    // Not `Option<Json<_>>`: see `reject_gate`.
    let req = if body.trim_ascii().is_empty() {
        QueuePauseRequest::default()
    } else {
        serde_json::from_slice::<Option<QueuePauseRequest>>(&body)
            .map_err(invalid)?
            .unwrap_or_default()
    };
    let request = queue::PauseRequest {
        reason: req.reason,
        for_: req.for_,
        let_merges_finish: req.let_merges_finish,
    };

    let config = state.config.read().await.clone();
    // Its own connection, as in `get_queue`.
    let db_path = state.db_path.clone();
    let status = tokio::task::spawn_blocking(move || -> CoreResult<QueueStatus> {
        {
            let conn = conductor_core::db::open_database(&db_path)?;
            queue::pause_queue(&conn, &request, chrono::Utc::now())?;
        }
        queue_status(&db_path, &config)
    })
    .await??;
    // No event: the queue watcher sends `queue_changed` (the pause is part of the runner's state).
    Ok(Json(status))
}

#[utoipa::path(
    post,
    path = "/api/queue/resume",
    responses(
        (status = 200, description = "The queue isn't paused (also when it wasn't); the queue, as `GET /api/queue` returns it, with `runner.pause` null", body = QueueStatus),
        (status = 400, description = "Not called from localhost; nothing changed", body = ErrorResponse),
        (status = 500, description = "Internal error", body = ErrorResponse),
    ),
    tag = "queue",
    extensions(("x-localhost-only" = json!(true))),
)]
/// End the milestone queue's pause: the runner's next poll starts the next item.
///
/// Only requests from localhost are accepted. Same as `conductor queue resume`.
pub async fn resume_queue(
    ConnectInfo(peer): ConnectInfo<std::net::SocketAddr>,
    State(state): State<AppState>,
) -> Result<Json<QueueStatus>, ApiError> {
    super::ensure_loopback(peer, "queue resume")?;
    let config = state.config.read().await.clone();
    // Its own connection, as in `get_queue`.
    let db_path = state.db_path.clone();
    let status = tokio::task::spawn_blocking(move || -> CoreResult<QueueStatus> {
        {
            let conn = conductor_core::db::open_database(&db_path)?;
            queue::resume_queue(&conn, chrono::Utc::now())?;
        }
        queue_status(&db_path, &config)
    })
    .await??;
    // No event: the queue watcher sends `queue_changed`.
    Ok(Json(status))
}
