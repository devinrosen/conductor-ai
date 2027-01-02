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

use crate::error::{failed, refusal_response};
use std::sync::Arc;

use axum::body::{to_bytes, Body};
use axum::extract::{Query, Request, State};
use axum::http::{header, Method, StatusCode};
use axum::response::Response;
use axum::routing::any;
use axum::Router;
use conductor_core::error::ConductorError;
use conductor_core::queue::ops::{QueueSummary, SettledQueue};
use conductor_core::queue::pools::PoolOps;
use conductor_core::queue::{find_repo, not_found_after_sync, unknown_tickets, Caller, ItemFilter};
use runkon_http::{with_changes, HttpConfig, Ops};
use serde::Deserialize;
use tower::ServiceExt;

use crate::auth::KeyCheck;
use crate::fallback::not_found;
use crate::pools::{WebAccess, LIST_LIMIT};
use crate::routes::{queue, tickets};
use crate::state::{AppState, DbWorkError};

/// The list. `?items=all` also lists the finished items.
pub(crate) const LIST: &str = "/api/queue";
/// One item, open or finished. runkon's own routes of this length (`/api/queue/move`, `/remove` and
/// `/pause`) are reached through it too. `/api/queue/milestone-report`, `/api/queue/report`,
/// `/api/queue/trends` and `/api/queue/recap` are other routes, which win over it.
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

/// The routes, which need a key in use once the server has had one (`keys`). A server that never
/// had a key takes no change of the queue ([`crate::auth`]). `pools` are the ones
/// [`crate::pools::router`] serves; runkon's routes are made with them, but only the queue's are
/// reachable here. `POST /api/tickets/sync` is here too: it has the queue's
/// rule, and `POST /api/queue` syncs through the same [`crate::ticket_sync::TicketSyncs`].
pub fn router(pools: PoolOps, config: HttpConfig, keys: Arc<KeyCheck>) -> Router<AppState> {
    let parts = Parts {
        pools,
        config,
        access: WebAccess::new(Arc::clone(&keys)),
    };
    let forward = move |State(state): State<AppState>, request: Request| {
        forward(parts.clone(), state, request)
    };
    Router::new()
        .route(LIST, any(forward.clone()))
        .route(ITEM, any(forward.clone()))
        .route(CHANGE, any(forward))
        .merge(queue::router(Arc::clone(&keys)))
        .merge(tickets::router(keys))
}

/// The query of the list, read as runkon reads it.
#[derive(Deserialize)]
struct ListQuery {
    #[serde(default)]
    items: ItemFilter,
}

/// Answer `request` with runkon's route for it, over a queue opened for this request. A change
/// that succeeded adds one row to `queue_actions` with the caller's key (#4536): core's, for a
/// retry or a fixing mark it recorded, else this one.
async fn forward(parts: Parts, state: AppState, request: Request) -> Response {
    let caller = crate::recorded::caller_in(request.extensions());
    let (request, change) = match recorded_change(request).await {
        Ok(taken) => taken,
        Err(response) => return *response,
    };
    let db_path = state.db_path.clone();
    let mut opened = None;
    let response = answer(parts, state, request, caller.clone(), &mut opened).await;
    let core_recorded = opened.as_ref().is_some_and(SettledQueue::recorded);
    if let Some(change) = change {
        if response.status() == StatusCode::OK && !core_recorded {
            record_change(db_path, caller, change).await;
        }
    }
    response
}

/// A change of the queue that is recorded once it succeeded (#4536).
struct RecordedChange {
    kind: conductor_core::queue::QueueActionKind,
    /// The item of a change of one item.
    item_id: Option<String>,
    detail: Option<String>,
}

