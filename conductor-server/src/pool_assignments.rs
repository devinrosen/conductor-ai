//! Which workflows use which pool (#4086): `GET`, `PUT` and `DELETE /api/pool-assignments`.
//!
//! The same callers may use them as the pool routes ([`crate::pools`]). The host and origin
//! checks are runkon-http's, in front of every route ([`crate::checks`]); [`check`] adds the pool
//! routes' own rule, [`crate::pools::may_call`]: a key in use once the server has had one, from
//! any machine, and on a server without a key a change only from this machine.

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{Query, Request, State};
use axum::http::Method;
use axum::middleware::{self, Next};
use axum::response::Response;
use axum::routing::get;
use axum::{Extension, Json, Router};
use conductor_core::config::Config;
use conductor_core::error::{ConductorError, Result as CoreResult};
use conductor_core::queue::assignments::{
    self, AssignRequest, Assigned, Assignment, RunsChoice, Unassigned,
};
use conductor_core::queue::{ActionRecord, QueueActionKind};
use conductor_core::server_keys::Access;
use rusqlite::Connection;
use serde::{Deserialize, Serialize};

use crate::auth::KeyCheck;
use crate::error::{ApiError, ErrorResponse};
use crate::error_shape::with_error_shape;
use crate::pools::WebAccess;
use crate::state::AppState;

/// The routes, which need a key in use once the server has had one (`keys`).
pub fn router(keys: Arc<KeyCheck>) -> Router<AppState> {
    let access = WebAccess::to_pools(keys);
    with_error_shape(routes().route_layer(middleware::from_fn_with_state(access, check)))
}

fn routes() -> Router<AppState> {
    Router::new().route(
        "/api/pool-assignments",
        get(list_assignments).put(assign).delete(unassign),
    )
}

// ---------------------------------------------------------------------------------------
// Who may call them
// ---------------------------------------------------------------------------------------

/// Middleware: refuse a request without a key in use (once the server has had one) and a change
/// from another machine, in this order.
async fn check(State(access): State<WebAccess>, request: Request, next: Next) -> Response {
    let reads = matches!(*request.method(), Method::GET | Method::HEAD);
    match access.check(request.headers(), request.extensions(), reads) {
        Ok(_) => next.run(request).await,
        Err(refusal) => access.refusal_response(refusal),
    }
}

// ---------------------------------------------------------------------------------------
// The routes
// ---------------------------------------------------------------------------------------

/// Every assignment in force.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct PoolAssignments {
    /// One per workflow, repo and kind of run: the live one, else the config's, else the
    /// built-in one. Of several that fit a run the most specific counts: a workflow in one repo,
    /// a workflow, `*` in one repo, `*`.
    pub assignments: Vec<Assignment>,
}

/// Run `work` on a connection of its own: the shared one can be locked by a background job that
/// runs git or gh.
async fn on_db<T: Send + 'static>(
    state: &AppState,
    work: impl FnOnce(&Connection, &Config) -> CoreResult<T> + Send + 'static,
) -> Result<Json<T>, ApiError> {
    let config = state.config.read().await.clone();
    let db_path = state.db_path.clone();
    let done = crate::timings::spawn_blocking(move || {
        let conn = conductor_core::db::open_database(&db_path)?;
        work(&conn, &config)
    })
    .await??;
    Ok(Json(done))
}

#[utoipa::path(
    get,
    path = "/api/pool-assignments",
    responses(
        (status = 200, description = "Which runs use which pool. The `pools_changed` event on `/api/events` says when to fetch it again", body = PoolAssignments),
        (status = 403, description = "The server doesn't answer for this `Host`", body = ErrorResponse),
        (status = 500, description = "Internal error", body = ErrorResponse),
    ),
    tag = "pools",
)]
/// List which workflows take their places in which pool.
///
/// Set live, by the config or built in. A run keeps the pool it started with, so a change counts
/// for the runs that start after it.
pub async fn list_assignments(
    State(state): State<AppState>,
) -> Result<Json<PoolAssignments>, ApiError> {
    on_db(&state, |conn, config| {
        let now = chrono::Utc::now();
        let assignments = assignments::list_assignments(conn, &config.queue, now)?;
        Ok(PoolAssignments { assignments })
    })
    .await
}

/// Which pool the runs of a workflow get.
#[derive(Debug, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct PoolAssignRequest {
    /// The workflow's name, or `*` for every workflow without an assignment of its own.
    pub workflow: String,
    /// The pool's `key` in `/api/pools`, a new name (with `capacity`), or `none`: the runs take
    /// no place. `none` is refused for the runs the queue starts.
    pub pool: String,
    /// Only for runs in this repo (its slug).
    pub repo: Option<String>,
    /// Which runs. Without it `outside`: those the queue doesn't start.
    pub runs: Option<RunsChoice>,
    /// How many places the pool gets. Needed for a pool that doesn't exist yet. On another it is
    /// `PUT /api/pools/{pool}/capacity`, with the same `for`.
    pub capacity: Option<u32>,
    /// Go back to the config's or the built-in assignment by itself after this long: `30m`, `2h`,
    /// `1d` (at most 30 days). Without it the assignment lasts until it is removed.
    #[serde(rename = "for")]
    pub for_: Option<String>,
}

