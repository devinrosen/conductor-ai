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
//! gate's note. So has the recheck of a ticket that hasn't started (#4303).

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
/// A change of one item, or of the runner (`/api/queue/runner/stop`). Conductor's three routes of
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
    // The pause's two options of conductor's (#3911) aren't in runkon's body, which refuses
    // unknown fields: they are taken out here, runkon answers the pause (and checks who may make
    // it), and the options are applied after.
    let (request, extras) = match take_pause_extras(request).await {
        Ok(taken) => taken,
        Err(response) => return *response,
    };
    let db_path_for_extras = state.db_path.clone();
    // The pause in force before runkon's route changes it, to put back if the options can't be
    // applied.
    let before_pause = match &extras {
        Some(_) => {
            let path = state.db_path.clone();
            match on_database(path, "reading the queue pause", |conn| {
                conductor_core::queue::read_pause(conn)
            })
            .await
            {
                Ok(pause) => pause,
                Err(response) => return *response,
            }
        }
        None => None,
    };
    let on_pause = request.uri().path() == PAUSE;
    let (pauses, resumes) = (
        on_pause && request.method() == Method::PUT,
        on_pause && request.method() == Method::DELETE,
    );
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
    if let Some(extras) = extras {
        return with_pause_extras(response, extras, before_pause, db_path_for_extras).await;
    }
    if pauses {
        return without_old_exceptions(response, db_path_for_extras).await;
    }
    if resumes {
        return with_own_pause_ended(response, db_path_for_extras).await;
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

/// The path of the pause.
const PAUSE: &str = "/api/queue/pause";

/// What `PUT /api/queue/pause` asks for beside runkon's own fields (#3911).
struct PauseExtras {
    in_flight: bool,
    except: Vec<String>,
    /// runkon's fields (`reason`, `until`, `allow`), for the pause conductor stores itself.
    wire: serde_json::Value,
}

/// A refused request, as runkon refuses one.
fn refusal(message: &str) -> Response {
    let body = serde_json::json!({"code": "invalid_request", "message": message, "ids": []});
    (StatusCode::BAD_REQUEST, Json(body)).into_response()
}

/// `request`, without the pause's `in_flight` and `except`, and those. A body that isn't a pause
/// with one of them goes on as it is, for runkon to answer. An option of the wrong type is a 400.
async fn take_pause_extras(
    request: Request,
) -> Result<(Request, Option<PauseExtras>), Box<Response>> {
    if request.method() != Method::PUT || request.uri().path() != PAUSE {
        return Ok((request, None));
    }
    let (head, body) = request.into_parts();
    let bytes = to_bytes(body, LIST_LIMIT)
        .await
        .map_err(|e| Box::new(failed("reading the pause", e)))?;
    let rebuilt = move |bytes: Vec<u8>| {
        let mut head = head;
        head.headers.remove(header::CONTENT_LENGTH);
        Request::from_parts(head, Body::from(bytes))
    };
    let Ok(serde_json::Value::Object(mut fields)) = serde_json::from_slice(&bytes) else {
        return Ok((rebuilt(bytes.to_vec()), None));
    };
    if !fields.contains_key("in_flight") && !fields.contains_key("except") {
        return Ok((rebuilt(bytes.to_vec()), None));
    }
    let in_flight = match fields.remove("in_flight") {
        None | Some(serde_json::Value::Null) => false,
        Some(serde_json::Value::Bool(b)) => b,
        Some(_) => return Err(Box::new(refusal("`in_flight` must be true or false"))),
    };
    let except = match fields.remove("except") {
        None | Some(serde_json::Value::Null) => Vec::new(),
        Some(value) => serde_json::from_value::<Vec<String>>(value).map_err(|_| {
            Box::new(refusal(
                "`except` must be a list of tickets, such as [\"12\"]",
            ))
        })?,
    };
    let wire = serde_json::Value::Object(fields);
    let json = serde_json::to_vec(&wire).map_err(|e| Box::new(failed("reading the pause", e)))?;
    Ok((
        rebuilt(json),
        Some(PauseExtras {
            in_flight,
            except,
            wire,
        }),
    ))
}

/// runkon's answer, read: its parts and its body.
async fn read_answer(
    answered: Response,
    what: &str,
) -> Result<(axum::http::response::Parts, axum::body::Bytes), Box<Response>> {
    let (parts, body) = answered.into_parts();
    // Without a limit: the body is in memory already.
    match to_bytes(body, usize::MAX).await {
        Ok(bytes) => Ok((parts, bytes)),
        Err(e) => Err(Box::new(failed(
            &format!("reading runkon's answer to {what}"),
            e,
        ))),
    }
}

/// `work` on a connection of its own to the database at `db_path`, off the async threads. A
/// refusal of conductor's is a 400, any other failure a 500 that `what` names in the log.
async fn on_database<T: Send + 'static>(
    db_path: std::path::PathBuf,
    what: &str,
    work: impl FnOnce(&rusqlite::Connection) -> conductor_core::error::Result<T> + Send + 'static,
) -> Result<T, Box<Response>> {
    let done = tokio::task::spawn_blocking(move || {
        let conn = conductor_core::db::open_database(&db_path)?;
        work(&conn)
    })
    .await;
    match done {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(ConductorError::InvalidInput(message))) => Err(Box::new(refusal(&message))),
        Ok(Err(e)) => Err(Box::new(failed(what, e))),
        Err(e) => Err(Box::new(failed(&format!("{what} didn't finish"), e))),
    }
}

