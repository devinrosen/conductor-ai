//! The pool routes (#4038): `GET /api/pools`, `GET /api/pools/{pool}` and
//! `PUT`/`DELETE /api/pools/{pool}/capacity`.
//!
//! The routes are runkon's ([`runkon_http::with_changes`]). Conductor decides who may call them,
//! under which host names (the same for every route, [`crate::checks`]), and how a change reaches
//! its own event stream. runkon has an event
//! stream too, which isn't reachable here: [`router`] forwards the pool paths only.
//!
//! `GET /api/pools` gets conductor's `unpooled` beside runkon's `pools` (#4189): the running steps
//! in no pool, so that a view by pool accounts for every running ticket. A failure to read them fails the request.
//! Each holder and waiter whose run (or the root of its run's tree) belongs to a queue item gets
//! that item's `item_id` (#4264), so a pool card needs no matching of its own. Each one that is a
//! command of `queue pool run` gets its `command` (#4808), and the `item_id` of the run that
//! started it, by the same rule.

use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::body::{to_bytes, Body};
use axum::extract::{ConnectInfo, Request};
use axum::http::request::Parts;
use axum::http::{header, Extensions, HeaderMap, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use axum::{Json, Router};
use conductor_core::db::open_database_read_only;
use conductor_core::queue::pool_commands::{apply_commands, commands_in};
use conductor_core::queue::pools::{add_item_ids_with, PoolOps, Topic};
use conductor_core::queue::step_pools::{unpooled_steps_with, UnpooledStep};
use conductor_core::queue::{ActionRecord, Caller, QueueActionKind, QueueReads};
use conductor_core::server_keys::Access;
use runkon_http::{
    Action, Actor, Authorizer, ConfigError, Denied, HttpConfig, LiveUpdates, LOOPBACK_HOSTS,
};
use tower::ServiceExt;

use crate::auth::{unauthorized, KeyCheck};
use crate::error::ErrorResponse;
use crate::events::{ConductorEvent, EventBus};
use crate::fallback::not_found;
use crate::origin::localhost_origins;
use crate::tailscale::url_host;

/// Why [`may_call`] refuses a request.
pub(crate) enum CallRefusal {
    /// The server has had a key, and the request doesn't bring one in use.
    NoKey,
    /// A change from another machine, on a server without a key.
    NotLocal,
}

pub(crate) const NOT_LOCAL_MESSAGE: &str = "a pool change is only permitted from localhost";

const QUEUE_NOT_LOCAL_MESSAGE: &str = "without a server key, a queue change is only \
    permitted from localhost; make one with `conductor server key create <name>`";

/// Who may see and change the pools, their assignments and the queue: the holder of a key in use,
/// from any machine, once the server has had a key ([`KeyCheck`]). On a server that never had a
/// key a change comes only from this machine: otherwise anyone who can reach the server could
/// make it. A proxy here, such as `tailscale serve`, counts as this machine.
pub(crate) fn may_call(
    extensions: &Extensions,
    is_read: bool,
    caller: &Access,
) -> Result<(), CallRefusal> {
    match caller {
        Access::Refused => return Err(CallRefusal::NoKey),
        Access::Key(_) => return Ok(()),
        Access::Open => {}
    }
    let peer = extensions.get::<ConnectInfo<SocketAddr>>();
    if !is_read && !peer.is_some_and(|ConnectInfo(peer)| peer.ip().is_loopback()) {
        return Err(CallRefusal::NotLocal);
    }
    Ok(())
}

/// Whose routes a [`WebAccess`] guards, which picks what its refusal of a change from another
/// machine says: the pools' (and their assignments') or the queue's ([`crate::queue_routes`]).
/// Both follow the one rule of [`may_call`].
#[derive(Clone, Copy)]
enum AccessPolicy {
    Pools,
    Queue,
}

impl AccessPolicy {
    fn not_local_message(self) -> &'static str {
        match self {
            AccessPolicy::Pools => NOT_LOCAL_MESSAGE,
            AccessPolicy::Queue => QUEUE_NOT_LOCAL_MESSAGE,
        }
    }
}

