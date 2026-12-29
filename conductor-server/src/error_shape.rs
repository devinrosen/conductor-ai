//! One shape for the errors that axum answers itself on conductor's own routes (#4626).
//!
//! A handler's errors are an [`ErrorResponse`] already. axum answers some errors before a handler
//! runs: a body, query or path value it can't read, in plain text, and a method the path doesn't
//! have (405), with an empty body. [`shape_errors`] gives those the same body, with the status
//! and the text they have, and keeps every header, `Allow` included.
//!
//! [`with_error_shape`] puts it on a router of conductor's own routes, never on runkon's: theirs
//! answer runkon's own errors, unchanged.

use std::collections::HashMap;
use std::sync::OnceLock;

use axum::body::to_bytes;
use axum::extract::{MatchedPath, Request};
use axum::http::{header, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::{Json, Router};
use utoipa::OpenApi;

use crate::error::{code_for_status, ErrorResponse};
use crate::openapi::ApiDoc;

/// The largest error text read, in bytes. axum's are a line.
const TEXT_LIMIT: usize = 64 * 1024;

/// `router` with [`shape_errors`] around each of its routes, and around each route's answer to a
/// method it doesn't have.
pub(crate) fn with_error_shape<S>(router: Router<S>) -> Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    router.layer(middleware::from_fn(shape_errors))
}

/// Middleware: an error answer that isn't JSON becomes an [`ErrorResponse`] with the same status.
/// Its message is the text of the answer, or for a 405 which methods the path has. A 401 stays
/// as it is, without a body.
pub(crate) async fn shape_errors(request: Request, next: Next) -> Response {
    let method = request.method().clone();
    let path = request.uri().path().to_string();
    let route = request
        .extensions()
        .get::<MatchedPath>()
        .map(|route| route.as_str().to_string());
    let response = next.run(request).await;
    let status = response.status();
    if (!status.is_client_error() && !status.is_server_error())
        || status == StatusCode::UNAUTHORIZED
        || is_json(&response)
    {
        return response;
    }
    let (mut parts, body) = response.into_parts();
    let message = if status == StatusCode::METHOD_NOT_ALLOWED {
        method_not_allowed(&method, &path, route.as_deref())
    } else {
        let text = match to_bytes(body, TEXT_LIMIT).await {
            Ok(bytes) => String::from_utf8_lossy(&bytes).trim().to_string(),
            Err(error) => {
                tracing::warn!("couldn't read the {status} answer to {method} {path}: {error}");
                String::new()
            }
        };
        if text.is_empty() {
            status
                .canonical_reason()
                .unwrap_or(status.as_str())
                .to_string()
        } else {
            text
        }
    };
    tracing::warn!(
        "{method} {path}: {} ({}): {message}",
        status.as_u16(),
        code_for_status(status)
    );
    parts.headers.remove(header::CONTENT_TYPE);
    parts.headers.remove(header::CONTENT_LENGTH);
    (parts, Json(ErrorResponse::for_status(status, message))).into_response()
}

fn is_json(response: &Response) -> bool {
    response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with("application/json"))
}

/// The message of a 405: `PUT isn't allowed on /api/repos. Allowed: GET, HEAD.`
///
/// axum adds the `Allow` header only after this middleware has run, so the methods come from the
/// OpenAPI document's entry for `route`, which lists every method conductor's routes have. A route
/// it doesn't have gets the message without them.
fn method_not_allowed(method: &Method, path: &str, route: Option<&str>) -> String {
    match route.and_then(|route| route_methods().get(route)) {
        Some(allowed) => format!(
            "{method} isn't allowed on {path}. Allowed: {}.",
            allowed.join(", ")
        ),
        None => format!("{method} isn't allowed on {path}."),
    }
}

