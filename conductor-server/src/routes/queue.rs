//! The milestone queue's routes that aren't runkon's ([`crate::queue_routes`]): a milestone's report
//! (#4250), the trends over finished milestones (#4383), the recap of what happened since a time (#4004), and the changes that runkon has no option for: two retries of a failed item (#3848) and
//! the recheck of a ticket that hasn't started (#4303). And the watch mode (#3999): what an agent may
//! do with queue items on this machine, which only a person sets.

use std::sync::Arc;

use axum::extract::{Path, Query, Request, State};
use axum::middleware::{self, Next};
use axum::response::Response;
use axum::routing::{post, put};
use axum::{Extension, Json, Router};
use conductor_core::error::Result as CoreResult;
use conductor_core::queue::{
    self, runner, QueueRecap, QueueReport, QueueTrends, RecheckStatus, RetryAction, RetryRequest,
};
use conductor_core::server_keys::Access;
use serde::{Deserialize, Serialize};

use crate::auth::KeyCheck;
use crate::error::{ApiError, ErrorResponse};
use crate::error_shape::with_error_shape;
use crate::pools::WebAccess;
use crate::state::AppState;

/// The three retries, the recheck and the setting of the watch mode, which need a key in use once
/// the server has had one (`keys`), by the rule of the queue's other changes.
pub fn router(keys: Arc<KeyCheck>) -> Router<AppState> {
    let access = Arc::new(WebAccess::to_queue(keys));
    with_error_shape(retries().route_layer(middleware::from_fn_with_state(access, check)))
}

fn retries() -> Router<AppState> {
    Router::new()
        .route(
            "/api/queue/{item_id}/close-as-fixed",
            post(close_queue_item_as_fixed),
        )
        .route(
            "/api/queue/{item_id}/fix-from-note",
            post(fix_queue_item_from_note),
        )
        .route(
            "/api/queue/{item_id}/use-finished-run",
            post(use_queue_item_finished_run),
        )
        .route("/api/queue/{item_id}/recheck", post(recheck_queue_item))
        .route("/api/queue/watch-mode", put(put_watch_mode))
}

/// Middleware: refuse a request that may not change the queue. `POST /api/tickets/sync` has the
/// same rule.
pub(crate) async fn check(
    State(access): State<Arc<WebAccess>>,
    request: Request,
    next: Next,
) -> Response {
    match access.check(request.headers(), request.extensions(), false) {
        Ok(_) => next.run(request).await,
        Err(refusal) => access.refusal_response(refusal),
    }
}

/// Which milestone to report on.
#[derive(Debug, Deserialize, utoipa::IntoParams)]
#[serde(deny_unknown_fields)]
#[into_params(parameter_in = Query)]
pub struct QueueReportQuery {
    /// The milestone, such as `1.2.0`: the tickets whose base is `release/<milestone>`.
    pub milestone: String,
    /// The repo's slug.
    pub repo: String,
}

#[utoipa::path(
    get,
    path = "/api/queue/milestone-report",
    params(QueueReportQuery),
    responses(
        (status = 200, description = "The report. `waits_ms.pool` is null, not 0, unless `pool_waits_recorded` is `all`", body = QueueReport),
        (status = 400, description = "`milestone` or `repo` is missing or the milestone is empty, or there is an unknown parameter", body = ErrorResponse),
        (status = 404, description = "No repo has this slug, or the queue has no item and no run for the milestone", body = ErrorResponse),
        (status = 500, description = "Internal error", body = ErrorResponse),
    ),
    tag = "queue",
)]
/// Show how long a milestone took and where the time went.
///
/// How long its runs were going, working and waiting, the stretches with nothing running and why,
/// each ticket's times, and the chain of tickets that set the end. Read from the database alone.
/// Same as `conductor queue milestone-report --json`.
pub async fn get_queue_milestone_report(
    State(state): State<AppState>,
    Query(query): Query<QueueReportQuery>,
) -> Result<Json<QueueReport>, ApiError> {
    let config = state.config.read().await.clone();
    // Its own connection: the shared one can be locked by a background job that runs git or gh.
    let db_path = state.db_path.clone();
    let report = crate::timings::spawn_blocking(move || -> Result<QueueReport, ApiError> {
        let conn = conductor_core::db::open_database(&db_path)?;
        let QueueReportQuery { milestone, repo } = &query;
        queue::milestone_report(&conn, &config, repo, milestone, chrono::Utc::now())?
            .ok_or_else(|| ApiError::NotFound(queue::nothing_to_report(repo, milestone)))
    })
    .await??;
    Ok(Json(report))
}