/// The rules of runkon's routes, and of the queue's two conductor-owned routes, which share this
/// one check.
#[derive(Clone)]
pub(crate) struct WebAccess {
    keys: Arc<KeyCheck>,
    policy: AccessPolicy,
}

impl WebAccess {
    fn new(keys: Arc<KeyCheck>, policy: AccessPolicy) -> Self {
        WebAccess { keys, policy }
    }

    pub(crate) fn to_pools(keys: Arc<KeyCheck>) -> Self {
        Self::new(keys, AccessPolicy::Pools)
    }

    pub(crate) fn to_queue(keys: Arc<KeyCheck>) -> Self {
        Self::new(keys, AccessPolicy::Queue)
    }

    /// The caller, when the request may be answered, and if not why. The caller is the one the
    /// check in front of every route found; a router served alone looks the key up itself.
    pub(crate) fn check(
        &self,
        headers: &HeaderMap,
        extensions: &Extensions,
        is_read: bool,
    ) -> Result<Access, CallRefusal> {
        let caller = self.keys.caller_of(headers, extensions);
        may_call(extensions, is_read, &caller)?;
        Ok(caller)
    }

    /// What a [`CallRefusal::NotLocal`] says.
    fn not_local_message(&self) -> &'static str {
        self.policy.not_local_message()
    }

    /// The denial of a refusal, for runkon's routes.
    fn denial(&self, refusal: CallRefusal) -> Denied {
        match refusal {
            CallRefusal::NoKey => Denied::unauthenticated("this server needs a server key"),
            CallRefusal::NotLocal => Denied::forbidden(self.not_local_message()),
        }
    }

    /// The response to a refusal, for conductor's own routes: the same statuses and message as
    /// [`WebAccess::denial`].
    pub(crate) fn refusal_response(&self, refusal: CallRefusal) -> Response {
        match refusal {
            CallRefusal::NoKey => unauthorized(),
            CallRefusal::NotLocal => {
                let message = self.not_local_message();
                tracing::warn!("{message}");
                let body = ErrorResponse::for_status(StatusCode::FORBIDDEN, message.to_string());
                (StatusCode::FORBIDDEN, Json(body)).into_response()
            }
        }
    }
}

/// The actor runkon's routes get on a server without keys.
const WEB_ACTOR: &str = "web";

impl Authorizer for WebAccess {
    /// The caller is named by its key (#4536), and `web` on a server without keys.
    fn authorize(&self, request: &Parts, action: &Action) -> Result<Actor, Denied> {
        match self.check(&request.headers, &request.extensions, action.is_read()) {
            Ok(Access::Key(holder)) => Ok(Actor::new(holder.name)),
            Ok(_) => Ok(Actor::new(WEB_ACTOR)),
            Err(refusal) => Err(self.denial(refusal)),
        }
    }
}

/// The host names a server bound to `bind` answers for: this machine's, the bind address when it
/// is a single one, and `hosts`.
pub fn host_names(bind: IpAddr, hosts: &[String]) -> impl Iterator<Item = String> + '_ {
    let bind = (!bind.is_unspecified()).then(|| url_host(bind));
    LOOPBACK_HOSTS
        .iter()
        .map(|host| host.to_string())
        .chain(bind)
        .chain(hosts.iter().cloned())
}

/// Under which host names the routes answer on a server bound to `bind`: this machine's, the
/// bind address when it is a single one, and `hosts` (`[server] hosts`). Pages that the server on
/// `port` serves may make changes.
///
/// Refused, with a message that names the setting, when one of `hosts` can't be a host.
pub fn http_config(bind: IpAddr, port: u16, hosts: &[String]) -> Result<HttpConfig, String> {
    let names = host_names(bind, hosts);
    let origins = localhost_origins(port);
    let origins = origins.iter().filter_map(|origin| origin.to_str().ok());
    HttpConfig::default()
        .with_hosts(names)
        .and_then(|config| config.with_origins(origins))
        .map_err(|e: ConfigError| format!("`[server] hosts` in config.toml: {e}"))
}

