//! The checks in front of every route (#4051): the token, the `Host` and the `Origin`.
//!
//! A page on an attacker's domain whose name DNS rebinding points at 127.0.0.1 is same-origin to
//! the browser, so CORS doesn't apply to it: without a check of `Host` it could read every
//! response. So every route, `/health` included, answers only under this machine's names, the
//! Tailscale names and `[web] hosts`, whether or not a token is configured. A write by a page of
//! another origin is refused too: CORS only stops a page reading a response, and a "simple" POST
//! is still sent and run.
//!
//! Both checks are runkon-http's [`RequestChecks`], built from the same [`HttpConfig`] as the pool
//! routes ([`crate::pools::http_config`]). Conductor only rewords a `foreign_host` refusal, to name
//! the setting that allows the host.

use axum::body::{to_bytes, Body};
use axum::extract::Request;
use axum::http::{header, HeaderMap, Method, StatusCode, Uri};
use axum::middleware::{self, Next};
use axum::response::Response;
use axum::Router;
use runkon_http::{ErrorBody, HttpConfig, RequestChecks};
use tower_http::cors::CorsLayer;
use tower_http::trace::TraceLayer;

use crate::auth::with_auth;
use crate::origin::localhost_origins;

/// `router` with the layers the server serves it with, innermost first: the token check, then
/// runkon-http's Host and Origin checks (`RequestChecks` from `config`), with conductor's
/// `[web] hosts` message on a `foreign_host` refusal, then CORS for the localhost origins on
/// `port`, outermost so a preflight is answered without the token.
pub fn with_checks<S>(
    router: Router<S>,
    config: &HttpConfig,
    token: Option<String>,
    port: u16,
) -> Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    with_auth(router, token)
        .layer(RequestChecks::new(config))
        .layer(middleware::from_fn(explain_foreign_host))
        .layer(TraceLayer::new_for_http())
        .layer(cors(port))
}

/// CORS for the pages the server on `port` serves.
fn cors(port: u16) -> CorsLayer {
    CorsLayer::new()
        .allow_origin(localhost_origins(port))
        .allow_methods([Method::GET, Method::POST, Method::PUT, Method::DELETE])
        .allow_headers([header::CONTENT_TYPE, header::AUTHORIZATION])
}

/// The host the request names.
pub(crate) fn host_of(uri: &Uri, headers: &HeaderMap) -> Option<String> {
    match headers.get(header::HOST) {
        Some(host) => Some(String::from_utf8_lossy(host.as_bytes()).into_owned()),
        None => uri.authority().map(|authority| authority.to_string()),
    }
}

pub(crate) fn foreign_host_message(host: &str) -> String {
    format!(
        "this server doesn't answer for the host {host:?}: add it to `[web] hosts` in conductor's \
         config.toml and restart conductor-web"
    )
}

/// The largest refusal read, in bytes. The host it names is as long as a header may be.
const REFUSAL_LIMIT: usize = 64 * 1024;

/// Middleware: a `foreign_host` refusal gets a message that says how to allow the host, which
/// runkon can't know. It decides nothing: every other response passes unchanged.
async fn explain_foreign_host(request: Request, next: Next) -> Response {
    let host = host_of(request.uri(), request.headers()).unwrap_or_default();
    let response = next.run(request).await;
    if response.status() != StatusCode::FORBIDDEN {
        return response;
    }
    let (mut parts, body) = response.into_parts();
    let Ok(bytes) = to_bytes(body, REFUSAL_LIMIT).await else {
        return Response::from_parts(parts, Body::empty());
    };
    let error = serde_json::from_slice::<ErrorBody>(&bytes).ok();
    let Some(mut error) = error.filter(|error| error.code == "foreign_host") else {
        return Response::from_parts(parts, Body::from(bytes));
    };
    tracing::warn!("refused a request under the host {host:?}");
    error.message = foreign_host_message(&host);
    match serde_json::to_vec(&error) {
        Ok(json) => {
            parts.headers.remove(header::CONTENT_LENGTH);
            Response::from_parts(parts, Body::from(json))
        }
        Err(_) => Response::from_parts(parts, Body::from(bytes)),
    }
}