#[utoipa::path(
    put,
    path = "/api/pool-assignments",
    request_body(content = PoolAssignRequest, content_type = "application/json"),
    responses(
        (status = 200, description = "What was set, the more specific assignments that still win, and `message`, all of it in words", body = Assigned),
        (status = 400, description = "Nothing changed: a malformed body, an unknown field, a pool without a size, a name that can't be a pool, `none` for runs of the queue, or a `for` that isn't a length", body = ErrorResponse),
        (status = 403, description = "Without a server key, not called from localhost; by a page of another origin, or under a `Host` the server doesn't answer for", body = ErrorResponse),
        (status = 404, description = "No repo has this slug", body = ErrorResponse),
        (status = 500, description = "Internal error", body = ErrorResponse),
    ),
    tag = "pools",
    extensions(("x-localhost-only" = json!(true))),
)]
/// Choose the pool in which a workflow's runs take their places.
///
/// For the runs that start from now on. Without a server key, only requests from localhost are
/// accepted. Same as `conductor queue pool assign`.
pub async fn assign(
    State(state): State<AppState>,
    access: Option<Extension<Access>>,
    body: Bytes,
) -> Result<Json<Assigned>, ApiError> {
    let caller = crate::recorded::caller_of(access.as_deref());
    let asked = serde_json::from_slice::<PoolAssignRequest>(&body).map_err(|e| {
        ApiError::Core(ConductorError::InvalidInput(format!(
            "invalid request body: {e}"
        )))
    })?;
    let request = AssignRequest {
        workflow: asked.workflow,
        pool: asked.pool,
        repo: asked.repo,
        runs: asked.runs,
        capacity: asked.capacity,
        for_: asked.for_,
    };
    let detail = assignment_detail(
        &request.workflow,
        Some(&request.pool),
        request.repo.as_deref(),
    );
    // No event from here on either: the assignment watcher sends `pools_changed`.
    on_db(&state, move |conn, config| {
        let assigned = assignments::assign(conn, &config.queue, &request, chrono::Utc::now())?;
        let record = ActionRecord::default().with_detail(detail);
        crate::recorded::record_on(conn, &caller, QueueActionKind::PoolAssign, record);
        Ok(assigned)
    })
    .await
}

/// Which live assignment to remove.
#[derive(Debug, Deserialize, utoipa::IntoParams)]
#[serde(deny_unknown_fields)]
#[into_params(parameter_in = Query)]
pub struct PoolUnassignQuery {
    /// The workflow's name, or `*`.
    pub workflow: String,
    /// The assignment for this repo (its slug). Without it, the one for all repos.
    pub repo: Option<String>,
    /// For which runs. Without it, `all`.
    pub runs: Option<RunsChoice>,
}

#[utoipa::path(
    delete,
    path = "/api/pool-assignments",
    params(PoolUnassignQuery),
    responses(
        (status = 200, description = "What was removed (nothing, when no such assignment was set live), what those runs use now, and the assignments for single repos that stay", body = Unassigned),
        (status = 400, description = "Nothing changed: the query is malformed, or the workflow can't be one", body = ErrorResponse),
        (status = 403, description = "Without a server key, not called from localhost; by a page of another origin, or under a `Host` the server doesn't answer for", body = ErrorResponse),
        (status = 404, description = "No repo has this slug", body = ErrorResponse),
        (status = 500, description = "Internal error", body = ErrorResponse),
    ),
    tag = "pools",
    extensions(("x-localhost-only" = json!(true))),
)]
/// Remove a live assignment, so that the config's or the built-in one counts again.
///
/// Without a server key, only requests from localhost are accepted. Same as `conductor queue
/// pool unassign`.
pub async fn unassign(
    State(state): State<AppState>,
    access: Option<Extension<Access>>,
    Query(query): Query<PoolUnassignQuery>,
) -> Result<Json<Unassigned>, ApiError> {
    let caller = crate::recorded::caller_of(access.as_deref());
    on_db(&state, move |conn, config| {
        let repo = query.repo.as_deref();
        let now = chrono::Utc::now();
        let unassigned =
            assignments::unassign(conn, &config.queue, &query.workflow, repo, query.runs, now)?;
        let detail = assignment_detail(&query.workflow, None, repo);
        let record = ActionRecord::default().with_detail(detail);
        crate::recorded::record_on(conn, &caller, QueueActionKind::PoolUnassign, record);
        Ok(unassigned)
    })
    .await
}

/// What a recorded assignment's change was (#4536): the workflow, the pool it got, and the repo
/// when it was for one.
fn assignment_detail(workflow: &str, pool: Option<&str>, repo: Option<&str>) -> String {
    let mut detail = workflow.to_string();
    if let Some(pool) = pool {
        detail.push_str(&format!(" -> {pool}"));
    }
    if let Some(repo) = repo {
        detail.push_str(&format!(" in {repo}"));
    }
    detail
}