#[utoipa::path(
    get,
    path = "/api/queue/report",
    params(QueueReportQuery),
    responses(
        (status = 200, description = "The report, as `/api/queue/milestone-report` gives it", body = QueueReport),
        (status = 400, description = "`milestone` or `repo` is missing or the milestone is empty, or there is an unknown parameter", body = ErrorResponse),
        (status = 404, description = "No repo has this slug, or the queue has no item and no run for the milestone", body = ErrorResponse),
        (status = 500, description = "Internal error", body = ErrorResponse),
    ),
    tag = "queue",
)]
/// Show a milestone's report under its old path.
///
/// Deprecated: the route is now `/api/queue/milestone-report`, which gives the same answer.
pub async fn get_queue_report(
    state: State<AppState>,
    query: Query<QueueReportQuery>,
) -> Result<Json<QueueReport>, ApiError> {
    get_queue_milestone_report(state, query).await
}

/// Which repo's finished milestones to compare, and how many.
#[derive(Debug, Deserialize, utoipa::IntoParams)]
#[serde(deny_unknown_fields)]
#[into_params(parameter_in = Query)]
pub struct QueueTrendsQuery {
    /// The repo's slug. Without it, every registered repo that has a finished milestone.
    pub repo: Option<String>,
    /// The most milestones for each repo, newest last merge first: from 1 to 50, 6 when left out.
    #[param(minimum = 1, maximum = 50)]
    pub limit: Option<usize>,
}

#[utoipa::path(
    get,
    path = "/api/queue/trends",
    params(QueueTrendsQuery),
    responses(
        (status = 200, description = "Each repo's finished milestones, newest last merge first, with the totals over their merged tickets, and the steps that failed on their own in the last 30 days", body = QueueTrends),
        (status = 400, description = "`limit` isn't from 1 to 50, or there is an unknown parameter", body = ErrorResponse),
        (status = 404, description = "No repo has this slug", body = ErrorResponse),
        (status = 500, description = "Internal error", body = ErrorResponse),
    ),
    tag = "queue",
)]
/// Compare the finished milestones: cost, where each ticket's time went, steps and failures.
///
/// A finished milestone is a `release/<milestone>` base with a ticket the queue merged and no item
/// that is queued, running, merging or parked. For each one: `wall_ms`, `pool_waits_recorded` and
/// the chain as in `/api/queue/milestone-report`, and totals (not averages) over its merged
/// tickets of the cost, of each part of their time and of each step. For each merged ticket, its
/// cost, its top-level runs and its time by part.
///
/// The parts differ from the report's waits. The report counts a wait only while nothing else of
/// the milestone works; here each ticket counts its own time, so two tickets that wait at the same
/// time each count their wait. Each moment of a ticket counts once, for the first part that
/// applies: `agent`, `tests`, `ci`, `pool`, `person`, `other`. Usage-limit waits and the time a
/// failed run lay stopped aren't parts.
///
/// Read from the database; a finished milestone's figures are kept, and worked out again when it
/// gets a new item or run. There is no event of its own: ask again on `queue_changed`.
pub async fn get_queue_trends(
    State(state): State<AppState>,
    Query(query): Query<QueueTrendsQuery>,
) -> Result<Json<QueueTrends>, ApiError> {
    let config = state.config.read().await.clone();
    // Its own connection: the shared one can be locked by a background job that runs git or gh.
    let db_path = state.db_path.clone();
    let trends = crate::timings::spawn_blocking(move || -> Result<QueueTrends, ApiError> {
        let conn = conductor_core::db::open_database(&db_path)?;
        let limit = query.limit.unwrap_or(queue::trends::DEFAULT_LIMIT);
        Ok(queue::queue_trends(
            &conn,
            &config,
            query.repo.as_deref(),
            limit,
            chrono::Utc::now(),
        )?)
    })
    .await??;
    Ok(Json(trends))
}

