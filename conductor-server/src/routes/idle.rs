//! Whether conductor is idle now, and why (#4044): the idle spell the pollers keep, as the
//! `conductor.idle` hook event gives it.

use axum::extract::State;
use axum::Json;
use conductor_core::error::Result as CoreResult;
use conductor_core::idle::{read_idle, IdleStatus};

use crate::error::{ApiError, ErrorResponse};
use crate::state::AppState;

#[utoipa::path(
    get,
    path = "/api/idle",
    responses(
        (status = 200, description = "The idle spell conductor is in, or `{\"idle\": false}`", body = IdleStatus),
        (status = 500, description = "Internal error", body = ErrorResponse),
    ),
    tag = "idle",
)]
/// Say whether conductor is idle now, and why.
///
/// Conductor is idle when no workflow run does work (a run waiting at a gate or for a usage
/// reset does none) and no queue item starts one. Idle counts only once it has lasted
/// `[notifications] idle_after_secs` (default 180): before that, and while anything runs, the
/// answer is `{"idle": false}`. In a spell the answer has `since`, when it began, which stays the
/// same for as long as it lasts, also after a restart of the server: a client that knows the
/// spell already doesn't tell again. `reason`, `title`, `body`, `url` and `details` are the
/// `conductor.idle` hook event's. `reason` is the first of `needs_you`, `queue_done`,
/// `usage_limit`, `runner_stopped` and `nothing_to_do`, and can change inside a spell. The route
/// reads the database only. The `idle_changed` event on `/api/events` says when to fetch it
/// again, and a client fetches it after connecting.
pub async fn get_idle(State(state): State<AppState>) -> Result<Json<IdleStatus>, ApiError> {
    let config = state.config.read().await.clone();
    // Its own connection, as `GET /api/needs-you` does.
    let db_path = state.db_path.clone();
    let status = crate::timings::spawn_blocking(move || -> CoreResult<IdleStatus> {
        let conn = conductor_core::db::open_database(&db_path)?;
        // The server's db-event loop keeps the spell, so no fallback to the live state.
        read_idle(&conn, &config, chrono::Utc::now(), false)
    })
    .await??;
    Ok(Json(status))
}