/// The changes of runkon's queue routes that are recorded (#4536), and so the one place that
/// knows these routes' methods and paths: the method, the path (`{item_id}` stands for the item
/// of a change of one item) and what the change is recorded as. Core records a retry and a fixing
/// mark itself ([`SettledQueue::recorded`]); these rows are for one it didn't.
const RECORDED_ROUTES: &[(&str, &str, conductor_core::queue::QueueActionKind)] = {
    use conductor_core::queue::QueueActionKind as Kind;
    &[
        ("POST", LIST, Kind::Add),
        ("POST", "/api/queue/move", Kind::Move),
        ("POST", "/api/queue/remove", Kind::Remove),
        ("PUT", PAUSE, Kind::Pause),
        ("DELETE", PAUSE, Kind::Resume),
        ("POST", "/api/queue/runner/stop", Kind::RunnerStop),
        (
            "POST",
            "/api/queue/runner/cancel-stop",
            Kind::RunnerCancelStop,
        ),
        (
            "POST",
            "/api/queue/runner/drop-holds",
            Kind::RunnerDropHolds,
        ),
        ("POST", "/api/queue/{item_id}/retry", Kind::Retry),
        ("POST", "/api/queue/{item_id}/fixing", Kind::Fixing),
        ("DELETE", "/api/queue/{item_id}/fixing", Kind::FixingClear),
        ("POST", "/api/queue/{item_id}/after", Kind::Hold),
        ("DELETE", "/api/queue/{item_id}/after", Kind::HoldClear),
    ]
};

/// What a request with `method` and `path` changes, when [`RECORDED_ROUTES`] has it, and the item
/// it changes when it is a change of one item.
fn recorded_route(
    method: &Method,
    path: &str,
) -> Option<(conductor_core::queue::QueueActionKind, Option<String>)> {
    RECORDED_ROUTES.iter().find_map(|(m, pattern, kind)| {
        if *m != method.as_str() {
            return None;
        }
        item_of_route(pattern, path).map(|item| (*kind, item))
    })
}

/// Whether `path` is the route `pattern`; the item of the route when it has `{item_id}`.
fn item_of_route(pattern: &str, path: &str) -> Option<Option<String>> {
    let mut item = None;
    let mut wanted = pattern.split('/');
    let mut actual = path.split('/');
    loop {
        match (wanted.next(), actual.next()) {
            (None, None) => return Some(item),
            (Some("{item_id}"), Some(id)) if !id.is_empty() => item = Some(id.to_string()),
            (Some(want), Some(got)) if want == got => {}
            _ => return None,
        }
    }
}

/// What `request` changes, when it is a change of runkon's queue routes, and `request` with its
/// body as it was. The body is read loosely, for the detail only: runkon refuses one it can't
/// read, and a refusal records nothing.
async fn recorded_change(
    request: Request,
) -> Result<(Request, Option<RecordedChange>), Box<Response>> {
    use conductor_core::queue::QueueActionKind as Kind;

    let Some((kind, item_id)) = recorded_route(request.method(), request.uri().path()) else {
        return Ok((request, None));
    };
    let reads_body = matches!(kind, Kind::Add | Kind::Move | Kind::Remove | Kind::Hold);
    if !reads_body {
        let change = RecordedChange {
            kind,
            item_id,
            detail: None,
        };
        return Ok((request, Some(change)));
    }
    let (head, body) = request.into_parts();
    let bytes = to_bytes(body, LIST_LIMIT)
        .await
        .map_err(|e| Box::new(failed("reading the change", e)))?;
    let detail = change_detail(kind, &bytes);
    let change = RecordedChange {
        kind,
        item_id,
        detail,
    };
    Ok((Request::from_parts(head, Body::from(bytes)), Some(change)))
}

/// What a change of `kind` with the body `body` was, in short: the tickets added, the items moved
/// or removed and where to, the item held behind.
fn change_detail(kind: conductor_core::queue::QueueActionKind, body: &[u8]) -> Option<String> {
    use conductor_core::queue::QueueActionKind as Kind;

    if kind == Kind::Add {
        let tickets: Vec<String> = tickets_to_add(body)
            .into_iter()
            .flat_map(|(repo, tickets)| tickets.into_iter().map(move |t| format!("{repo}#{t}")))
            .collect();
        return (!tickets.is_empty()).then(|| tickets.join(", "));
    }
    let Ok(serde_json::Value::Object(fields)) = serde_json::from_slice(body) else {
        return None;
    };
    let text = |name: &str| fields.get(name).and_then(serde_json::Value::as_str);
    match kind {
        Kind::Hold => text("other").map(|other| format!("after:{other}")),
        Kind::Move | Kind::Remove => {
            let items: Vec<&str> = fields
                .get("items")
                .and_then(serde_json::Value::as_array)
                .map(|items| items.iter().filter_map(serde_json::Value::as_str).collect())
                .unwrap_or_default();
            let mut detail = items.join(", ");
            if let Some(place) = fields.get("place").filter(|_| kind == Kind::Move) {
                detail.push_str(&format!(" to {place}"));
            }
            (!detail.is_empty()).then_some(detail)
        }
        _ => None,
    }
}