/// The pool routes over `pools`, which need a key in use once the server has had one (`keys`).
/// The running steps in no pool are read from the database file `db`.
pub fn router<S>(pools: PoolOps, db: &Path, config: HttpConfig, keys: Arc<KeyCheck>) -> Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    let access = WebAccess::to_pools(keys);
    let routes: Router = Router::new()
        .nest("/api", runkon_http::with_changes(pools, config, access))
        .fallback(not_found);
    let db = Arc::new(db.to_path_buf());
    let forward = move |request: Request| forward(routes.clone(), Arc::clone(&db), request);
    Router::new()
        .route("/api/pools", any(forward.clone()))
        .route("/api/pools/{*rest}", any(forward))
}

async fn forward(routes: Router, db: Arc<PathBuf>, request: Request) -> Response {
    let lists = request.method() == Method::GET && request.uri().path() == "/api/pools";
    let (request, change) = match capacity_change(request).await {
        Ok(taken) => taken,
        Err(response) => return *response,
    };
    let response = match routes.oneshot(request).await {
        Ok(response) => response,
        Err(never) => match never {},
    };
    if let Some((caller, kind, detail)) = change {
        if response.status() == StatusCode::OK {
            let record = ActionRecord::default().with_detail(detail);
            crate::recorded::record((*db).clone(), caller, kind, record).await;
        }
    }
    // Only an answer runkon gave, after its own checks. A foreign host was refused before, by
    // the same checks around every route (`crate::checks`), which also word that refusal.
    if lists && response.status() == StatusCode::OK {
        with_unpooled(response, db).await
    } else {
        response
    }
}

/// A change of a pool's size that `request` asks for (#4536): who asks, the kind it is recorded
/// as, and its detail, the pool and the size asked for. `request` goes on with its body as it was.
async fn capacity_change(
    request: Request,
) -> Result<(Request, Option<(Caller, QueueActionKind, String)>), Box<Response>> {
    let pool = request
        .uri()
        .path()
        .strip_prefix("/api/pools/")
        .and_then(|rest| rest.strip_suffix("/capacity"))
        .filter(|pool| !pool.is_empty())
        .map(str::to_string);
    let Some(pool) = pool else {
        return Ok((request, None));
    };
    let caller = crate::recorded::caller_in(request.extensions());
    match *request.method() {
        Method::DELETE => Ok((
            request,
            Some((caller, QueueActionKind::PoolCapacityReset, pool)),
        )),
        Method::PUT => {
            let (head, body) = request.into_parts();
            let bytes = to_bytes(body, LIST_LIMIT)
                .await
                .map_err(|e| Box::new(crate::error::failed("reading the capacity", e)))?;
            // Read loosely: runkon refuses a body it can't read.
            let capacity = serde_json::from_slice::<serde_json::Value>(&bytes)
                .ok()
                .and_then(|body| body.get("capacity").and_then(serde_json::Value::as_u64));
            let detail = match capacity {
                Some(capacity) => format!("{pool} {capacity}"),
                None => pool,
            };
            let request = Request::from_parts(head, Body::from(bytes));
            Ok((
                request,
                Some((caller, QueueActionKind::PoolCapacity, detail)),
            ))
        }
        _ => Ok((request, None)),
    }
}

/// The largest list read from runkon, in bytes.
pub(crate) const LIST_LIMIT: usize = 16 * 1024 * 1024;

/// A pool list that can't be answered.
fn list_failed(what: &str, e: impl std::fmt::Display) -> Response {
    tracing::warn!("GET /api/pools: {what}: {e}");
    Response::builder()
        .status(StatusCode::INTERNAL_SERVER_ERROR)
        .body(Body::from(format!("the pool list failed: {what}")))
        .unwrap_or_default()
}

