//! The checks in front of every route (#4051): the token, the `Host` and the `Origin`.
//!
//! A page on an attacker's domain whose name DNS rebinding points at 127.0.0.1 is same-origin to
//! the browser, so CORS doesn't apply to it: without a check of `Host` it could read every
//! response. So every route, `/health` included, answers only under this machine's names, the
//! Tailscale names and `[server] hosts`, whether or not a token is configured. A write by a page of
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
use std::sync::Arc;
use tower_http::cors::CorsLayer;
use tower_http::trace::TraceLayer;

use crate::auth::with_auth;
use crate::origin::localhost_origins;
use crate::timings::Timings;

/// `router` with the layers the server serves it with, innermost first: the token check, then
/// runkon-http's Host and Origin checks (`RequestChecks` from `config`), with conductor's
/// `[server] hosts` message on a `foreign_host` refusal, then the measuring of each request into
/// `timings` (outside the checks, so a refusal is measured too), then CORS for the localhost
/// origins on `port`, outermost so a preflight is answered without the token.
pub fn with_checks<S>(
    router: Router<S>,
    config: &HttpConfig,
    token: Option<String>,
    port: u16,
    timings: Arc<Timings>,
) -> Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    with_auth(router, token)
        .layer(RequestChecks::new(config))
        .layer(middleware::from_fn(explain_foreign_host))
        .layer(middleware::from_fn_with_state(
            timings,
            crate::timings::middleware::measure,
        ))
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
        "this server doesn't answer for the host {host:?}: add it to `[server] hosts` in \
         conductor's config.toml and restart the server (`conductor server run`)"
    )
}

/// The largest refusal read, in bytes. The host it names is as long as a header may be.
const REFUSAL_LIMIT: usize = 64 * 1024;

/// Middleware: logs every refusal runkon's checks make, and gives a `foreign_host` refusal a
/// message that says how to allow the host, which runkon can't know. It decides nothing: every
/// other response passes unchanged.
async fn explain_foreign_host(request: Request, next: Next) -> Response {
    let host = host_of(request.uri(), request.headers()).unwrap_or_default();
    let method = request.method().clone();
    let path = request.uri().path().to_string();
    let origin = request
        .headers()
        .get(header::ORIGIN)
        .map(|origin| String::from_utf8_lossy(origin.as_bytes()).into_owned());
    let response = next.run(request).await;
    if response.status() != StatusCode::FORBIDDEN {
        return response;
    }
    let is_json = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with("application/json"));
    if !is_json {
        return response;
    }
    let (mut parts, body) = response.into_parts();
    let bytes = match to_bytes(body, REFUSAL_LIMIT).await {
        Ok(bytes) => bytes,
        Err(error) => {
            tracing::warn!("couldn't read a 403 answer to {method} {path}: {error}");
            // The body is gone, so say so rather than keep a length that no longer fits.
            parts.headers.remove(header::CONTENT_LENGTH);
            return Response::from_parts(
                parts,
                Body::from(r#"{"code":"forbidden","message":"forbidden"}"#),
            );
        }
    };
    let Some(mut error) = serde_json::from_slice::<ErrorBody>(&bytes).ok() else {
        return Response::from_parts(parts, Body::from(bytes));
    };
    tracing::warn!(
        "refused {method} {path} ({}): host {host:?}, origin {origin:?}",
        error.code
    );
    if error.code != "foreign_host" {
        return Response::from_parts(parts, Body::from(bytes));
    }
    error.message = foreign_host_message(&host);
    match serde_json::to_vec(&error) {
        Ok(json) => {
            parts.headers.remove(header::CONTENT_LENGTH);
            Response::from_parts(parts, Body::from(json))
        }
        Err(error) => {
            tracing::warn!("couldn't write the foreign_host answer to {method} {path}: {error}");
            Response::from_parts(parts, Body::from(bytes))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::routing::get;
    use tower::ServiceExt;

    async fn forbidden_with(body: String) -> Response {
        let app = Router::new()
            .route(
                "/",
                get(move || {
                    let body = body.clone();
                    async move {
                        (
                            StatusCode::FORBIDDEN,
                            [(header::CONTENT_TYPE, "application/json")],
                            body,
                        )
                    }
                }),
            )
            .layer(middleware::from_fn(explain_foreign_host));
        app.oneshot(Request::get("/").body(Body::empty()).unwrap())
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn an_unreadable_refusal_gets_a_short_json_body_and_no_stale_length() {
        let resp = forbidden_with("x".repeat(REFUSAL_LIMIT + 1)).await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        // The router may set a length for the new body, but never keep the old one.
        let length = resp
            .headers()
            .get(header::CONTENT_LENGTH)
            .map(|value| value.to_str().unwrap().parse::<usize>().unwrap());
        let bytes = to_bytes(resp.into_body(), REFUSAL_LIMIT).await.unwrap();
        if let Some(length) = length {
            assert_eq!(length, bytes.len());
        }
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["code"], "forbidden");
    }

    #[tokio::test]
    async fn other_refusals_pass_unchanged() {
        let original = r#"{"code":"foreign_origin","message":"nope"}"#;
        let resp = forbidden_with(original.to_string()).await;
        let bytes = to_bytes(resp.into_body(), REFUSAL_LIMIT).await.unwrap();
        assert_eq!(&bytes[..], original.as_bytes());
    }
}
