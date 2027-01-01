//! What a person is asked to answer, across conductor (#3926): the wait model's person
//! requests, as `conductor needs-you --json` prints them.

use axum::extract::State;
use axum::Json;
use conductor_core::error::Result as CoreResult;
use conductor_core::needs_you::{needs_you, NeedsYou};

use crate::error::{ApiError, ErrorResponse};
use crate::state::AppState;

#[utoipa::path(
    get,
    path = "/api/needs-you",
    responses(
        (status = 200, description = "Every open person request, oldest `since` first, each with what it is about", body = NeedsYou),
        (status = 500, description = "Internal error", body = ErrorResponse),
    ),
    tag = "needs-you",
)]
/// List what a person is asked to answer, oldest first.
///
/// The same requests the wait model collects: gates on runs outside the queue that wait for a
/// person, queue items (an open gate, a failure, a sign-off, a ticket held as not ready or
/// already fixed), agent questions, Claude sessions' permission requests (kind `permission`, with
/// no actions: only the session answers one), and runs outside the queue that failed. Requests
/// with the same `since` keep that order.
///
/// A failed run outside the queue has the kind `failed` and a `run` subject. It is a top-level run
/// that failed, stopped or needs a resume and ended in the last 2 days. It isn't listed when a
/// newer top-level run exists in its worktree (whatever that run's status), when it was dismissed,
/// when a person rejected its gate, when it refused on purpose or waits for a usage reset, or when
/// it belongs to an open queue item or a base branch's device suites. Its action `dismiss` is
/// `POST /api/workflows/runs/{id}/dismiss`. `about.run_error` says why the run in `about.run_id`
/// failed, for every request.
///
/// Claimed requests are included, with `request.claim` set. Each `about` field is `null` when
/// the server doesn't know it. `handling` says whether an agent is handling the request, and
/// until when (#4473): `in_agent_hands`, `until`, `left_by_agent` and `reason`. A request in an
/// agent's hands stays in the list. The route reads the database only. The `queue_changed`,
/// `workflow_gate_waiting` and `feedback_requested` events on `/api/events` say when to fetch
/// it again.
pub async fn get_needs_you(State(state): State<AppState>) -> Result<Json<NeedsYou>, ApiError> {
    let config = state.config.read().await.clone();
    // Its own connection, as `GET /api/queue` does: the shared one can be locked by a
    // background job that runs git or gh.
    let db_path = state.db_path.clone();
    let report = crate::timings::spawn_blocking(move || -> CoreResult<NeedsYou> {
        let conn = conductor_core::db::open_database(&db_path)?;
        needs_you(&conn, &config)
    })
    .await??;
    Ok(Json(report))
}
