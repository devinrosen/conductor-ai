//! The milestone queue under `/api/queue`: the reads (#4147) and the changes (#4148).
//!
//! The routes are runkon's ([`runkon_http::with_changes`]), as the pools' are ([`crate::pools`]):
//! runkon says how the queue and each item stand and makes the changes, conductor's own fields are
//! each item's `detail`, and what conductor refuses is the host's to say ([`SettledQueue`]). Beside
//! runkon's list go `runner_status` and `in_flight`, which `conductor queue status --json` has too,
//! and beside its answer to a retry goes `message`, the sentence the CLI prints (#4362).
//!
//! Two retries have a route of conductor's ([`crate::routes::queue`]), because runkon has no option
//! for them: closing an item as already fixed, which closes its issue too, and fixing the PR from a
//! gate's note.

use axum::body::{to_bytes, Body};
use axum::extract::{Query, Request, State};
use axum::http::{header, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use axum::{Json, Router};
use conductor_core::error::ConductorError;
use conductor_core::queue::ops::{QueueSummary, SettledQueue};
use conductor_core::queue::pools::PoolOps;
use conductor_core::queue::ItemFilter;
use runkon_http::{with_changes, HttpConfig, Ops};
use serde::Deserialize;
use tower::ServiceExt;

use crate::fallback::not_found;
use crate::pools::{WebAccess, LIST_LIMIT};
use crate::routes::queue;
use crate::state::AppState;

/// The list. `?items=all` also lists the finished items.
pub(crate) const LIST: &str = "/api/queue";
/// One item, open or finished. runkon's own routes of this length (`/api/queue/move`, `/remove` and
/// `/pause`) are reached through it too. `/api/queue/report` is another route, which wins over it.
pub(crate) const ITEM: &str = "/api/queue/{item_id}";
/// A change of one item, or of the runner (`/api/queue/runner/stop`). Conductor's two routes of
/// this length win over it.
const CHANGE: &str = "/api/queue/{item_id}/{change}";

/// What a request is answered with, beside the queue.
#[derive(Clone)]
struct Parts {
    pools: PoolOps,
    config: HttpConfig,
    access: WebAccess,
}

/// The routes, which need `token` when there is one. Without one, only this machine may change the
/// queue. `pools` are the ones [`crate::pools::router`] serves; runkon's routes are made with them,
/// but only the queue's are reachable here.
pub fn router(pools: PoolOps, config: HttpConfig, token: Option<&str>) -> Router<AppState> {
    let parts = Parts {
        pools,
        config,
        access: WebAccess::to_queue(token),
    };
    let forward = move |State(state): State<AppState>, request: Request| {
        forward(parts.clone(), state, request)
    };
    Router::new()
        .route(LIST, any(forward.clone()))
        .route(ITEM, any(forward.clone()))
        .route(CHANGE, any(forward))
        .merge(queue::router(token))
}

/// The query of the list, read as runkon reads it.
#[derive(Deserialize)]
struct ListQuery {
    #[serde(default)]
    items: ItemFilter,
}

/// Answer `request` with runkon's route for it, over a queue opened for this request.
async fn forward(parts: Parts, state: AppState, request: Request) -> Response {
    // HEAD's answer has no body to add to. A change that was made is answered as runkon answers
    // it, a retry with a `message` too: a detail that couldn't be read is null then, and must not
    // report the change as failed.
    let reads = request.method() == Method::GET;
    let lists = reads && request.uri().path() == LIST;
    let filter = if lists {
        // runkon refuses a query it can't read.
        Query::<ListQuery>::try_from_uri(request.uri())
            .map(|Query(query)| query.items)
            .unwrap_or_default()
    } else {
        ItemFilter::All
    };
    let config = state.config.read().await.clone();
    let db_path = state.db_path;
    let opened = tokio::task::spawn_blocking(move || {
        // Its own connection: the shared one can be locked by a background job that runs git or
        // gh.
        let queue = SettledQueue::open(&db_path, config, filter)?;
        let ops = queue.ops()?;
        Ok::<_, ConductorError>((queue, ops))
    });
    let (queue, ops) = match opened.await {
        Ok(Ok(opened)) => opened,
        Ok(Err(e)) => return failed("opening the queue", e),
        Err(e) => return failed("opening the queue didn't finish", e),
    };

    let ops = Ops::from(parts.pools).with_queue(ops);
    let routes: Router = Router::new()
        .nest("/api", with_changes(ops, parts.config, parts.access))
        .fallback(not_found);
    let response = match routes.oneshot(request).await {
        Ok(response) => response,
        Err(never) => match never {},
    };
    if response.status() != StatusCode::OK {
        return response;
    }
    if !reads {
        return with_retry_message(response, queue).await;
    }
    // Also for one item: an answer made after a failed read has no details.
    let summary = match tokio::task::spawn_blocking(move || queue.summary()).await {
        Ok(Ok(summary)) => summary,
        Ok(Err(e)) => return failed("reading the queue", e),
        Err(e) => return failed("reading the queue didn't finish", e),
    };
    if lists {
        with_summary(response, summary).await
    } else {
        response
    }
}

/// runkon's list, with the fields of `summary` beside its own.
async fn with_summary(list: Response, summary: QueueSummary) -> Response {
    let (mut parts, body) = list.into_parts();
    let bytes = match to_bytes(body, LIST_LIMIT).await {
        Ok(bytes) => bytes,
        Err(e) => return failed("reading runkon's list", e),
    };
    let mut value: serde_json::Value = match serde_json::from_slice(&bytes) {
        Ok(value) => value,
        Err(e) => return failed("reading runkon's list", e),
    };
    let summary = match serde_json::to_value(summary) {
        Ok(serde_json::Value::Object(fields)) => fields,
        Ok(other) => return failed("adding the runner's state", other),
        Err(e) => return failed("adding the runner's state", e),
    };
    match value.as_object_mut() {
        Some(fields) => fields.extend(summary),
        None => return failed("reading runkon's list", "it isn't an object"),
    }
    match serde_json::to_vec(&value) {
        Ok(json) => {
            parts.headers.remove(header::CONTENT_LENGTH);
            Response::from_parts(parts, Body::from(json))
        }
        Err(e) => failed("writing the list", e),
    }
}

/// runkon's answer to a change, with a `message` for a person when the change was a retry.
///
/// The retry is stored already, so a failure here is only logged, and the answer goes out without
/// the message.
async fn with_retry_message(changed: Response, queue: SettledQueue) -> Response {
    if !queue.has_retried() {
        return changed;
    }
    let (mut parts, body) = changed.into_parts();
    // Without a limit: the body is in memory already, and there is no other answer to send.
    let bytes = match to_bytes(body, usize::MAX).await {
        Ok(bytes) => bytes,
        Err(e) => {
            tracing::warn!("/api/queue: reading runkon's answer to a retry: {e}");
            parts.headers.remove(header::CONTENT_LENGTH);
            return Response::from_parts(parts, Body::empty());
        }
    };
    match add_retry_message(&bytes, queue).await {
        Ok(json) => {
            parts.headers.remove(header::CONTENT_LENGTH);
            Response::from_parts(parts, Body::from(json))
        }
        Err(e) => {
            tracing::warn!("/api/queue: adding the message to a retry's answer: {e}");
            Response::from_parts(parts, Body::from(bytes))
        }
    }
}

/// The JSON object `answer`, with the `message` of the retry that `queue` made.
async fn add_retry_message(answer: &[u8], queue: SettledQueue) -> Result<Vec<u8>, String> {
    let mut answer: serde_json::Map<String, serde_json::Value> =
        serde_json::from_slice(answer).map_err(|e| e.to_string())?;
    let live = answer.get("runner_live") == Some(&true.into());
    let message = tokio::task::spawn_blocking(move || queue.retry_message(live))
        .await
        .map_err(|e| e.to_string())?;
    if let Some(message) = message {
        answer.insert("message".to_string(), message.into());
    }
    serde_json::to_vec(&answer).map_err(|e| e.to_string())
}

/// A queue that can't be shown: runkon's own answer to a failure, an `ErrorBody` whose code is
/// `failed`. What went wrong is logged.
fn failed(what: &str, e: impl std::fmt::Display) -> Response {
    tracing::warn!("/api/queue: {what}: {e}");
    let body = serde_json::json!({
        "code": "failed",
        "message": "something went wrong on the server; its log says what",
        "ids": [],
    });
    (StatusCode::INTERNAL_SERVER_ERROR, Json(body)).into_response()
}
