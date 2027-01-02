//! Helpers the test binaries share: fetching an answer as the server sent it, gzipped or not (#4505).

/// A client that unpacks nothing itself, so a test sees the bytes as they were sent.
pub fn raw_client() -> reqwest::Client {
    reqwest::Client::builder().no_gzip().build().unwrap()
}

/// `url` with `Accept-Encoding: gzip` when `gzip`: its `Content-Encoding` and its body as sent.
pub async fn get_raw(
    client: &reqwest::Client,
    url: &str,
    gzip: bool,
) -> (Option<String>, axum::body::Bytes) {
    let mut request = client.get(url);
    if gzip {
        request = request.header("accept-encoding", "gzip");
    }
    let resp = request.send().await.unwrap();
    assert_eq!(resp.status(), 200, "{url}");
    let encoding = resp
        .headers()
        .get("content-encoding")
        .map(|value| value.to_str().unwrap().to_string());
    (encoding, resp.bytes().await.unwrap())
}

pub fn gunzip(bytes: &[u8]) -> Vec<u8> {
    use std::io::Read as _;
    let mut plain = Vec::new();
    flate2::read::GzDecoder::new(bytes)
        .read_to_end(&mut plain)
        .unwrap();
    plain
}

/// The key check over the database file `db`. With `token`, the token is a key first, as the
/// server stores it at its start: then every caller needs a key.
pub fn key_check(
    db: &std::path::Path,
    token: Option<&str>,
) -> std::sync::Arc<conductor_server::auth::KeyCheck> {
    if let Some(token) = token {
        conductor_core::test_helpers::adopt_token_key(db, token);
    }
    conductor_server::auth::KeyCheck::open(db).unwrap()
}

/// The whole body of an error of conductor's own routes, for the tests to compare with.
pub fn error_body(code: &str, message: &str) -> serde_json::Value {
    serde_json::json!({"code": code, "message": message, "ids": [], "error": message})
}

/// The body of the 401 of a server that never had a key.
pub fn no_key_body() -> serde_json::Value {
    use conductor_server::auth::{NO_KEY_MESSAGE, SERVER_HAS_NO_KEY};
    error_body(SERVER_HAS_NO_KEY, NO_KEY_MESSAGE)
}

/// The answer of `app` to `method uri` from `peer` (none: nothing says where it comes from), with
/// `headers` (the `Host` among them) and `body` as JSON if any.
pub async fn send_request(
    app: &axum::Router,
    method: &str,
    uri: &str,
    peer: Option<std::net::SocketAddr>,
    headers: &[(&str, &str)],
    body: Option<&str>,
) -> axum::response::Response {
    use tower::ServiceExt as _;

    let mut request = axum::http::Request::builder().method(method).uri(uri);
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let body = match body {
        Some(body) => {
            request = request.header("content-type", "application/json");
            axum::body::Body::from(body.to_string())
        }
        None => axum::body::Body::empty(),
    };
    let mut request = request.body(body).unwrap();
    if let Some(peer) = peer {
        request
            .extensions_mut()
            .insert(axum::extract::ConnectInfo(peer));
    }
    app.clone().oneshot(request).await.unwrap()
}

/// Assert that `response` is the 401 of a server without a key, in full: the status, the
/// `WWW-Authenticate: Bearer` header and the body. `case` names it.
pub async fn assert_no_key_refusal(response: axum::response::Response, case: &str) {
    use http_body_util::BodyExt as _;

    assert_eq!(response.status(), 401, "{case}");
    assert_eq!(response.headers()["www-authenticate"], "Bearer", "{case}");
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let body: serde_json::Value = serde_json::from_slice(&bytes)
        .unwrap_or_else(|e| panic!("{case}: {e}: {}", String::from_utf8_lossy(&bytes)));
    assert_eq!(body, no_key_body(), "{case}");
}