/// The window and the repo of a recap.
#[derive(Debug, Deserialize, utoipa::IntoParams)]
#[serde(deny_unknown_fields)]
#[into_params(parameter_in = Query)]
pub struct QueueRecapQuery {
    /// Where the window starts: a duration back from now (`30m`, `12h`, `2d`) or an RFC 3339
    /// time. `12h` when left out.
    pub since: Option<String>,
    /// The repo's slug. Every repo when left out.
    pub repo: Option<String>,
}

#[utoipa::path(
    get,
    path = "/api/queue/recap",
    params(QueueRecapQuery),
    responses(
        (status = 200, description = "What happened in the window. `not_recorded` has the gate answers from before conductor recorded who answered", body = QueueRecap),
        (status = 400, description = "`since` isn't a duration or a time, or is in the future, or there is an unknown parameter", body = ErrorResponse),
        (status = 404, description = "No repo has this slug", body = ErrorResponse),
        (status = 500, description = "Internal error", body = ErrorResponse),
    ),
    tag = "queue",
)]
/// Show what happened in the queue since a time.
///
/// The items merged, with their costs; the items waiting for a person; what agents did, with
/// their notes; and the runner's starts, usage holds, failures fixed and items added. Read from
/// the database alone. Same as `conductor queue recap --json`.
pub async fn get_queue_recap(
    State(state): State<AppState>,
    Query(query): Query<QueueRecapQuery>,
) -> Result<Json<QueueRecap>, ApiError> {
    let config = state.config.read().await.clone();
    // Its own connection: the shared one can be locked by a background job that runs git or gh.
    let db_path = state.db_path.clone();
    let recap = crate::timings::spawn_blocking(move || -> Result<QueueRecap, ApiError> {
        let conn = conductor_core::db::open_database(&db_path)?;
        let now = chrono::Utc::now();
        let since = queue::parse_recap_since(query.since.as_deref(), now)?;
        Ok(queue::queue_recap(
            &conn,
            &config,
            since,
            query.repo.as_deref(),
            now,
        )?)
    })
    .await??;
    Ok(Json(recap))
}

/// What `close-as-fixed`, `fix-from-note` or `use-finished-run` did.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct QueueRetryResponse {
    /// Always `retrying`.
    pub status: &'static str,
    pub item_id: String,
    /// What the retry does: `close_as_fixed`, `fix_from_note` or `use_finished_run`.
    pub action: RetryAction,
    /// The ticket's GitHub issue was closed. False for `fix_from_note` and `use_finished_run`, and
    /// for a ticket of another tracker, which a person closes there.
    pub issue_closed: bool,
    /// `<repo>#<n>` of the items that waited behind this one and go back to pending.
    pub unparked: Vec<String>,
    /// Whether the queue runner is running. Without it the retry is recorded, but nothing starts.
    pub runner_running: bool,
    /// What happens now, in words for a person.
    pub message: String,
}

