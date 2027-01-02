//! The server keys' check in front of every route, and the startup check of the bind address.
//!
//! Every route but `/health`, the Swagger routes and the fallback included, looks up the
//! `Authorization: Bearer` value among the server keys ([`conductor_core::server_keys::check`]) on
//! each request, so a key made or revoked counts at the next one. Once the server has ever had a
//! key, a revoked one included, a request without a key in use gets an empty 401 with
//! `WWW-Authenticate: Bearer`; so does one whose keys can't be read. The caller ([`Access`]) goes
//! into the request's extensions.
//!
//! A server that never had a key (and no old token, which its start stores as a key) takes no
//! change from anyone, and answers a read only from its own machine ([`from_this_machine`]):
//! anything else gets a 401 with `WWW-Authenticate: Bearer`, the API's error body and the code
//! [`SERVER_HAS_NO_KEY`]. The rule is here, so it covers every route, runkon's pool and queue
//! routes and `/api/events` included.
//!
//! The one rule of the roles is here too, so it covers every route, runkon's pool and queue
//! routes included: a `machine` key may only read (`GET`, and `HEAD`, which the GET handler
//! answers). Any other method needs a `person` key; a `machine` key gets a 403 with the API's
//! error body and the code [`ROLE_NOT_ALLOWED`].
//!
//! The old server token is one of the keys: the server stores it at its start
//! ([`conductor_core::server_keys::adopt_token`]).

use std::net::{IpAddr, SocketAddr};
use std::path::Path;
use std::sync::{Arc, Mutex};

use axum::extract::{ConnectInfo, Request, State};
use axum::http::{header, Extensions, HeaderMap, HeaderValue, Method, StatusCode, Uri};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::Router;
use conductor_core::server_keys::{self, Access, KeyHolder, KeyRole};
use rusqlite::Connection;

/// What the server logs at its start, at `WARN`, while it has never had a key.
pub const NO_KEY_WARNING: &str = "no server key: the server takes no changes, and answers reads \
    only from this machine. Make the first one with `conductor server key create <name>`";

/// The lookup of a request's key, on a connection of its own, so that it never waits for the
/// shared one behind the API.
///
/// The digest of the presented value is looked up through the table's unique index: the time
/// that takes depends on the digest, not on how much of a key matches, so no comparison in
/// constant time is needed for a key of 256 random bits.
pub struct KeyCheck {
    conn: Mutex<Connection>,
}

impl KeyCheck {
    /// The check over the database at `db`.
    pub fn open(db: &Path) -> conductor_core::error::Result<Arc<Self>> {
        let conn = conductor_core::db::open_database(db)?;
        Ok(Arc::new(KeyCheck {
            conn: Mutex::new(conn),
        }))
    }

    /// What the caller who presented `presented` may do. A failure to read the keys refuses
    /// it, and is logged (never the value presented).
    pub fn check(&self, presented: Option<&str>) -> Access {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        match server_keys::check(&conn, presented, chrono::Utc::now()) {
            Ok(access) => access,
            Err(e) => {
                tracing::error!("reading the server keys failed, so the request is refused: {e}");
                Access::Refused
            }
        }
    }

    /// The caller of a request: the one the check in front of every route put in `extensions`,
    /// else (a router served without [`with_auth`]) a lookup of the key in `headers`. A blocking
    /// read when it looks up. An [`Access::Open`] here was let through by that check (a read from
    /// this machine), or comes from a router served alone, which only tests do.
    pub(crate) fn caller_of(&self, headers: &HeaderMap, extensions: &Extensions) -> Access {
        match extensions.get::<Access>() {
            Some(access) => access.clone(),
            None => self.check(bearer_from(headers)),
        }
    }
}

/// The value of an `Authorization: Bearer <value>` header, the scheme in any case.
pub(crate) fn bearer_from(headers: &HeaderMap) -> Option<&str> {
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let (scheme, token) = value.trim().split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    Some(token.trim())
}

/// The code of the 403 for a `machine` key on a route that changes something.
pub const ROLE_NOT_ALLOWED: &str = "role_not_allowed";