/// Record `change`, made by `caller`, on a connection of its own. A failure is logged.
async fn record_change(db_path: std::path::PathBuf, caller: Caller, change: RecordedChange) {
    use conductor_core::queue::{
        record_api_action_on_item, record_pause, record_resume, ActionRecord,
        QueueActionKind as Kind,
    };

    let RecordedChange {
        kind,
        item_id,
        detail,
    } = change;
    match (kind, item_id) {
        // A pause is recorded with the reason, the end and the except list of the pause runkon
        // and conductor stored, as the CLI's and MCP's are (#4700).
        (Kind::Pause, _) => {
            crate::recorded::record_with(db_path, kind, move |conn| {
                record_pause(conn, &caller, chrono::Utc::now());
            })
            .await
        }
        (Kind::Resume, _) => {
            crate::recorded::record_with(db_path, kind, move |conn| {
                record_resume(conn, &caller, chrono::Utc::now());
            })
            .await
        }
        (_, Some(item)) => {
            crate::recorded::record_with(db_path, kind, move |conn| {
                record_api_action_on_item(conn, &caller, kind, &item, detail, chrono::Utc::now());
            })
            .await
        }
        (_, None) => {
            let record = ActionRecord {
                detail,
                ..Default::default()
            };
            crate::recorded::record(db_path, caller, kind, record).await
        }
    }
}