/// runkon's pool list `list`, with `unpooled` beside its `pools` and `item_id` on the holders and
/// waiters of a queue item. Every failure is logged and
/// answered with a 500: a list that lacks the steps, or has an empty `unpooled` for steps that
/// couldn't be read, would claim to account for every running ticket.
async fn with_unpooled(list: Response, db: Arc<PathBuf>) -> Response {
    let (mut parts, body) = list.into_parts();
    let bytes = match to_bytes(body, LIST_LIMIT).await {
        Ok(bytes) => bytes,
        Err(e) => return list_failed("reading runkon's list failed", e),
    };
    let value = match serde_json::from_slice::<serde_json::Value>(&bytes) {
        Ok(value) if value.is_object() => value,
        _ => return Response::from_parts(parts, Body::from(bytes)),
    };
    let read = crate::timings::spawn_blocking(move || read_from_db(&db, value)).await;
    let (mut value, unpooled) = match read {
        Ok(Ok(read)) => read,
        Ok(Err(e)) => return list_failed("reading the unpooled steps and queue items failed", e),
        Err(e) => {
            return list_failed(
                "reading the unpooled steps and queue items didn't finish",
                e,
            )
        }
    };
    match serde_json::to_value(unpooled) {
        Ok(unpooled) => {
            if let Some(fields) = value.as_object_mut() {
                fields.insert("unpooled".to_string(), unpooled);
            }
        }
        Err(e) => return list_failed("writing the unpooled steps failed", e),
    }
    match serde_json::to_vec(&value) {
        Ok(json) => {
            parts.headers.remove(header::CONTENT_LENGTH);
            Response::from_parts(parts, Body::from(json))
        }
        Err(e) => list_failed("writing the list failed", e),
    }
}

/// The running steps in no pool, and `list` with the queue items of its holders and waiters,
/// on a read-only connection of its own. An error says why they are unknown.
fn read_from_db(
    db: &Path,
    mut list: serde_json::Value,
) -> Result<(serde_json::Value, Vec<UnpooledStep>), String> {
    let conn = match open_database_read_only(db) {
        Ok(Some(conn)) => conn,
        Ok(None) => return Ok((list, Vec::new())),
        Err(e) => return Err(format!("opening the database failed: {e}")),
    };
    // The pools and the live items are read once for both.
    let reads = QueueReads::now(&conn);
    let unpooled = unpooled_steps_with(&conn, &reads).map_err(|e| e.to_string())?;
    let items = reads
        .items()
        .map_err(|e| format!("finding the queue items: {e}"))?;
    // The commands are read once for both.
    let commands =
        commands_in(&conn, &list).map_err(|e| format!("finding the pools' commands: {e}"))?;
    add_item_ids_with(&conn, items, &commands, &mut list)
        .map_err(|e| format!("finding the queue items: {e}"))?;
    apply_commands(&commands, &mut list)
        .map_err(|e| format!("finding the pools' commands: {e}"))?;
    Ok((list, unpooled))
}

/// Emit [`ConductorEvent::PoolsChanged`] on `events` for each change of the pools that `live`
/// finds, whichever process made it. Ends when `live` is closed.
pub async fn forward_pool_changes(live: LiveUpdates, events: EventBus) {
    let mut changes = live.subscribe();
    // The first one names every topic, to say that the pools were read.
    if changes.next().await.is_none() {
        return;
    }
    while let Some(changed) = changes.next().await {
        if changed.topics.contains(&Topic::Pools) {
            events.emit(ConductorEvent::PoolsChanged {});
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(bind: &str, hosts: &[&str]) -> Result<HttpConfig, String> {
        let hosts: Vec<String> = hosts.iter().map(|host| host.to_string()).collect();
        http_config(bind.parse().unwrap(), 3000, &hosts)
    }

    #[test]
    fn every_bind_address_gives_a_config() {
        for bind in ["127.0.0.1", "::1", "0.0.0.0", "::", "10.0.0.5", "fd00::5"] {
            assert!(config(bind, &["mac.example.ts.net"]).is_ok(), "{bind}");
        }
    }

    #[test]
    fn an_entry_that_is_no_host_is_refused_by_its_setting() {
        for bad in ["https://mac.example.ts.net", "*.ts.net", "", "mac/x"] {
            let error = config("127.0.0.1", &[bad]).unwrap_err();
            assert!(error.contains("`[server] hosts`"), "{error}");
            assert!(error.contains(&format!("{bad:?}")), "{error}");
        }
    }
}