/// Whether `method` only reads: `GET`, and `HEAD`, which the GET handler answers.
fn only_reads(method: &Method) -> bool {
    *method == Method::GET || *method == Method::HEAD
}

/// Whether the role of `holder` lets it call `method`: a `person` key anything, a `machine` key
/// only a read.
fn role_allows(holder: &KeyHolder, method: &Method) -> bool {
    match holder.role {
        KeyRole::Person => true,
        KeyRole::Machine => only_reads(method),
    }
}

/// The 403 for the key named `name`, which may only read, on a route that changes something.
pub(crate) fn role_refused(name: &str) -> Response {
    let message = format!("The key {name:?} can only read. Use a person key for this.");
    let body = crate::error::ErrorResponse::new(ROLE_NOT_ALLOWED, message);
    (StatusCode::FORBIDDEN, axum::Json(body)).into_response()
}

/// The code of the 401 on a server that never had a key, for a change or a read from elsewhere.
pub const SERVER_HAS_NO_KEY: &str = "server_has_no_key";

/// What the 401 [`SERVER_HAS_NO_KEY`] says.
pub const NO_KEY_MESSAGE: &str = "This server has no key yet, so it takes no changes, and answers \
    only its own machine. Run `conductor server key create <name>` there and use that key.";

/// The headers a proxy adds, which make a request one from elsewhere.
const FORWARDING_HEADERS: [&str; 3] = ["forwarded", "x-forwarded-for", "x-forwarded-host"];

/// Whether a request comes from this machine: its peer is a loopback address, its `Host` (or,
/// without one, the authority of `uri`) is `localhost` or a loopback address, and it has no
/// `Forwarded`, `X-Forwarded-For` or `X-Forwarded-Host` header. Anything that can't be read
/// counts as elsewhere: this only ever refuses a caller, and no header lets one in.
pub(crate) fn from_this_machine(headers: &HeaderMap, uri: &Uri, peer: Option<SocketAddr>) -> bool {
    if !peer.is_some_and(|peer| peer.ip().is_loopback()) {
        return false;
    }
    if FORWARDING_HEADERS
        .iter()
        .any(|name| headers.contains_key(*name))
    {
        return false;
    }
    let host = match headers.get(header::HOST) {
        Some(value) => match value.to_str() {
            Ok(host) => host,
            Err(_) => return false,
        },
        None => match uri.authority() {
            Some(authority) => authority.host(),
            None => return false,
        },
    };
    is_loopback_host(host)
}

