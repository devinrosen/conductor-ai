//! The server keys' check in front of every route, and the startup check of the bind address.
//!
//! Every route but `/health`, the Swagger routes and the fallback included, looks up the
//! `Authorization: Bearer` value among the server keys ([`conductor_core::server_keys::check`]) on
//! each request, so a key made or revoked counts at the next one. Once the server has ever had a
//! key, a revoked one included, a request without a key in use gets an empty 401 with
//! `WWW-Authenticate: Bearer`; so does one whose keys can't be read. A server that never had a
//! key lets every request in. The caller ([`Access`]) goes into the request's extensions.
//!
//! The one rule of the roles is here too, so it covers every route, runkon's pool and queue
//! routes included: a `machine` key may only read (`GET`, and `HEAD`, which the GET handler
//! answers). Any other method needs a `person` key; a `machine` key gets a 403 with the API's
//! error body and the code [`ROLE_NOT_ALLOWED`].
//!
//! The old server token is one of the keys: the server stores it at its start
//! ([`conductor_core::server_keys::adopt_token`]).

use std::net::IpAddr;
use std::path::Path;
use std::sync::{Arc, Mutex};

use axum::extract::{Request, State};
use axum::http::{header, Extensions, HeaderMap, HeaderValue, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::Router;
use conductor_core::server_keys::{self, Access, KeyHolder, KeyRole};
use rusqlite::Connection;

/// What the server logs at its start, at `WARN`, while it has never had a key.
pub const NO_KEY_WARNING: &str = "no server key: callers aren't checked. Make the first one with \
    `conductor server key create <name>`";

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
    /// read when it looks up.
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

pub(crate) fn unauthorized() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        [(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"))],
    )
        .into_response()
}

/// Middleware: refuse every request but `/health` that the keys don't let in, refuse a `machine`
/// key anything but a read, and put the caller of the others in the request's extensions.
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
    /// Loopback, and callers aren't checked: nothing to say.
    Ok,
    /// A non-loopback bind, and callers aren't checked: anyone who reaches the port can call the
    /// API.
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
                 no server token or server key: anyone who can reach this host can call the \
                 conductor API. Use 127.0.0.1 (the default), or make a key with `conductor server \
                 key create <name>` and put a TLS terminator (tailscale serve, Caddy) in front of \
                 this server."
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

    #[tokio::test]
    async fn a_server_that_never_had_a_key_passes_everything_as_open() {
        let (db, _conn) = TestDb::open();
        let resp = status(app(&db), "/api/repos", None).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(body(resp).await, "open");
        let resp = status(app(&db), "/api/repos", Some("Bearer whatever")).await;
        assert_eq!(resp.status(), StatusCode::OK);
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
        let resp = status(app.clone(), "/api/repos", None).await;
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
    async fn a_server_that_never_had_a_key_lets_every_change_in() {
        let (db, _conn) = TestDb::open();
        for method in [Method::POST, Method::PUT, Method::DELETE] {
            let resp = call(app(&db), method.clone(), None).await;
            assert_eq!(resp.status(), StatusCode::OK, "{method}");
        }
    }

    #[test]
    fn the_start_warning_names_the_command_that_makes_the_first_key() {
        assert_eq!(
            NO_KEY_WARNING,
            "no server key: callers aren't checked. Make the first one with \
             `conductor server key create <name>`"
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
