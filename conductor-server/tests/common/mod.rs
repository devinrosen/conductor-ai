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