#[utoipa::path(
    post,
    path = "/api/queue/{item_id}/close-as-fixed",
    params(
        ("item_id" = String, Path, description = "Queue item ID (`id` in `/api/queue`)"),
    ),
    responses(
        (status = 200, description = "The issue is closed and the item is `closed`. `message` says what happens now", body = QueueRetryResponse),
        (status = 403, description = "The server has no token or key and the request isn't from localhost, or it is by a page of another origin or under a `Host` the server doesn't answer for", body = ErrorResponse),
        (status = 404, description = "No queue item has this ID (`code` is `queue_item_not_found`)", body = ErrorResponse),
        (status = 409, description = "Refused, nothing changed, and `error` says why. `code` is `queue_item_not_failed` (the item is in another state), `queue_item_waiting` (it waits behind another item, which `error` names), `queue_item_needs_sign_off`, `queue_retry_unavailable` (its run didn't find it already fixed) or `queue_item_changed` (it changed meanwhile: fetch the queue again; the issue may already be closed, which `error` says)", body = ErrorResponse),
        (status = 502, description = "The GitHub issue couldn't be closed; nothing changed", body = ErrorResponse),
        (status = 500, description = "Internal error", body = ErrorResponse),
    ),
    tag = "queue",
    extensions(("x-localhost-only" = json!(true))),
)]
/// Close an item whose run found its ticket already fixed, and the ticket's GitHub issue.
///
/// For an item whose `detail.retry` offers `close_as_fixed`. The issue is closed as completed first,
/// with a link to the evidence. Then the item is finished (state `closed`), and the items waiting on
/// it become ready. Takes no body. Same as `conductor queue retry --close-as-fixed`.
pub async fn close_queue_item_as_fixed(
    State(state): State<AppState>,
    access: Option<Extension<Access>>,
    Path(item_id): Path<String>,
) -> Result<Json<QueueRetryResponse>, ApiError> {
    let caller = crate::recorded::caller_of(access.as_deref());
    retry(state, item_id, RetryRequest::CloseAsFixed, caller).await
}

#[utoipa::path(
    post,
    path = "/api/queue/{item_id}/fix-from-note",
    params(
        ("item_id" = String, Path, description = "Queue item ID (`id` in `/api/queue`)"),
    ),
    responses(
        (status = 200, description = "The retry is recorded, and the queue runner picks it up. `message` says what happens, also when no runner is running", body = QueueRetryResponse),
        (status = 403, description = "The server has no token or key and the request isn't from localhost, or it is by a page of another origin or under a `Host` the server doesn't answer for", body = ErrorResponse),
        (status = 404, description = "No queue item has this ID (`code` is `queue_item_not_found`)", body = ErrorResponse),
        (status = 409, description = "Refused, nothing changed, and `error` says why. `code` is `queue_item_not_failed` (the item is in another state), `queue_item_waiting` (it waits behind another item, which `error` names), `queue_item_needs_sign_off`, `queue_retry_unavailable` (no person rejected its gate with a note) or `queue_item_changed` (it changed meanwhile: fetch the queue again)", body = ErrorResponse),
        (status = 500, description = "Internal error", body = ErrorResponse),
    ),
    tag = "queue",
    extensions(("x-localhost-only" = json!(true))),
)]
/// Fix a PR from the note a person rejected its gate with, then run its merge again.
///
/// For an item whose `detail.retry` offers `fix_from_note`: its merge stopped at the `human_review`
/// gate. The merge runs again and first has an agent make the change the note asks for. The queue
/// runner starts it. Takes no body. Same as `conductor queue retry --fix-from-note`.
pub async fn fix_queue_item_from_note(
    State(state): State<AppState>,
    access: Option<Extension<Access>>,
    Path(item_id): Path<String>,
) -> Result<Json<QueueRetryResponse>, ApiError> {
    let caller = crate::recorded::caller_of(access.as_deref());
    retry(state, item_id, RetryRequest::FixFromNote, caller).await
}