/// runkon's answer `bytes`, with the fields `edit` changes.
fn with_answer_fields(
    parts: axum::http::response::Parts,
    bytes: &[u8],
    edit: impl FnOnce(&mut serde_json::Map<String, serde_json::Value>),
) -> Response {
    match with_fields(bytes, edit) {
        Ok(json) => rewritten(parts, json),
        Err(e) => unchanged(parts, bytes, e),
    }
}

/// runkon's answer to a pause, once `extras` are applied: the answer adds `paused_runs` (the runs
/// `in_flight` paused, each with the step that finishes first), `kept_runs` (those that had a pause
/// already) and `unknown_except`.
///
/// runkon has stored its pause already. When the rest can't be applied, runkon's pause is put back
/// as it was, so a failed request doesn't leave a blanket pause in force.
async fn with_pause_extras(
    answered: Response,
    extras: PauseExtras,
    before: Option<conductor_core::queue::QueuePause>,
    db_path: std::path::PathBuf,
) -> Response {
    let (parts, bytes) = match read_answer(answered, "a pause").await {
        Ok(read) => read,
        Err(response) => return *response,
    };
    let paused = on_database(db_path, "pausing the runs", move |conn| {
        let now = chrono::Utc::now();
        let request = conductor_core::queue::PauseRequest::from_wire(
            extras.wire,
            now,
            extras.in_flight,
            extras.except,
        )
        .ok_or_else(|| ConductorError::InvalidInput("the pause can't be read".into()))?;
        conductor_core::queue::pause_queue_reporting(conn, &request, now).inspect_err(|_| {
            if let Err(e) = conductor_core::queue::restore_pause(conn, before.as_ref(), now) {
                tracing::warn!("/api/queue: putting the earlier pause back: {e}");
            }
        })
    })
    .await;
    let paused = match paused {
        Ok(paused) => paused,
        Err(response) => return *response,
    };
    with_answer_fields(parts, &bytes, |answer| {
        answer.insert(
            "paused_runs".to_string(),
            serde_json::to_value(&paused.paused).unwrap_or_default(),
        );
        answer.insert(
            "kept_runs".to_string(),
            serde_json::to_value(&paused.kept).unwrap_or_default(),
        );
        answer.insert(
            "unknown_except".to_string(),
            serde_json::to_value(&paused.unknown_except).unwrap_or_default(),
        );
    })
}

/// runkon's answer to a pause of the whole queue, once the tickets an earlier pause left out are
/// forgotten.
async fn without_old_exceptions(answered: Response, db_path: std::path::PathBuf) -> Response {
    match on_database(db_path, "replacing the earlier pause", |conn| {
        conductor_core::queue::drop_pause_exceptions(conn)
    })
    .await
    {
        Ok(()) => answered,
        Err(response) => *response,
    }
}