/// The methods each documented path has, as `Allow` names them: `HEAD` beside `GET`, as axum
/// answers it.
fn route_methods() -> &'static HashMap<String, Vec<&'static str>> {
    static METHODS: OnceLock<HashMap<String, Vec<&'static str>>> = OnceLock::new();
    METHODS.get_or_init(|| {
        let doc = match serde_json::to_value(ApiDoc::openapi()) {
            Ok(doc) => doc,
            Err(error) => {
                tracing::warn!("couldn't read the OpenAPI document's paths: {error}");
                return HashMap::new();
            }
        };
        let Some(paths) = doc["paths"].as_object() else {
            return HashMap::new();
        };
        paths
            .iter()
            .map(|(path, operations)| {
                let has = |method: &str| operations.get(method).is_some();
                let allowed = [
                    ("get", "GET"),
                    ("head", "HEAD"),
                    ("post", "POST"),
                    ("put", "PUT"),
                    ("patch", "PATCH"),
                    ("delete", "DELETE"),
                ]
                .into_iter()
                .filter(|(key, _)| has(key) || (*key == "head" && has("get")))
                .map(|(_, name)| name)
                .collect();
                (path.clone(), allowed)
            })
            .collect()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::extract::{DefaultBodyLimit, Path, Query};
    use axum::routing::{get, post};
    use serde::Deserialize;
    use serde_json::{json, Value};
    use tower::ServiceExt;

    #[derive(Debug, Deserialize)]
    #[allow(dead_code)]
    struct Token {
        token: String,
    }

    #[derive(Debug, Deserialize)]
    #[allow(dead_code)]
    struct Limit {
        limit: Option<u32>,
    }

    /// `/api/repos` as conductor has it (GET only), and routes that read a body, a query and a
    /// path value, each wrapped as conductor's routes are.
    fn app() -> Router {
        with_error_shape(
            Router::new()
                .route("/api/repos", get(|| async { "[]" }))
                .route(
                    "/body",
                    post(|Json(_): Json<Token>| async { "ok" }).layer(DefaultBodyLimit::max(16)),
                )
                .route("/query", get(|Query(_): Query<Limit>| async { "ok" }))
                .route("/path/{n}", get(|Path(_): Path<u32>| async { "ok" }))
                .route(
                    "/json-error",
                    get(|| async {
                        (
                            StatusCode::CONFLICT,
                            [(header::CONTENT_TYPE, "application/json")],
                            r#"{"code":"x"}"#,
                        )
                    }),
                )
                .route("/unauthorized", get(|| async { StatusCode::UNAUTHORIZED })),
        )
    }

    async fn send(
        request: axum::http::Request<Body>,
    ) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
        let response = app().oneshot(request).await.unwrap();
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, headers, bytes.to_vec())
    }

    fn post_body(content_type: Option<&str>, body: &str) -> axum::http::Request<Body> {
        let mut request = axum::http::Request::post("/body");
        if let Some(content_type) = content_type {
            request = request.header(header::CONTENT_TYPE, content_type);
        }
        request.body(Body::from(body.to_string())).unwrap()
    }

    fn get_uri(uri: &str) -> axum::http::Request<Body> {
        axum::http::Request::get(uri).body(Body::empty()).unwrap()
    }

    /// The whole body of an error whose code is its status's.
    fn shaped(code: &str, message: &str) -> Value {
        json!({"code": code, "message": message, "ids": [], "error": message})
    }

    async fn assert_shaped(
        request: axum::http::Request<Body>,
        status: StatusCode,
        code: &str,
        message: &str,
    ) {
        let (given, headers, bytes) = send(request).await;
        assert_eq!(given, status, "{}", String::from_utf8_lossy(&bytes));
        assert_eq!(headers[header::CONTENT_TYPE], "application/json");
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body, shaped(code, message));
    }

    #[tokio::test]
    async fn a_wrong_method_is_a_405_that_names_the_methods_and_keeps_allow() {
        let request = axum::http::Request::put("/api/repos")
            .body(Body::empty())
            .unwrap();
        let (status, headers, bytes) = send(request).await;
        assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
        assert_eq!(headers[header::ALLOW], "GET,HEAD");
        assert_eq!(headers[header::CONTENT_TYPE], "application/json");
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            body,
            shaped(
                "method_not_allowed",
                "PUT isn't allowed on /api/repos. Allowed: GET, HEAD."
            )
        );
    }

    #[tokio::test]
    async fn broken_json_is_a_400() {
        assert_shaped(
            post_body(Some("application/json"), "{"),
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "Failed to parse the request body as JSON: EOF while parsing an object at line 1 column 1",
        )
        .await;
    }

    #[tokio::test]
    async fn a_body_too_large_is_a_413() {
        assert_shaped(
            post_body(
                Some("application/json"),
                &format!(r#"{{"token":"{}"}}"#, "x".repeat(64)),
            ),
            StatusCode::PAYLOAD_TOO_LARGE,
            "invalid_request",
            "Failed to buffer the request body: length limit exceeded",
        )
        .await;
    }

    #[tokio::test]
    async fn another_content_type_is_a_415() {
        assert_shaped(
            post_body(None, "{}"),
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "invalid_request",
            "Expected request with `Content-Type: application/json`",
        )
        .await;
    }

    #[tokio::test]
    async fn json_of_the_wrong_shape_is_a_422() {
        assert_shaped(
            post_body(Some("application/json"), "{}"),
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_request",
            "Failed to deserialize the JSON body into the target type: missing field `token` at line 1 column 2",
        )
        .await;
    }

    #[tokio::test]
    async fn a_query_that_cant_be_read_is_a_400() {
        let (status, _, bytes) = send(get_uri("/query?limit=many")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        let message = body["message"].as_str().unwrap();
        assert!(
            message.starts_with("Failed to deserialize query string"),
            "{message}"
        );
        assert_eq!(body, shaped("invalid_request", message));
    }

    #[tokio::test]
    async fn a_path_value_that_cant_be_read_is_a_400() {
        let (status, _, bytes) = send(get_uri("/path/many")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        let message = body["message"].as_str().unwrap();
        assert!(message.starts_with("Invalid URL"), "{message}");
        assert_eq!(body, shaped("invalid_request", message));
    }

    #[tokio::test]
    async fn a_json_error_passes_unchanged() {
        let (status, _, bytes) = send(get_uri("/json-error")).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(bytes, br#"{"code":"x"}"#);
    }

    #[tokio::test]
    async fn a_401_stays_without_a_body() {
        let (status, headers, bytes) = send(get_uri("/unauthorized")).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert!(headers.get(header::CONTENT_TYPE).is_none());
        assert!(bytes.is_empty());
    }

    #[tokio::test]
    async fn a_success_passes_unchanged() {
        let (status, _, bytes) = send(get_uri("/api/repos")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(bytes, b"[]");
    }
}
