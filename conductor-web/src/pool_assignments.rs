//! Which workflows use which pool (#4086): `GET`, `PUT` and `DELETE /api/pool-assignments`.
//!
//! The same callers may use them as the pool routes ([`crate::pools`]), which are runkon's: its
//! checks can't be put in front of a route of conductor's, so [`Guard`] makes them from the same
//! lists.

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{ConnectInfo, Query, Request, State};
use axum::http::uri::Authority;
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode, Uri};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use conductor_core::config::Config;
use conductor_core::error::{ConductorError, Result as CoreResult};
use conductor_core::queue::assignments::{
    self, AssignRequest, Assigned, Assignment, RunsChoice, Unassigned,
};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};

use crate::auth::{unauthorized, BearerToken};
use crate::error::{ApiError, ErrorResponse};
use crate::origin::{is_refused, localhost_origins};
use crate::pools::{foreign_host_message, host_names, host_of};
use crate::state::AppState;

/// The routes, for a server bound to `bind` and `port` that also answers for `hosts`
/// (`[web] hosts`) and needs `token` when there is one.
pub fn router(
    bind: IpAddr,
    port: u16,
    hosts: &[String],
    token: Option<&str>,
) -> Router<AppState> {
    let guard = Arc::new(Guard {
        hosts: host_names(bind, hosts)
            .filter_map(|host| HostName::parse(&host))
            .collect(),
        origins: localhost_origins(port),
        token: token.map(BearerToken::new),
    });
    routes().route_layer(middleware::from_fn_with_state(guard, check))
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

/// What [`check`] lets through.
struct Guard {
    hosts: Vec<HostName>,
    origins: Vec<HeaderValue>,
    token: Option<BearerToken>,
}

/// A host in lower case, with the port if one is named.
#[derive(Debug, PartialEq, Eq)]
struct HostName {
    name: String,
    port: Option<u16>,
}

impl HostName {
    fn parse(text: &str) -> Option<Self> {
        if text.contains('@') {
            return None;
        }
        let authority: Authority = text.parse().ok()?;
        let name = authority.host();
        let port = match text.strip_prefix(name)? {
            "" => None,
            rest => {
                let port = rest.strip_prefix(':')?;
                // `parse` alone also takes a `+`.
                let digits = port.bytes().all(|byte| byte.is_ascii_digit());
                Some(port.parse().ok().filter(|_| digits)?)
            }
        };
        (!name.is_empty()).then(|| Self {
            name: name.to_ascii_lowercase(),
            port,
        })
    }
}

impl Guard {
    /// Whether the server answers under the host the request names. HTTP/1 names it in `Host`,
    /// and HTTP/2 in the URI: each that is there must be allowed, and there must be one.
    fn allows_host(&self, uri: &Uri, headers: &HeaderMap) -> bool {
        let mut named = headers.get_all(header::HOST).iter();
        let header = named.next();
        if named.next().is_some() {
            return false;
        }
        let authority = uri.authority();
        let in_list = |host: &str| {
            HostName::parse(host).is_some_and(|host| {
                self.hosts.iter().any(|allowed| {
                    allowed.name == host.name
                        && (allowed.port.is_none() || allowed.port == host.port)
                })
            })
        };
        (header.is_some() || authority.is_some())
            && header.is_none_or(|host| host.to_str().is_ok_and(in_list))
            && authority.is_none_or(|host| in_list(host.as_str()))
    }
}

/// Middleware: refuse a request under a foreign host name, a change by a foreign page, a request
/// without the token and a change from another machine, in this order.
async fn check(State(guard): State<Arc<Guard>>, request: Request, next: Next) -> Response {
    let headers = request.headers();
    if !guard.allows_host(request.uri(), headers) {
        let host = host_of(request.uri(), headers).unwrap_or_default();
        return forbidden(foreign_host_message(&host));
    }
    if is_refused(request.method(), headers, &guard.origins) {
        return forbidden("a pool change by a page of another origin is refused".to_string());
    }
    if let Some(token) = &guard.token {
        if !crate::auth::bearer_from(headers).is_some_and(|given| token.matches(given)) {
            return unauthorized();
        }
    }
    let reads = matches!(*request.method(), Method::GET | Method::HEAD);
    let peer = request.extensions().get::<ConnectInfo<SocketAddr>>();
    if !reads && !peer.is_some_and(|ConnectInfo(peer)| peer.ip().is_loopback()) {
        return forbidden("a pool change is only permitted from localhost".to_string());
    }
    next.run(request).await
}

fn forbidden(message: String) -> Response {
    tracing::warn!("pool assignments: {message}");
    (StatusCode::FORBIDDEN, Json(ErrorResponse::new(message))).into_response()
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
    let done = tokio::task::spawn_blocking(move || {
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
        (status = 403, description = "Not called from localhost, by a page of another origin, or under a `Host` the server doesn't answer for", body = ErrorResponse),
        (status = 404, description = "No repo has this slug", body = ErrorResponse),
        (status = 500, description = "Internal error", body = ErrorResponse),
    ),
    tag = "pools",
    extensions(("x-localhost-only" = json!(true))),
)]
/// Choose the pool in which a workflow's runs take their places.
///
/// For the runs that start from now on. Only requests from localhost are accepted. Same as
/// `conductor queue pool assign`.
pub async fn assign(
    State(state): State<AppState>,
    body: Bytes,
) -> Result<Json<Assigned>, ApiError> {
    let asked = serde_json::from_slice::<PoolAssignRequest>(&body).map_err(|e| {
        ApiError::Core(ConductorError::InvalidInput(format!(
            "invalid request body: {e}"
        )))
    })?;
    let request = AssignRequest {
        workflow: asked.workflow,
        pool: asked.pool,
        repo: asked.repo,
        runs: asked.runs.unwrap_or(RunsChoice::Outside),
        capacity: asked.capacity,
        for_: asked.for_,
    };
    // No event from here on either: the assignment watcher sends `pools_changed`.
    on_db(&state, move |conn, config| {
        assignments::assign(conn, &config.queue, &request, chrono::Utc::now())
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
        (status = 400, description = "Nothing changed: the query is malformed, or the workflow can't be one",
            content((ErrorResponse = "application/json"), (String = "text/plain"))),
        (status = 403, description = "Not called from localhost, by a page of another origin, or under a `Host` the server doesn't answer for", body = ErrorResponse),
        (status = 404, description = "No repo has this slug", body = ErrorResponse),
        (status = 500, description = "Internal error", body = ErrorResponse),
    ),
    tag = "pools",
    extensions(("x-localhost-only" = json!(true))),
)]
/// Remove a live assignment, so that the config's or the built-in one counts again.
///
/// Only requests from localhost are accepted. Same as `conductor queue pool unassign`.
pub async fn unassign(
    State(state): State<AppState>,
    Query(query): Query<PoolUnassignQuery>,
) -> Result<Json<Unassigned>, ApiError> {
    on_db(&state, move |conn, config| {
        let runs = query.runs.unwrap_or(RunsChoice::All);
        let repo = query.repo.as_deref();
        let now = chrono::Utc::now();
        assignments::unassign(conn, &config.queue, &query.workflow, repo, runs, now)
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn guard(bind: &str, hosts: &[&str]) -> Guard {
        let hosts: Vec<String> = hosts.iter().map(|host| host.to_string()).collect();
        Guard {
            hosts: host_names(bind.parse().unwrap(), &hosts)
                .filter_map(|host| HostName::parse(&host))
                .collect(),
            origins: localhost_origins(3000),
            token: None,
        }
    }

    fn allows(guard: &Guard, uri: &str, hosts: &[&'static str]) -> bool {
        let mut headers = HeaderMap::new();
        for host in hosts {
            headers.append(header::HOST, HeaderValue::from_static(host));
        }
        guard.allows_host(&uri.parse().unwrap(), &headers)
    }

    /// The cases of runkon's own check, which stands in front of `/api/pools`.
    #[test]
    fn only_listed_hosts_are_allowed() {
        let guard = guard("127.0.0.1", &["mac.example.ts.net", "only.example:8443"]);
        for host in [
            "localhost",
            "LOCALHOST:3000",
            "127.0.0.1:1",
            "[::1]:3000",
            "Mac.Example.TS.net",
            "mac.example.ts.net:443",
            "only.example:8443",
        ] {
            assert!(allows(&guard, "/x", &[host]), "{host}");
        }
        for host in [
            "",
            "evil.example",
            "localhost.evil.example",
            "only.example",
            "only.example:1",
            "localhost:",
            "localhost:+80",
            "me@localhost",
            "localhost/x",
        ] {
            assert!(!allows(&guard, "/x", &[host]), "{host}");
        }
    }

    #[test]
    fn every_host_a_request_names_must_be_allowed() {
        let guard = guard("127.0.0.1", &[]);
        assert!(!allows(&guard, "/x", &[]), "none is named");
        assert!(!allows(&guard, "/x", &["localhost", "localhost"]));
        assert!(allows(&guard, "http://localhost/x", &[]));
        assert!(!allows(&guard, "http://evil.example/x", &["localhost"]));
        assert!(!allows(&guard, "http://localhost/x", &["evil.example"]));
    }

    #[test]
    fn a_single_bind_address_is_a_host_and_a_wildcard_is_none() {
        assert!(allows(&guard("10.0.0.5", &[]), "/x", &["10.0.0.5:3000"]));
        assert!(allows(&guard("fd00::5", &[]), "/x", &["[fd00::5]:3000"]));
        assert!(!allows(&guard("0.0.0.0", &[]), "/x", &["10.0.0.5:3000"]));
        assert!(!allows(&guard("0.0.0.0", &[]), "/x", &["0.0.0.0"]));
    }
}