/// runkon's answer to the end of the pause, once conductor's part has ended too (#3911), as
/// `conductor queue resume` ends it: the runs `in_flight` paused are resumed, and a pause with
/// `except`, which runkon doesn't know, is lifted. The answer adds `resumed_runs` (and
/// `failed_runs`, when a run couldn't be resumed), and `cleared` is such a pause when it was the
/// one in force. runkon answers first because it checks who may make the change.
async fn with_own_pause_ended(answered: Response, db_path: std::path::PathBuf) -> Response {
    let (parts, bytes) = match read_answer(answered, "a resume").await {
        Ok(read) => read,
        Err(response) => return *response,
    };
    let resumed = on_database(db_path, "resuming the queue", |conn| {
        let resumed = conductor_core::queue::resume_queue_reporting(conn, chrono::Utc::now())?;
        let cleared = resumed.pause.as_ref().and_then(|pause| {
            pause
                .to_wire()
                .inspect_err(|e| tracing::warn!("/api/queue: showing the cleared pause: {e}"))
                .ok()
        });
        Ok((resumed, cleared))
    })
    .await;
    let (resumed, cleared) = match resumed {
        Ok(done) => done,
        Err(response) => return *response,
    };
    with_answer_fields(parts, &bytes, |answer| {
        let cleared_by_runkon = answer.get("cleared").is_some_and(|c| !c.is_null());
        if let Some(cleared) = cleared.filter(|_| !cleared_by_runkon) {
            answer.insert("cleared".to_string(), cleared);
        }
        answer.insert(
            "resumed_runs".to_string(),
            serde_json::to_value(&resumed.resumed_runs).unwrap_or_default(),
        );
        if !resumed.failed_runs.is_empty() {
            answer.insert(
                "failed_runs".to_string(),
                serde_json::to_value(&resumed.failed_runs).unwrap_or_default(),
            );
        }
    })
}

/// runkon's list, with the fields of `summary` beside its own.
async fn with_summary(list: Response, summary: QueueSummary) -> Response {
    let (parts, body) = list.into_parts();
    let bytes = match to_bytes(body, LIST_LIMIT).await {
        Ok(bytes) => bytes,
        Err(e) => return failed("reading runkon's list", e),
    };
    let summary = match serde_json::to_value(summary) {
        Ok(serde_json::Value::Object(fields)) => fields,
        Ok(other) => return failed("adding the runner's state", other),
        Err(e) => return failed("adding the runner's state", e),
    };
    match with_fields(&bytes, |fields| fields.extend(summary)) {
        Ok(json) => rewritten(parts, json),
        Err(e) => failed("reading runkon's list", e),
    }
}

/// runkon's answer to a change, with a `message` for a person when the change was a retry.
///
/// A retry is stored already, so it is finished first ([`SettledQueue::finish_retry`]: the items
/// behind it are released, a verdict it checks again is forgotten), and a failure here is only
/// logged: the answer goes out without the message.
async fn with_retry_message(changed: Response, queue: SettledQueue) -> Response {
    let finishing = queue.clone();
    if let Err(e) = tokio::task::spawn_blocking(move || finishing.finish_retry()).await {
        tracing::warn!("/api/queue: finishing a retry didn't finish: {e}");
    }
    if !queue.has_retried() {
        return changed;
    }
    let (parts, body) = changed.into_parts();
    // Without a limit: the body is in memory already, and there is no other answer to send.
    let bytes = match to_bytes(body, usize::MAX).await {
        Ok(bytes) => bytes,
        Err(e) => {
            tracing::warn!("/api/queue: reading runkon's answer to a retry: {e}");
            return rewritten(parts, Vec::new());
        }
    };
    let original = bytes.clone();
    let added = tokio::task::spawn_blocking(move || {
        with_fields(&bytes, |answer| {
            let live = answer.get("runner_live") == Some(&true.into());
            if let Some(message) = queue.retry_message(live) {
                answer.insert("message".to_string(), message.into());
            }
        })
    })
    .await;
    match added {
        Ok(Ok(json)) => rewritten(parts, json),
        Ok(Err(e)) => unchanged(parts, &original, e),
        Err(e) => unchanged(parts, &original, e),
    }
}

/// The retry's answer as runkon made it; why the message wasn't added is logged.
fn unchanged(
    parts: axum::http::response::Parts,
    original: &[u8],
    e: impl std::fmt::Display,
) -> Response {
    tracing::warn!("/api/queue: adding the message to a retry's answer: {e}");
    rewritten(parts, original.to_vec())
}

/// The JSON object `answer`, changed by `edit`, written again.
fn with_fields(
    answer: &[u8],
    edit: impl FnOnce(&mut serde_json::Map<String, serde_json::Value>),
) -> Result<Vec<u8>, String> {
    let mut object: serde_json::Map<String, serde_json::Value> =
        serde_json::from_slice(answer).map_err(|e| e.to_string())?;
    edit(&mut object);
    serde_json::to_vec(&object).map_err(|e| e.to_string())
}

/// The response with a new body: its length is the new body's.
fn rewritten(mut parts: axum::http::response::Parts, body: Vec<u8>) -> Response {
    parts.headers.remove(header::CONTENT_LENGTH);
    Response::from_parts(parts, Body::from(body))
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