#[utoipa::path(
    post,
    path = "/api/queue/{item_id}/use-finished-run",
    params(
        ("item_id" = String, Path, description = "Queue item ID (`id` in `/api/queue`)"),
    ),
    responses(
        (status = 200, description = "The item is back to `running` on its completed run, and the queue runner reads the run's result. `message` says what happens, also when no runner is running", body = QueueRetryResponse),
        (status = 403, description = "The server has no token or key and the request isn't from localhost, or it is by a page of another origin or under a `Host` the server doesn't answer for", body = ErrorResponse),
        (status = 404, description = "No queue item has this ID (`code` is `queue_item_not_found`)", body = ErrorResponse),
        (status = 409, description = "Refused, nothing changed, and `error` says why. `code` is `queue_item_not_failed` (the item is in another state), `queue_item_waiting` (it waits behind another item, which `error` names), `queue_item_needs_sign_off`, `queue_retry_unavailable` (it wasn't parked in its ticket run, its run didn't complete after the park, or its PR wasn't open when the runner last looked) or `queue_item_changed` (it changed meanwhile: fetch the queue again)", body = ErrorResponse),
        (status = 500, description = "Internal error", body = ErrorResponse),
    ),
    tag = "queue",
    extensions(("x-localhost-only" = json!(true))),
)]
/// Take a parked item on from its own ticket run, which completed after the item was parked.
///
/// For an item whose `detail.retry` offers `use_finished_run`: it was parked in its ticket run, the
/// run completed later (for example after a resume outside the queue), and its PR is open. The item
/// goes back to `running` on that run, and the queue runner reads its result: with an approved or
/// accepted review it goes on to preparing the merge, with any other it is parked again. No new run
/// starts. Takes no body. Same as `conductor queue retry --use-finished-run`.
pub async fn use_queue_item_finished_run(
    State(state): State<AppState>,
    access: Option<Extension<Access>>,
    Path(item_id): Path<String>,
) -> Result<Json<QueueRetryResponse>, ApiError> {
    let caller = crate::recorded::caller_of(access.as_deref());
    retry(state, item_id, RetryRequest::UseFinishedRun, caller).await
}

async fn retry(
    state: AppState,
    item_id: String,
    request: RetryRequest,
    caller: queue::Caller,
) -> Result<Json<QueueRetryResponse>, ApiError> {
    let response = with_queue_conn(&state, move |conn, runner_running| {
        let outcome = queue::retry_item_by_id(
            conn,
            &item_id,
            &request,
            &queue::GhIssueCloser,
            caller,
        )?;
        Ok(QueueRetryResponse {
            status: "retrying",
            message: outcome.message(runner_running),
            item_id: outcome.item.id,
            action: outcome.action,
            issue_closed: outcome.issue_closed,
            unparked: outcome.unparked,
            runner_running,
        })
    })
    .await?;
    // No event: the queue watcher sends `queue_changed`.
    Ok(Json(response))
}

/// Run a queue change on its own connection, as in `get_queue_milestone_report`, with whether the runner is
/// running. The runner is read first: once the change is recorded, nothing may report it as failed.
async fn with_queue_conn<T: Send + 'static>(
    state: &AppState,
    f: impl FnOnce(&rusqlite::Connection, bool) -> CoreResult<T> + Send + 'static,
) -> Result<T, ApiError> {
    let db_path = state.db_path.clone();
    let out = crate::timings::spawn_blocking(move || -> CoreResult<T> {
        let conn = conductor_core::db::open_database(&db_path)?;
        let runner_running = runner::runner_status(&conn)?.running;
        f(&conn, runner_running)
    })
    .await??;
    Ok(out)
}

/// What `recheck` did.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct QueueRecheckResponse {
    /// `due` (the ticket is checked again), or that nothing changed: `already_due` or `checking`.
    pub status: RecheckStatus,
    pub item_id: String,
    /// Whether the queue runner is running. Without it the check is due, but doesn't start.
    pub runner_running: bool,
    /// What happens now, in words for a person.
    pub message: String,
}