/// Whether `host`, with or without a port, is `localhost` (in any case) or a loopback address.
fn is_loopback_host(host: &str) -> bool {
    let host = host.trim();
    let name = if let Some(rest) = host.strip_prefix('[') {
        match rest.split_once(']') {
            Some((v6, after)) if after.is_empty() || after.starts_with(':') => v6,
            _ => return false,
        }
    } else {
        match host.rsplit_once(':') {
            // More than one colon without brackets: an IPv6 address without a port.
            Some((name, _)) if !name.contains(':') => name,
            Some(_) => host,
            None => host,
        }
    };
    name.eq_ignore_ascii_case("localhost")
        || name.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// The 401 of a server that never had a key: `WWW-Authenticate: Bearer` and the API's error body
/// with the code [`SERVER_HAS_NO_KEY`].
pub(crate) fn no_key_refused() -> Response {
    let body = crate::error::ErrorResponse::new(SERVER_HAS_NO_KEY, NO_KEY_MESSAGE.to_string());
    (
        StatusCode::UNAUTHORIZED,
        [(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"))],
        axum::Json(body),
    )
        .into_response()
}

pub(crate) fn unauthorized() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        [(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"))],
    )
        .into_response()
}

/// Middleware: refuse every request but `/health` that the keys don't let in, refuse a `machine`
/// key anything but a read, refuse on a server that never had a key every change and every read
/// from elsewhere, and put the caller of the others in the request's extensions.
pub async fn require_key(
    State(keys): State<Arc<KeyCheck>>,
    mut req: Request,
    next: Next,
) -> Response {
    if req.uri().path() == "/health" {
        return next.run(req).await;
    }
    let presented = bearer_from(req.headers()).map(str::to_string);
    let looked_up = crate::timings::spawn_blocking(move || keys.check(presented.as_deref())).await;
    let caller = match looked_up {
        Ok(Access::Refused) => return unauthorized(),
        Ok(caller) => caller,
        Err(e) => {
            tracing::error!("the server key check didn't finish, so the request is refused: {e}");
            return unauthorized();
        }
    };
    if let Access::Open = &caller {
        let peer = req
            .extensions()
            .get::<ConnectInfo<SocketAddr>>()
            .map(|ConnectInfo(peer)| *peer);
        let is_read = only_reads(req.method());
        if !is_read || !from_this_machine(req.headers(), req.uri(), peer) {
            tracing::warn!(
                method = %req.method(),
                path = req.uri().path(),
                "refused: the server has no key, so it takes no changes and answers only this \
                 machine"
            );
            return no_key_refused();
        }
    }
    if let Access::Key(holder) = &caller {
        if !role_allows(holder, req.method()) {
            tracing::warn!(
                method = %req.method(),
                path = req.uri().path(),
                key_name = holder.name.as_str(),
                "refused: a machine key may only read"
            );
            return role_refused(&holder.name);
        }
    }
    req.extensions_mut().insert(caller);
    next.run(req).await
}

/// `router` with the key check in front of all of it, the Swagger routes and the fallback
/// included.
pub fn with_auth<S>(router: Router<S>, keys: Arc<KeyCheck>) -> Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    router.layer(middleware::from_fn_with_state(keys, require_key))
}

/// What the startup check found about the bind address and whether callers are checked.
#[derive(Debug, PartialEq, Eq)]
pub enum BindCheck {
    /// Loopback, and the server has no key: nothing to say here (the start warns that it takes
    /// no changes).
    Ok,
    /// A non-loopback bind, and the server has no key: it takes no changes, and answers reads
    /// only from this machine, so other machines get nothing from it until it has one.
    WarnUnchecked,
    /// Callers are checked (a server token or a server key), and the bind is loopback.
    AuthOn,
    /// Callers are checked on a non-loopback plain-HTTP bind, allowed by `--allow-plain-http`.
    AuthOnPlainHttp,
}

impl BindCheck {
    /// Log what this check found. Never logs a token or key.
    pub fn log(&self, host: IpAddr) {
        match self {
            BindCheck::Ok => {}
            BindCheck::WarnUnchecked => tracing::warn!(
                host = %host,
                "the server is bound to a non-loopback address (--host or CONDUCTOR_HOST) and has \
                 no server key: it takes no changes, and answers reads only from this machine, so \
                 other machines get nothing from it. Make a key with `conductor server key create \
                 <name>` and put a TLS terminator (tailscale serve, Caddy) in front of this server, \
                 or use 127.0.0.1 (the default)."
            ),
            BindCheck::AuthOn => {
                tracing::info!("callers are checked: every route but /health needs a server key")
            }
            BindCheck::AuthOnPlainHttp => tracing::warn!(
                host = %host,
                "callers are checked, but --allow-plain-http serves the API over plain HTTP on a \
                 non-loopback address: a server key or token can be read off the network."
            ),
        }
    }
}

/// Check the bind address against whether callers are checked (a server token or a server key,
/// a revoked one included). Checked callers on a non-loopback plain-HTTP bind are refused unless
/// `allow_plain_http`, because their keys would cross the network in clear text.
pub fn check_bind(
    host: IpAddr,
    callers_checked: bool,
    allow_plain_http: bool,
) -> Result<BindCheck, String> {
    match (host.is_loopback(), callers_checked) {
        (true, false) => Ok(BindCheck::Ok),
        (true, true) => Ok(BindCheck::AuthOn),
        (false, false) => Ok(BindCheck::WarnUnchecked),
        (false, true) if allow_plain_http => Ok(BindCheck::AuthOnPlainHttp),
        (false, true) => Err(format!(
            "refusing to start: the server has a server token or a server key, but {host} (--host \
             or CONDUCTOR_HOST) is not a loopback address, and conductor server serves plain \
             HTTP, so the keys would cross the network in clear text. Bind 127.0.0.1 and put a TLS \
             terminator in front (`tailscale serve`, or Caddy's reverse_proxy to 127.0.0.1), or \
             pass --allow-plain-http to start anyway."
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::routing::get;
    use conductor_core::test_helpers::{make_machine_key, make_person_key, revoke_key, TestDb};
    use tower::ServiceExt;

    fn app(db: &TestDb) -> Router {
        let router = Router::new()
            .route("/health", get(|| async { "ok" }))
            .route(
                "/api/repos",
                get(|req: Request| async move {
                    match req.extensions().get::<Access>() {
                        Some(Access::Open) => "open".to_string(),
                        Some(Access::Key(holder)) => holder.name.clone(),
                        _ => "no caller".to_string(),
                    }
                })
                .post(|| async { "changed" })
                .put(|| async { "changed" })
                .delete(|| async { "changed" }),
            )
            .fallback(|| async { StatusCode::NOT_FOUND });
        with_auth(router, KeyCheck::open(db.path()).unwrap())
    }

    fn with_key(name: &str) -> (TestDb, String) {
        let (db, _conn) = TestDb::open();
        let secret = make_person_key(db.path(), name);
        (db, secret)
    }

    async fn status(app: Router, path: &str, auth: Option<&str>) -> Response {
        let mut req = axum::http::Request::builder().uri(path);
        if let Some(auth) = auth {
            req = req.header(header::AUTHORIZATION, auth);
        }
        app.oneshot(req.body(Body::empty()).unwrap()).await.unwrap()
    }

    async fn body(resp: Response) -> String {
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        String::from_utf8(bytes.to_vec()).unwrap()
    }

    async fn assert_refused(resp: Response) {
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(resp.headers()[header::WWW_AUTHENTICATE], "Bearer");
        assert!(body(resp).await.is_empty());
    }

    /// A request from this machine: a loopback peer and `Host: localhost:3000`.
    fn local(req: axum::http::request::Builder) -> axum::http::request::Builder {
        req.header(header::HOST, "localhost:3000")
            .extension(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 41000))))
    }

    async fn local_call(app: Router, method: Method, path: &str) -> Response {
        let req = local(axum::http::Request::builder().method(method).uri(path));
        app.oneshot(req.body(Body::empty()).unwrap()).await.unwrap()
    }

    async fn assert_no_key_refused(resp: Response) {
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(resp.headers()[header::WWW_AUTHENTICATE], "Bearer");
        let json: serde_json::Value = serde_json::from_str(&body(resp).await).unwrap();
        assert_eq!(
            json,
            crate::error::error_body(SERVER_HAS_NO_KEY, NO_KEY_MESSAGE)
        );
    }

    #[tokio::test]
    async fn a_server_that_never_had_a_key_answers_a_read_only_from_this_machine() {
        let (db, _conn) = TestDb::open();
        let resp = local_call(app(&db), Method::GET, "/api/repos").await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(body(resp).await, "open");
        // No peer at all is not this machine.
        assert_no_key_refused(status(app(&db), "/api/repos", None).await).await;
        assert_no_key_refused(status(app(&db), "/api/repos", Some("Bearer whatever")).await).await;
        let req = axum::http::Request::builder()
            .uri("/api/repos")
            .header(header::HOST, "localhost:3000")
            .extension(ConnectInfo(SocketAddr::from(([192, 168, 1, 100], 41000))));
        let resp = app(&db)
            .oneshot(req.body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_no_key_refused(resp).await;
        // `/health` answers everyone.
        let resp = status(app(&db), "/health", None).await;
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[test]
    fn the_message_of_a_server_without_a_key_is_the_one_the_apps_show() {
        assert_eq!(
            NO_KEY_MESSAGE,
            "This server has no key yet, so it takes no changes, and answers only its own \
             machine. Run `conductor server key create <name>` there and use that key."
        );
    }

    #[tokio::test]
    async fn an_old_token_taken_over_as_a_key_goes_on_working_and_never_counts_as_no_key() {
        let (db, conn) = TestDb::open();
        server_keys::adopt_token(&conn, "old", chrono::Utc::now()).unwrap();
        // A keyless request, even from this machine, gets the empty 401.
        assert_refused(status(app(&db), "/api/repos", None).await).await;
        let resp = local_call(app(&db), Method::POST, "/api/repos").await;
        assert_refused(resp).await;
        for method in [Method::GET, Method::POST] {
            let resp = call(app(&db), method.clone(), Some("Bearer old")).await;
            assert_eq!(resp.status(), StatusCode::OK, "{method}");
        }
        revoke_key(db.path(), "server-token");
        assert_refused(status(app(&db), "/api/repos", Some("Bearer old")).await).await;
        assert_refused(status(app(&db), "/api/repos", None).await).await;
    }

    fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (name, value) in pairs {
            map.insert(
                header::HeaderName::from_bytes(name.as_bytes()).unwrap(),
                HeaderValue::from_str(value).unwrap(),
            );
        }
        map
    }

    fn peer(s: &str) -> Option<SocketAddr> {
        Some(s.parse().unwrap())
    }

    #[test]
    fn this_machine_is_a_loopback_peer_with_a_loopback_host() {
        let uri = Uri::from_static("/api/repos");
        for host in [
            "localhost",
            "localhost:3000",
            "LOCALHOST:3000",
            "127.0.0.1",
            "127.0.0.1:3000",
            "127.1.2.3:3000",
            "[::1]",
            "[::1]:3000",
            "::1",
        ] {
            let h = headers(&[("host", host)]);
            assert!(
                from_this_machine(&h, &uri, peer("127.0.0.1:5000")),
                "{host}"
            );
            assert!(from_this_machine(&h, &uri, peer("[::1]:5000")), "{host}");
        }
    }

    #[test]
    fn another_peer_or_no_peer_is_elsewhere() {
        let uri = Uri::from_static("/api/repos");
        let h = headers(&[("host", "localhost:3000")]);
        assert!(!from_this_machine(&h, &uri, peer("192.168.1.100:5000")));
        assert!(!from_this_machine(&h, &uri, peer("[fd00::5]:5000")));
        assert!(!from_this_machine(&h, &uri, None));
    }

    #[test]
    fn another_host_or_none_is_elsewhere() {
        let uri = Uri::from_static("/api/repos");
        for host in [
            "my-mac.tailnet.ts.net",
            "my-mac.tailnet.ts.net:443",
            "192.168.1.100:3000",
            "[fd00::5]:3000",
            "localhost.example.com",
            "[::1",
            "",
        ] {
            let h = headers(&[("host", host)]);
            assert!(
                !from_this_machine(&h, &uri, peer("127.0.0.1:5000")),
                "{host:?}"
            );
        }
        assert!(!from_this_machine(
            &HeaderMap::new(),
            &uri,
            peer("127.0.0.1:5000")
        ));
    }

    #[test]
    fn without_a_host_header_the_authority_of_the_uri_counts() {
        let h = HeaderMap::new();
        let local = Uri::from_static("http://localhost:3000/api/repos");
        assert!(from_this_machine(&h, &local, peer("127.0.0.1:5000")));
        let other = Uri::from_static("http://my-mac.tailnet.ts.net/api/repos");
        assert!(!from_this_machine(&h, &other, peer("127.0.0.1:5000")));
    }

    #[test]
    fn a_forwarding_header_is_elsewhere() {
        let uri = Uri::from_static("/api/repos");
        for name in [
            "Forwarded",
            "X-Forwarded-For",
            "x-forwarded-host",
            "X-FORWARDED-FOR",
        ] {
            let h = headers(&[("host", "localhost:3000"), (name, "127.0.0.1")]);
            assert!(
                !from_this_machine(&h, &uri, peer("127.0.0.1:5000")),
                "{name}"
            );
        }
    }

    #[tokio::test]
    async fn health_is_open() {
        let (db, _secret) = with_key("iPhone");
        let resp = status(app(&db), "/health", None).await;
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn missing_header_is_401_with_empty_body() {
        let (db, _secret) = with_key("iPhone");
        assert_refused(status(app(&db), "/api/repos", None).await).await;
    }

    #[tokio::test]
    async fn an_unknown_key_is_401() {
        let (db, _secret) = with_key("iPhone");
        assert_refused(status(app(&db), "/api/repos", Some("Bearer cdk_nope")).await).await;
    }

    #[tokio::test]
    async fn wrong_scheme_is_401() {
        let (db, secret) = with_key("iPhone");
        let auth = format!("Basic {secret}");
        assert_refused(status(app(&db), "/api/repos", Some(&auth)).await).await;
    }

    #[tokio::test]
    async fn a_key_passes_in_any_scheme_case_and_names_its_holder() {
        let (db, secret) = with_key("iPhone");
        for scheme in ["Bearer", "bearer"] {
            let auth = format!("{scheme} {secret}");
            let resp = status(app(&db), "/api/repos", Some(&auth)).await;
            assert_eq!(resp.status(), StatusCode::OK, "{auth}");
            assert_eq!(body(resp).await, "iPhone");
        }
    }

    #[tokio::test]
    async fn fallback_is_covered() {
        let (db, secret) = with_key("iPhone");
        assert_refused(status(app(&db), "/api/nope", None).await).await;
        let auth = format!("Bearer {secret}");
        let resp = status(app(&db), "/api/nope", Some(&auth)).await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn a_revoked_key_is_401_and_so_is_every_caller_also_after_a_restart() {
        let (db, secret) = with_key("iPhone");
        let app = app(&db);
        revoke_key(db.path(), "iPhone");
        let auth = format!("Bearer {secret}");
        assert_refused(status(app.clone(), "/api/repos", Some(&auth)).await).await;
        assert_refused(status(app.clone(), "/api/repos", None).await).await;
        // A restart: a new check over the same database.
        let restarted = self::app(&db);
        assert_refused(status(restarted.clone(), "/api/repos", None).await).await;
        assert_refused(status(restarted.clone(), "/api/nope", Some(&auth)).await).await;
        let resp = status(restarted, "/health", None).await;
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn a_key_made_or_revoked_while_running_counts_at_the_next_request() {
        let (db, _conn) = TestDb::open();
        let app = app(&db);
        let resp = local_call(app.clone(), Method::GET, "/api/repos").await;
        assert_eq!(resp.status(), StatusCode::OK);

        let secret = make_person_key(db.path(), "iPhone");
        let auth = format!("Bearer {secret}");
        assert_refused(status(app.clone(), "/api/repos", None).await).await;
        let resp = status(app.clone(), "/api/repos", Some(&auth)).await;
        assert_eq!(resp.status(), StatusCode::OK);

        revoke_key(db.path(), "iPhone");
        assert_refused(status(app, "/api/repos", Some(&auth)).await).await;
    }

    #[tokio::test]
    async fn a_failure_to_read_the_keys_refuses_the_request() {
        let (db, secret) = with_key("iPhone");
        let app = app(&db);
        let auth = format!("Bearer {secret}");
        let resp = status(app.clone(), "/api/repos", Some(&auth)).await;
        assert_eq!(resp.status(), StatusCode::OK);

        let conn = conductor_core::db::open_database(db.path()).unwrap();
        conn.execute_batch("ALTER TABLE server_keys RENAME TO server_keys_gone")
            .unwrap();
        assert_refused(status(app, "/api/repos", Some(&auth)).await).await;
    }

    async fn call(app: Router, method: Method, auth: Option<&str>) -> Response {
        let mut req = axum::http::Request::builder()
            .method(method)
            .uri("/api/repos");
        if let Some(auth) = auth {
            req = req.header(header::AUTHORIZATION, auth);
        }
        app.oneshot(req.body(Body::empty()).unwrap()).await.unwrap()
    }

    /// A person key "iPhone" and a machine key "Build PC", and the machine key's secret.
    fn with_machine_key() -> (TestDb, String) {
        let (db, _secret) = with_key("iPhone");
        let secret = make_machine_key(db.path(), "Build PC");
        (db, secret)
    }

    #[tokio::test]
    async fn a_machine_key_may_read() {
        let (db, secret) = with_machine_key();
        let auth = format!("Bearer {secret}");
        for method in [Method::GET, Method::HEAD] {
            let resp = call(app(&db), method.clone(), Some(&auth)).await;
            assert_eq!(resp.status(), StatusCode::OK, "{method}");
        }
        let resp = call(app(&db), Method::GET, Some(&auth)).await;
        assert_eq!(body(resp).await, "Build PC");
    }

    #[tokio::test]
    async fn a_machine_key_is_refused_every_change_with_role_not_allowed() {
        let (db, secret) = with_machine_key();
        let auth = format!("Bearer {secret}");
        for method in [Method::POST, Method::PUT, Method::DELETE] {
            let resp = call(app(&db), method.clone(), Some(&auth)).await;
            assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{method}");
            let json: serde_json::Value = serde_json::from_str(&body(resp).await).unwrap();
            assert_eq!(
                json,
                crate::error::error_body(
                    ROLE_NOT_ALLOWED,
                    "The key \"Build PC\" can only read. Use a person key for this."
                ),
                "{method}"
            );
        }
    }

    #[tokio::test]
    async fn a_person_key_may_change() {
        let (db, secret) = with_key("iPhone");
        let auth = format!("Bearer {secret}");
        for method in [Method::POST, Method::PUT, Method::DELETE] {
            let resp = call(app(&db), method.clone(), Some(&auth)).await;
            assert_eq!(resp.status(), StatusCode::OK, "{method}");
            assert_eq!(body(resp).await, "changed");
        }
    }

    #[tokio::test]
    async fn a_server_that_never_had_a_key_refuses_every_change_also_from_this_machine() {
        let (db, _conn) = TestDb::open();
        for method in [Method::POST, Method::PUT, Method::DELETE, Method::PATCH] {
            let resp = local_call(app(&db), method.clone(), "/api/repos").await;
            assert_no_key_refused(resp).await;
            let resp = call(app(&db), method.clone(), None).await;
            assert_no_key_refused(resp).await;
        }
    }

    #[test]
    fn the_start_warning_says_the_server_takes_no_changes_and_names_the_command() {
        assert_eq!(
            NO_KEY_WARNING,
            "no server key: the server takes no changes, and answers reads only from this \
             machine. Make the first one with `conductor server key create <name>`"
        );
    }

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn loopback_always_starts() {
        assert_eq!(check_bind(ip("127.0.0.1"), false, false), Ok(BindCheck::Ok));
        assert_eq!(check_bind(ip("::1"), false, false), Ok(BindCheck::Ok));
        assert_eq!(
            check_bind(ip("127.0.0.1"), true, false),
            Ok(BindCheck::AuthOn)
        );
    }

    #[test]
    fn non_loopback_without_token_warns() {
        assert_eq!(
            check_bind(ip("0.0.0.0"), false, false),
            Ok(BindCheck::WarnUnchecked)
        );
    }

    #[test]
    fn non_loopback_with_token_is_refused_without_the_flag() {
        let err = check_bind(ip("0.0.0.0"), true, false).unwrap_err();
        assert!(err.contains("--allow-plain-http"), "{err}");
        assert!(err.contains("tailscale serve"), "{err}");
    }

    #[test]
    fn non_loopback_with_token_and_flag_starts() {
        assert_eq!(
            check_bind(ip("10.0.0.5"), true, true),
            Ok(BindCheck::AuthOnPlainHttp)
        );
    }
}
