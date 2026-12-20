//! The localhost origins, and the refusal of cross-origin browser writes.
//!
//! CORS only stops a page reading a response: a "simple" POST (no body, or a `text/plain` body)
//! from any page open in a browser on this machine is still sent and run. So every request other
//! than GET, HEAD or OPTIONS is refused with a 403 when its `Origin` header is present and isn't
//! one of the localhost origins CORS allows, or when `Sec-Fetch-Site` is `cross-site`. A request
//! with neither header (the iPhone app, `curl`, the CLI) passes unchanged. The check applies
//! whether or not a bearer token is configured.

use std::sync::Arc;

use axum::extract::{Request, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::{Json, Router};

use crate::error::ErrorResponse;

/// The origins a browser page served by this server on `port` sends: CORS allows these, and the
/// cross-origin check lets writes from them through.
pub fn localhost_origins(port: u16) -> Vec<HeaderValue> {
    vec![
        format!("http://localhost:{port}")
            .parse()
            .expect("localhost CORS origin is always valid for a u16 port"),
        format!("http://127.0.0.1:{port}")
            .parse()
            .expect("localhost CORS origin is always valid for a u16 port"),
    ]
}

/// Whether a request with this method and these headers is a cross-origin browser write.
/// GET, HEAD and OPTIONS always pass. Any other method is refused when `Origin` is present and
/// not exactly one of `allowed` (`null` included), or when `Sec-Fetch-Site` is `cross-site`.
pub(crate) fn is_refused(method: &Method, headers: &HeaderMap, allowed: &[HeaderValue]) -> bool {
    if matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS) {
        return false;
    }
    if let Some(origin) = headers.get(header::ORIGIN) {
        if !allowed.iter().any(|a| a.as_bytes() == origin.as_bytes()) {
            return true;
        }
    }
    headers
        .get("sec-fetch-site")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("cross-site"))
}

/// Middleware: refuse a cross-origin browser write with a 403 and the usual JSON error body.
async fn refuse_cross_origin(
    State(allowed): State<Arc<Vec<HeaderValue>>>,
    req: Request,
    next: Next,
) -> Response {
    if !is_refused(req.method(), req.headers(), &allowed) {
        return next.run(req).await;
    }
    let origin = req
        .headers()
        .get(header::ORIGIN)
        .map(|v| String::from_utf8_lossy(v.as_bytes()).into_owned());
    tracing::warn!(
        method = %req.method(),
        path = %req.uri().path(),
        origin = ?origin,
        "refused a cross-origin write"
    );
    (
        StatusCode::FORBIDDEN,
        Json(ErrorResponse::new(
            "cross-origin request refused: a write must come from a localhost origin or carry \
             no Origin header"
                .to_string(),
        )),
    )
        .into_response()
}

/// `router` with the cross-origin write check in front of all of it, the Swagger routes and the
/// fallback included. `allowed` is the CORS origin list, `localhost_origins(port)`.
pub fn with_origin_check<S>(router: Router<S>, allowed: Vec<HeaderValue>) -> Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    router.layer(middleware::from_fn_with_state(
        Arc::new(allowed),
        refuse_cross_origin,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::routing::post;
    use tower::ServiceExt;

    fn headers(pairs: &[(&'static str, &'static str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (name, value) in pairs {
            map.insert(*name, HeaderValue::from_static(value));
        }
        map
    }

    fn refused(method: Method, pairs: &[(&'static str, &'static str)]) -> bool {
        is_refused(&method, &headers(pairs), &localhost_origins(3000))
    }

    #[test]
    fn localhost_origins_are_both_hosts_on_the_port() {
        assert_eq!(
            localhost_origins(3000),
            vec![
                HeaderValue::from_static("http://localhost:3000"),
                HeaderValue::from_static("http://127.0.0.1:3000"),
            ]
        );
    }

    #[test]
    fn no_headers_pass() {
        assert!(!refused(Method::POST, &[]));
        assert!(!refused(Method::DELETE, &[]));
    }

    #[test]
    fn allowed_origins_pass() {
        assert!(!refused(
            Method::POST,
            &[("origin", "http://localhost:3000")]
        ));
        assert!(!refused(
            Method::POST,
            &[("origin", "http://127.0.0.1:3000")]
        ));
    }

    #[test]
    fn foreign_origins_are_refused() {
        for origin in [
            "https://example.com",
            "null",
            "http://localhost:3001",
            "http://localhost:3000/",
            "HTTP://LOCALHOST:3000",
        ] {
            let mut map = HeaderMap::new();
            map.insert(header::ORIGIN, HeaderValue::from_str(origin).unwrap());
            assert!(
                is_refused(&Method::POST, &map, &localhost_origins(3000)),
                "{origin}"
            );
        }
    }

    #[test]
    fn cross_site_fetch_is_refused_in_any_case() {
        assert!(refused(Method::POST, &[("sec-fetch-site", "cross-site")]));
        assert!(refused(Method::POST, &[("sec-fetch-site", " Cross-Site ")]));
        assert!(refused(
            Method::POST,
            &[
                ("origin", "http://localhost:3000"),
                ("sec-fetch-site", "cross-site"),
            ]
        ));
    }

    #[test]
    fn other_fetch_sites_pass() {
        for site in ["same-origin", "same-site", "none"] {
            assert!(
                !refused(Method::POST, &[("sec-fetch-site", site)]),
                "{site}"
            );
        }
    }

    #[test]
    fn reads_and_preflights_always_pass() {
        let pairs = [
            ("origin", "https://example.com"),
            ("sec-fetch-site", "cross-site"),
        ];
        for method in [Method::GET, Method::HEAD, Method::OPTIONS] {
            assert!(!refused(method.clone(), &pairs), "{method}");
        }
    }

    #[tokio::test]
    async fn middleware_answers_403_with_json_error() {
        let app = with_origin_check(
            Router::new().route("/api/x", post(|| async { "ok" })),
            localhost_origins(3000),
        );
        let req = axum::http::Request::builder()
            .method(Method::POST)
            .uri("/api/x")
            .header(header::ORIGIN, "https://example.com")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let error = json["error"].as_str().unwrap();
        assert!(error.starts_with("cross-origin request refused"), "{error}");
    }
}
