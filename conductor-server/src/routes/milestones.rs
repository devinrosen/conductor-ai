//! The open milestones of every repo with their tickets and blockers (#4323), from the database.
//! [`crate::milestone_sync`] keeps it fresh.

use axum::extract::{Query, State};
use axum::Json;
use chrono::Utc;
use conductor_core::error::Result as CoreResult;
use conductor_core::milestones::{
    self, repos_to_sync, MilestoneList, MilestoneTicketDetail, SyncReason,
};
use serde::Deserialize;

use crate::error::{ApiError, ErrorResponse};
use crate::milestone_sync;
use crate::state::AppState;

#[utoipa::path(
    get,
    path = "/api/milestones",
    responses(
        (status = 200, description = "The stored open milestones of each repo", body = MilestoneList),
        (status = 500, description = "Internal error", body = ErrorResponse),
    ),
    tag = "milestones",
)]
/// List the open milestones of every repo, with their tickets and what blocks those.
///
/// The registered repos whose tickets come from GitHub, each with its open milestones, their
/// issues, open and closed, and the blockers of each. The answer is what is stored, at once: a
/// request never waits for GitHub. It starts a sync in the background for each repo whose data is
/// older than 5 minutes, or a minute after a failed sync, and the `milestones_changed` event on
/// `/api/events` says when to fetch the list again. A repo is also synced after the queue merged
/// one of its tickets. A sync that failed keeps the data from before and sets the repo's `error`.
///
/// Whether a ticket is queued or running is in `/api/queue`: join it by `ticket_id`. The blockers
/// are for display. What the queue waits for comes from the ticket sync, which can be older or
/// newer.
pub async fn list_milestones(
    State(state): State<AppState>,
) -> Result<Json<MilestoneList>, ApiError> {
    // Its own connection, as `GET /api/queue` does: the shared one can be locked by a
    // background job that runs git or gh.
    let db_path = state.db_path.clone();
    let (list, stale) =
        crate::timings::spawn_blocking(move || -> CoreResult<(MilestoneList, Vec<String>)> {
            let conn = conductor_core::db::open_database(&db_path)?;
            let list = milestones::list_milestones(&conn)?;
            Ok((list, repos_to_sync(&conn, SyncReason::Stale, Utc::now())?))
        })
        .await??;
    milestone_sync::start(&state, SyncReason::Stale, stale);
    Ok(Json(list))
}

/// Which ticket to show.
#[derive(Debug, Deserialize, utoipa::IntoParams)]
#[serde(deny_unknown_fields)]
#[into_params(parameter_in = Query)]
pub struct MilestoneTicketQuery {
    /// The repo's slug.
    pub repo: String,
    /// The issue's number.
    pub number: u64,
}

#[utoipa::path(
    get,
    path = "/api/milestones/ticket",
    params(MilestoneTicketQuery),
    responses(
        (status = 200, description = "The stored ticket", body = MilestoneTicketDetail),
        (status = 400, description = "`repo` or `number` is missing or malformed, or there is an unknown parameter", body = String, content_type = "text/plain"),
        (status = 404, description = "No repo has this slug, or no stored open milestone of it has the ticket", body = ErrorResponse),
        (status = 500, description = "Internal error", body = ErrorResponse),
    ),
    tag = "milestones",
)]
/// Show one ticket of an open milestone, with its body.
///
/// The same fields as in `/api/milestones`, with the repo, the milestone's title and the issue's
/// body. Read from the database alone: unlike the list, this starts no sync.
pub async fn get_milestone_ticket(
    State(state): State<AppState>,
    Query(query): Query<MilestoneTicketQuery>,
) -> Result<Json<MilestoneTicketDetail>, ApiError> {
    let db_path = state.db_path.clone();
    let ticket = crate::timings::spawn_blocking(move || -> CoreResult<MilestoneTicketDetail> {
        let conn = conductor_core::db::open_database(&db_path)?;
        milestones::milestone_ticket(&conn, &query.repo, query.number)
    })
    .await??;
    Ok(Json(ticket))
}