#[utoipa::path(
    post,
    path = "/api/queue/{item_id}/recheck",
    params(
        ("item_id" = String, Path, description = "Queue item ID (`id` in `/api/queue`)"),
    ),
    responses(
        (status = 200, description = "The ticket's check is due, or it already was or is running, which `status` says. `message` says what happens now, also when no runner is running", body = QueueRecheckResponse),
        (status = 403, description = "The server has no token or key and the request isn't from localhost, or it is by a page of another origin or under a `Host` the server doesn't answer for", body = ErrorResponse),
        (status = 404, description = "No queue item has this ID (`code` is `queue_item_not_found`)", body = ErrorResponse),
        (status = 409, description = "Refused, nothing changed, and `error` says why. `code` is `queue_item_started` (it has started, or failed after it did), `queue_item_finished`, `queue_item_not_checked` (it was added without the check), `queue_check_off` (its repo has `queue_check = false`), `queue_check_skipped` (its ticket had a worktree or a PR already) or `queue_item_changed` (it changed meanwhile: fetch the queue again)", body = ErrorResponse),
        (status = 500, description = "Internal error", body = ErrorResponse),
    ),
    tag = "queue",
    extensions(("x-localhost-only" = json!(true))),
)]
/// Check a ticket that hasn't started again.
///
/// For an item whose ready check passed, held it as not ready, failed to run or was overridden. The
/// stored verdict is forgotten and the check is due at once. The ticket doesn't start before the
/// check ends, and keeps its place in the queue and its blockers. Takes no body. Same as `conductor
/// queue recheck`.
pub async fn recheck_queue_item(
    State(state): State<AppState>,
    access: Option<Extension<Access>>,
    Path(item_id): Path<String>,
) -> Result<Json<QueueRecheckResponse>, ApiError> {
    let config = state.config.read().await.clone();
    let caller = crate::recorded::caller_of(access.as_deref());
    let response = with_queue_conn(&state, move |conn, runner_running| {
        let outcome = queue::recheck_item_by_id(conn, &config, &item_id, caller)?;
        Ok(QueueRecheckResponse {
            status: outcome.status,
            message: outcome.message(runner_running),
            item_id: outcome.item.id,
            runner_running,
        })
    })
    .await?;
    // No event: the queue watcher sends `queue_changed`.
    Ok(Json(response))
}

/// The watch mode to set.
#[derive(Debug, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct WatchModeRequest {
    /// The mode: `off`, `day`, `night` or one of `[queue.watch_modes]` in config.toml. `off` ends
    /// any other.
    pub mode: String,
    /// How long it lasts: `10h`, `90m`, `2d`. Until it is changed when left out.
    #[serde(default, rename = "for")]
    pub duration: Option<String>,
}

#[utoipa::path(
    put,
    path = "/api/queue/watch-mode",
    request_body = WatchModeRequest,
    responses(
        (status = 200, description = "The mode is set and in force at once", body = queue::watch::WatchModeStatus),
        (status = 400, description = "An unknown mode, which `error` names with the modes there are, or a `for` that isn't a duration", body = ErrorResponse),
        (status = 403, description = "The server has no token or key and the request isn't from localhost, or it is by a page of another origin or under a `Host` the server doesn't answer for", body = ErrorResponse),
        (status = 422, description = "The body isn't a mode, or has an unknown field", body = ErrorResponse),
        (status = 500, description = "Internal error", body = ErrorResponse),
    ),
    tag = "queue",
    extensions(("x-localhost-only" = json!(true))),
)]
/// Set the watch mode.
///
/// A person's: the apps set it here. For `for` when given, else until it is changed; when the time
/// is up the mode is `off` again. Same as `conductor queue watch-mode <mode> --for <duration>`.
pub async fn put_watch_mode(
    State(state): State<AppState>,
    access: Option<Extension<Access>>,
    Json(request): Json<WatchModeRequest>,
) -> Result<Json<queue::watch::WatchModeStatus>, ApiError> {
    let person = crate::recorded::caller_of(access.as_deref());
    let modes = state.config.read().await.watch_modes();
    let mode = with_queue_conn(&state, move |conn, _| {
        let duration = request
            .duration
            .as_deref()
            .map(queue::watch::parse_for)
            .transpose()?;
        let now = chrono::Utc::now();
        let set =
            queue::watch::set_watch_mode(conn, &modes, &request.mode, duration, &person, now)?;
        let mut detail = request.mode.clone();
        if let Some(duration) = request.duration.as_deref() {
            detail.push_str(&format!(" for {duration}"));
        }
        let record = queue::ActionRecord::default().with_detail(detail);
        crate::recorded::record_on(conn, &person, queue::QueueActionKind::WatchMode, record);
        Ok(set)
    })
    .await?;
    // No event: the queue watcher sends `queue_changed` when the list it shows changes.
    Ok(Json(mode))
}