/// [`forward`]'s answer to `request`. The queue it opened for the request is left in `opened`.
async fn answer(
    parts: Parts,
    state: AppState,
    request: Request,
    caller: Caller,
    opened: &mut Option<SettledQueue>,
) -> Response {
    // An add of tickets conductor doesn't know yet syncs their repos first (#4404).
    let request = match sync_unknown_before_add(&parts, &state, request).await {
        Ok(request) => request,
        Err(response) => return *response,
    };
    // A retry without an option of a run that can't be resumed is refused, as the CLI refuses
    // it (#4450).
    let request = match refuse_unresumable_default_retry(&parts, &state, request).await {
        Ok(request) => request,
        Err(response) => return *response,
    };
    // The pause's two options of conductor's (#3911) aren't in runkon's body, which refuses
    // unknown fields: they are taken out here, runkon answers the pause (and checks who may make
    // it), and the options are applied after.
    let (request, extras) = match take_pause_extras(request).await {
        Ok(taken) => taken,
        Err(response) => return *response,
    };
    // A retry's `max_turns` (#4089) isn't in runkon's body either: it is checked and taken out
    // here, and the step's limit is written before runkon makes the retry, so that the runner never
    // starts the step with the old limits. A failed write refuses the request.
    let (request, turns) = match take_retry_max_turns(&parts, &state, request).await {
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
    let keeps_turns = turns.is_some();
    let queue_opened = crate::timings::spawn_blocking(move || {
        // Its own connection: the shared one can be locked by a background job that runs git or
        // gh.
        let mut queue = SettledQueue::open(&db_path, config, filter)?.with_caller(caller);
        if keeps_turns {
            queue = queue.keeping_turn_limit();
        }
        let ops = queue.ops()?;
        Ok::<_, ConductorError>((queue, ops))
    });
    let (queue, ops) = match queue_opened.await {
        Ok(Ok(opened)) => opened,
        Ok(Err(e)) => return failed("opening the queue", e),
        Err(e) => return failed("opening the queue didn't finish", e),
    };
    *opened = Some(queue.clone());

    let ops = Ops::from(parts.pools).with_queue(ops);
    let routes: Router = Router::new()
        .nest("/api", with_changes(ops, parts.config, parts.access))
        .fallback(not_found);
    let response = match routes.oneshot(request).await {
        Ok(response) => response,
        Err(never) => match never {},
    };
    if response.status() != StatusCode::OK {
        // A retry that runkon refused leaves the run's limits as they were.
        if let Some(turns) = turns {
            put_back_turns(turns, db_path_for_extras).await;
        }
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
    let summary = match crate::timings::spawn_blocking(move || queue.summary()).await {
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
    refusal_response(StatusCode::BAD_REQUEST, "invalid_request", message)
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

/// The limits a run's steps had before a retry's `max_turns` replaced them (#4089), to put back
/// when runkon refuses the retry.
struct RetryTurns {
    run_id: String,
    previous: Vec<conductor_core::workflow::turn_limit::StepLimit>,
}

/// `request`, without a retry's `max_turns`, and what to undo if the retry is refused. A body that
/// isn't a retry with one goes on as it is, for runkon to answer. `max_turns` must be a whole
/// number of at least 1 ([`conductor_core::workflow::turn_limit::parse_max_turns`]), and goes
/// with an option `resume_from` that names a `step`, an agent step of the run: any other is a
/// 400, and nothing changes.
///
/// The step's limit is written here, before runkon retries, and only for a caller who may change
/// the queue: runkon checks that too, and refuses a caller who may not. A failed write is a 500
/// and the retry isn't made.
async fn take_retry_max_turns(
    parts: &Parts,
    state: &AppState,
    request: Request,
) -> Result<(Request, Option<RetryTurns>), Box<Response>> {
    if retried_item(&request).is_none() {
        return Ok((request, None));
    }
    let may_change = parts
        .access
        .check(request.headers(), request.extensions())
        .is_ok();
    let (head, body) = request.into_parts();
    let bytes = to_bytes(body, LIST_LIMIT)
        .await
        .map_err(|e| Box::new(failed("reading the retry", e)))?;
    let rebuilt = move |bytes: Vec<u8>| {
        let mut head = head;
        head.headers.remove(header::CONTENT_LENGTH);
        Request::from_parts(head, Body::from(bytes))
    };
    let Ok(serde_json::Value::Object(mut fields)) = serde_json::from_slice(&bytes) else {
        return Ok((rebuilt(bytes.to_vec()), None));
    };
    let max_turns = match fields.remove("max_turns") {
        None | Some(serde_json::Value::Null) => {
            return Ok((rebuilt(bytes.to_vec()), None));
        }
        // A non-null value is a number or a refusal: `parse_max_turns` has no `None` for it.
        Some(value) => match conductor_core::workflow::turn_limit::parse_max_turns(Some(&value)) {
            Ok(Some(n)) => n,
            Ok(None) => return Ok((rebuilt(bytes.to_vec()), None)),
            Err(message) => return Err(Box::new(refusal(&message))),
        },
    };
    let option = fields.get("option");
    let resume = option
        .and_then(|o| o.get("option"))
        .and_then(serde_json::Value::as_str)
        == Some("resume_from");
    let run_id = option
        .and_then(|o| o.get("run_id"))
        .and_then(serde_json::Value::as_str)
        .map(str::to_string);
    let step = option
        .and_then(|o| o.get("step"))
        .and_then(serde_json::Value::as_str)
        .map(str::to_string);
    let (Some(run_id), Some(step), true) = (run_id, step, resume) else {
        return Err(Box::new(refusal(
            "`max_turns` needs the option `resume_from` with a `step`: the limit holds for that \
             one step",
        )));
    };
    let json = serde_json::to_vec(&serde_json::Value::Object(fields))
        .map_err(|e| Box::new(failed("reading the retry", e)))?;
    let checked_run = run_id.clone();
    let written = crate::state::on_database(state.db_path.clone(), move |conn| {
        use conductor_core::workflow::turn_limit as limits;
        if !may_change {
            // Runkon refuses a caller who may not change the queue; only check what is asked.
            return Ok(limits::check_max_turns_for_run(
                conn,
                &checked_run,
                Some(&step),
                max_turns,
            )?
            .map(|()| None));
        }
        // The web's callers are people; the same write as the queue's retry makes.
        limits::give_retry_turns(
            conn,
            &checked_run,
            Some((&step, max_turns)),
            limits::SET_BY_PERSON,
            chrono::Utc::now(),
        )
        .map(|written| written.map(Some))
    })
    .await;
    match written {
        Ok(Ok(Some(previous))) => Ok((rebuilt(json), Some(RetryTurns { run_id, previous }))),
        Ok(Ok(None)) => Ok((rebuilt(json), None)),
        Ok(Err(message)) => Err(Box::new(refusal(&message))),
        Err(e) => Err(Box::new(failed(
            &format!("giving run {run_id} its retry's max_turns"),
            e,
        ))),
    }
}

/// Put the limits a refused retry replaced back. A failure is logged: the run isn't retried, and
/// the next retry sets its limits anyway.
async fn put_back_turns(turns: RetryTurns, db_path: std::path::PathBuf) {
    let run_id = turns.run_id.clone();
    let put = crate::state::on_database(db_path, move |conn| {
        conductor_core::workflow::turn_limit::put_back_turns(conn, &turns.run_id, &turns.previous);
        Ok(())
    })
    .await;
    if let Err(e) = put {
        tracing::warn!(
            "/api/queue: opening the database to put back the turn limits of run {run_id}: {e}"
        );
    }
}

/// The tickets of an add, by repo slug, in the order the body has them: read loosely, so that
/// runkon refuses a body it can't read, as it would without this.
fn tickets_to_add(body: &[u8]) -> Vec<(String, Vec<String>)> {
    let mut by_repo: Vec<(String, Vec<String>)> = Vec::new();
    let Ok(serde_json::Value::Object(add)) = serde_json::from_slice(body) else {
        return by_repo;
    };
    let Some(serde_json::Value::Array(items)) = add.get("items") else {
        return by_repo;
    };
    for item in items {
        let (Some(repo), Some(ticket)) = (
            item.get("repo").and_then(serde_json::Value::as_str),
            item.get("ticket").and_then(serde_json::Value::as_str),
        ) else {
            continue;
        };
        match by_repo.iter_mut().find(|(slug, _)| slug == repo) {
            Some((_, tickets)) => tickets.push(ticket.to_string()),
            None => by_repo.push((repo.to_string(), vec![ticket.to_string()])),
        }
    }
    by_repo
}

/// Before runkon adds tickets (`POST /api/queue`): each repo with a ticket that conductor doesn't
/// know yet is synced once, however many such tickets it has, through
/// [`crate::ticket_sync::TicketSyncs`], so a sync of it that is running already is joined. A ticket
/// still unknown then refuses the add, as runkon refuses an unknown ticket (422 `invalid_request`),
/// with words that say the repo was synced, and nothing is added. Otherwise `request` goes on with
/// its body as it was.
///
/// A caller that may not change the queue causes no sync: its request goes on for runkon to
/// refuse. No connection is held while the repos sync.
async fn sync_unknown_before_add(
    parts: &Parts,
    state: &AppState,
    request: Request,
) -> Result<Request, Box<Response>> {
    if request.method() != Method::POST || request.uri().path() != LIST {
        return Ok(request);
    }
    if parts
        .access
        .check(request.headers(), request.extensions())
        .is_err()
    {
        return Ok(request);
    }
    let (head, body) = request.into_parts();
    let bytes = to_bytes(body, LIST_LIMIT)
        .await
        .map_err(|e| Box::new(failed("reading the add", e)))?;
    let by_repo = tickets_to_add(&bytes);
    let rebuilt = move || Request::from_parts(head, Body::from(bytes));
    if by_repo.is_empty() {
        return Ok(rebuilt());
    }

    let config = state.config.read().await.clone();
    let unknown = on_database(
        state.db_path.clone(),
        "finding the tickets to sync",
        move |conn| {
            let mut unknown = Vec::new();
            for (slug, tickets) in by_repo {
                // runkon refuses a repo that isn't registered.
                let Ok(repo) = find_repo(conn, &config, &slug) else {
                    continue;
                };
                let missing = unknown_tickets(conn, &repo, &tickets)?;
                if !missing.is_empty() {
                    unknown.push((repo, missing));
                }
            }
            Ok(unknown)
        },
    )
    .await?;
    if unknown.is_empty() {
        return Ok(rebuilt());
    }

    let mut synced = Vec::with_capacity(unknown.len());
    for (repo, missing) in unknown {
        let outcome = state.ticket_syncs.sync(state, repo.clone()).await;
        synced.push((repo, missing, outcome.summary().error));
    }
    // A connection of its own, opened after the syncs, sees what they wrote.
    let still_unknown = on_database(
        state.db_path.clone(),
        "finding the synced tickets",
        move |conn| {
            for (repo, missing, error) in synced {
                let still = unknown_tickets(conn, &repo, &missing)?;
                if let Some(spec) = still.first() {
                    // runkon's words for a refusal: the message alone.
                    let message = match not_found_after_sync(&repo.slug, spec, error.as_deref()) {
                        ConductorError::InvalidInput(message) => message,
                        other => other.to_string(),
                    };
                    return Ok(Some(message));
                }
            }
            Ok(None)
        },
    )
    .await?;
    match still_unknown {
        Some(message) => Err(Box::new(add_refusal(&message))),
        None => Ok(rebuilt()),
    }
}

/// The item of a `POST /api/queue/{item_id}/retry`, `None` for any other request.
fn retried_item(request: &Request) -> Option<String> {
    if request.method() != Method::POST {
        return None;
    }
    let item = request
        .uri()
        .path()
        .strip_prefix("/api/queue/")?
        .strip_suffix("/retry")?;
    (!item.is_empty() && !item.contains('/')).then(|| item.to_string())
}

/// Whether the body of a retry asks for no option: `{}` or `{"option":null}`. A body that can't
/// be read, an empty one too, or one with another field isn't one, for runkon to refuse.
fn asks_for_no_option(body: &[u8]) -> bool {
    match serde_json::from_slice(body) {
        // A field runkon doesn't know is runkon's to refuse.
        Ok(serde_json::Value::Object(fields)) => fields
            .iter()
            .all(|(name, value)| name == "option" && value.is_null()),
        _ => false,
    }
}

/// Before runkon retries an item (`POST /api/queue/{item_id}/retry`) without an option: a failed
/// ticket run that can't be resumed is refused with 409 `queue_retry_unavailable` and the reason,
/// as `conductor queue retry` refuses it ([`conductor_core::queue::default_retry_refusal`],
/// #4450), and nothing changes. runkon takes the recommended option otherwise, which is the
/// resume whenever there is one, so the default is the CLI's. Every other request goes on with
/// its body as it was, and so does this one when the check can't be made: runkon's own checks
/// answer it then.
///
/// A caller that may not change the queue isn't checked: its request goes on for runkon to
/// refuse.
async fn refuse_unresumable_default_retry(
    parts: &Parts,
    state: &AppState,
    request: Request,
) -> Result<Request, Box<Response>> {
    let Some(item_id) = retried_item(&request) else {
        return Ok(request);
    };
    if parts
        .access
        .check(request.headers(), request.extensions())
        .is_err()
    {
        return Ok(request);
    }
    let (head, body) = request.into_parts();
    let bytes = to_bytes(body, LIST_LIMIT)
        .await
        .map_err(|e| Box::new(failed("reading the retry", e)))?;
    let no_option = asks_for_no_option(&bytes);
    let rebuilt = move || {
        let mut head = head;
        head.headers.remove(header::CONTENT_LENGTH);
        Request::from_parts(head, Body::from(bytes))
    };
    if !no_option {
        return Ok(rebuilt());
    }
    let refused = crate::state::on_database(state.db_path.clone(), move |conn| {
        conductor_core::queue::default_retry_refusal(conn, &item_id)
    })
    .await;
    match refused {
        Ok(Some(refusal)) => Err(Box::new(refusal_response(
            StatusCode::CONFLICT,
            refusal.reason.code(),
            &refusal.message,
        ))),
        Ok(None) => Ok(rebuilt()),
        Err(e) => {
            tracing::warn!("queue: checking a retry without an option: {e}");
            Ok(rebuilt())
        }
    }
}

/// An add refused, as runkon refuses an unknown ticket.
fn add_refusal(message: &str) -> Response {
    refusal_response(StatusCode::UNPROCESSABLE_ENTITY, "invalid_request", message)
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
    match crate::state::on_database(db_path, work).await {
        Ok(value) => Ok(value),
        Err(DbWorkError::Core(ConductorError::InvalidInput(message))) => {
            Err(Box::new(refusal(&message)))
        }
        Err(e @ DbWorkError::Core(_)) => Err(Box::new(failed(what, e))),
        Err(DbWorkError::Join(e)) => Err(Box::new(failed(&format!("{what} didn't finish"), e))),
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
    if let Err(e) = crate::timings::spawn_blocking(move || finishing.finish_retry()).await {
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
    let added = crate::timings::spawn_blocking(move || {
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

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;
    use std::sync::Arc;

    use axum::extract::ConnectInfo;
    use conductor_core::queue::pools::open_pools;
    use conductor_core::test_helpers::{insert_test_repo, make_ticket, StubTicketFetch, TestDb};
    use conductor_core::tickets::TicketSyncer;
    use http_body_util::BodyExt;
    use rusqlite::Connection;
    use serde_json::{json, Value};

    use super::*;
    use crate::test_helpers::empty_state;

    #[test]
    fn every_recorded_route_is_found_by_its_method_and_path() {
        let mut seen = std::collections::HashSet::new();
        for (method, pattern, kind) in RECORDED_ROUTES {
            assert!(seen.insert((*method, *pattern)), "{method} {pattern} twice");
            let path = pattern.replace("{item_id}", "01ITEM");
            let item = pattern.contains("{item_id}").then(|| "01ITEM".to_string());
            let method = Method::from_bytes(method.as_bytes()).unwrap();
            assert_eq!(
                recorded_route(&method, &path),
                Some((*kind, item)),
                "{path}"
            );
        }
    }

    #[test]
    fn a_path_that_is_no_recorded_route_is_not_found() {
        for (method, path) in [
            (Method::GET, "/api/queue"),
            (Method::POST, "/api/queue/01ITEM/unknown"),
            (Method::POST, "/api/queue//retry"),
            (Method::POST, "/api/queue/01ITEM/retry/more"),
            (Method::PUT, "/api/queue/01ITEM/retry"),
        ] {
            assert_eq!(recorded_route(&method, path), None, "{method} {path}");
        }
    }

    const LOCALHOST: &str = "127.0.0.1:4000";

    /// A state with repo `alpha` (remote `test/repo`) whose ticket syncs fetch with `fetch`. The
    /// tickets' numbers aren't numbers, so the merged-PR check of an add never asks GitHub.
    fn alpha_with(fetch: &Arc<StubTicketFetch>) -> (TestDb, AppState) {
        let (db, state) = empty_state();
        let state = state.with_ticket_fetch(fetch.clone());
        let conn = Connection::open(&state.db_path).unwrap();
        insert_test_repo(&conn, "r1", "alpha", "/tmp/queue-routes-alpha");
        (db, state)
    }

    /// `POST /api/queue` of `tickets` of alpha, from `peer`.
    async fn add(state: &AppState, tickets: &[&str], peer: &str) -> (u16, Value) {
        let items: Vec<Value> = tickets
            .iter()
            .map(|t| json!({"repo": "alpha", "ticket": t, "base": "main"}))
            .collect();
        let mut request = Request::builder()
            .method("POST")
            .uri(LIST)
            .header("host", LOCALHOST)
            .header("content-type", "application/json")
            .body(Body::from(json!({ "items": items }).to_string()))
            .unwrap();
        let peer: SocketAddr = peer.parse().unwrap();
        request.extensions_mut().insert(ConnectInfo(peer));
        let config = crate::pools::http_config([127, 0, 0, 1].into(), 4000, &[]).unwrap();
        let pools = open_pools(&state.db_path).unwrap();
        let keys = crate::auth::KeyCheck::open(&state.db_path).unwrap();
        let response = router(pools, config, keys)
            .with_state(state.clone())
            .oneshot(request)
            .await
            .unwrap();
        let status = response.status().as_u16();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    fn queued(state: &AppState) -> Vec<String> {
        let conn = Connection::open(&state.db_path).unwrap();
        let items = conductor_core::queue::list_items(&conn).unwrap();
        items.iter().map(|item| item.label()).collect()
    }

    #[tokio::test]
    async fn an_unknown_ticket_is_synced_and_queued_in_one_post() {
        let fetch = Arc::new(StubTicketFetch::default().with_tickets("test/repo", &["draft-7"]));
        let (_db, state) = alpha_with(&fetch);
        let (status, added) = add(&state, &["draft-7"], LOCALHOST).await;
        assert_eq!(status, 200, "{added}");
        assert_eq!(added["items"][0]["already_queued"], false, "{added}");
        assert_eq!(fetch.fetches(), 1);
        assert_eq!(queued(&state), ["alpha#draft-7"]);
    }

    #[tokio::test]
    async fn two_unknown_tickets_of_one_repo_cause_one_fetch() {
        let fetch =
            Arc::new(StubTicketFetch::default().with_tickets("test/repo", &["draft-7", "draft-8"]));
        let (_db, state) = alpha_with(&fetch);
        let (status, added) = add(&state, &["draft-7", "draft-8"], LOCALHOST).await;
        assert_eq!(status, 200, "{added}");
        assert_eq!(fetch.fetches(), 1);
        assert_eq!(queued(&state), ["alpha#draft-7", "alpha#draft-8"]);
    }

    #[tokio::test]
    async fn a_known_ticket_causes_no_fetch() {
        let fetch = Arc::new(StubTicketFetch::default().with_tickets("test/repo", &["draft-1"]));
        let (_db, state) = alpha_with(&fetch);
        let conn = Connection::open(&state.db_path).unwrap();
        TicketSyncer::new(&conn)
            .upsert_tickets("r1", &[make_ticket("draft-1", "known")])
            .unwrap();
        let (status, added) = add(&state, &["draft-1"], LOCALHOST).await;
        assert_eq!(status, 200, "{added}");
        assert_eq!(fetch.fetches(), 0);
        assert_eq!(queued(&state), ["alpha#draft-1"]);
    }

    #[tokio::test]
    async fn a_ticket_that_does_not_exist_is_refused_after_a_sync_and_nothing_is_queued() {
        let fetch = Arc::new(StubTicketFetch::default().with_tickets("test/repo", &["draft-7"]));
        let (_db, state) = alpha_with(&fetch);
        let (status, refused) = add(&state, &["draft-7", "draft-99"], LOCALHOST).await;
        assert_eq!(status, 422, "{refused}");
        assert_eq!(refused["code"], "invalid_request", "{refused}");
        let ConductorError::InvalidInput(expected) =
            not_found_after_sync("alpha", "draft-99", None)
        else {
            unreachable!("the refusal is invalid input");
        };
        assert_eq!(refused["message"], expected.as_str(), "{refused}");
        assert!(expected.contains("synced just now"), "{expected}");
        assert_eq!(fetch.fetches(), 1);
        assert!(queued(&state).is_empty());
    }

    #[tokio::test]
    async fn a_caller_that_may_not_change_the_queue_causes_no_fetch() {
        let fetch = Arc::new(StubTicketFetch::default().with_tickets("test/repo", &["draft-7"]));
        let (_db, state) = alpha_with(&fetch);
        // The server has a key, and the request brings none. (A server without one is refused
        // by the check in front of every route, `crate::auth`.)
        conductor_core::test_helpers::make_person_key(&state.db_path, "iPhone");
        let (status, refused) = add(&state, &["draft-7"], LOCALHOST).await;
        assert_eq!(status, 401, "{refused}");
        assert_eq!(fetch.fetches(), 0);
        assert!(queued(&state).is_empty());
    }

    #[test]
    fn the_tickets_of_an_add_are_read_by_repo() {
        let body = json!({"items": [
            {"repo": "alpha", "ticket": "1"},
            {"repo": "beta", "ticket": "2"},
            {"repo": "alpha", "ticket": "3", "base": "main"},
            {"repo": "alpha"},
            "nonsense",
        ]});
        let by_repo = tickets_to_add(body.to_string().as_bytes());
        let alpha = ("alpha".to_string(), vec!["1".to_string(), "3".to_string()]);
        assert_eq!(by_repo, [alpha, ("beta".into(), vec!["2".into()])]);
        assert!(tickets_to_add(b"{").is_empty());
    }

    /// Only a retry that asks for no option gets conductor's check (#4450); runkon reads the rest.
    #[test]
    fn a_retry_asks_for_no_option_only_with_an_empty_object_or_a_null_option() {
        for body in ["{}", r#"{"option":null}"#, " { } "] {
            assert!(asks_for_no_option(body.as_bytes()), "{body}");
        }
        for body in [
            "",
            "{",
            "null",
            r#"{"option":{"option":"run_phase_again"}}"#,
            r#"{"fromstep":"verify"}"#,
            r#"{"option":null,"action":"start_over"}"#,
        ] {
            assert!(!asks_for_no_option(body.as_bytes()), "{body}");
        }
    }
}
