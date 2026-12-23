//! The optional bearer token, and the startup check of the bind address against it.
//!
//! When a token is configured, every route except `/health` needs `Authorization: Bearer
//! <token>`. A missing or wrong token gets an empty 401 with `WWW-Authenticate: Bearer`.

use std::net::IpAddr;
use std::sync::Arc;

use axum::extract::{Request, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::Router;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

/// The configured token, kept as its SHA-256 digest.
pub struct BearerToken {
    digest: [u8; 32],
}

impl BearerToken {
    pub fn new(token: &str) -> Self {
        Self {
            digest: Sha256::digest(token.as_bytes()).into(),
        }
    }

    /// Whether `candidate` is the token. Comparing digests in constant time keeps both the
    /// token's content and its length out of the response time.
    pub fn matches(&self, candidate: &str) -> bool {
        let digest: [u8; 32] = Sha256::digest(candidate.as_bytes()).into();
        self.digest.ct_eq(&digest).into()
    }
}

/// The token from an `Authorization: Bearer <token>` header, the scheme in any case.
pub(crate) fn bearer_from(headers: &HeaderMap) -> Option<&str> {
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let (scheme, token) = value.trim().split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    Some(token.trim())
}

pub(crate) fn unauthorized() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        [(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"))],
    )
        .into_response()
}

/// Middleware: with a token configured, refuse every request but `/health` that doesn't carry it.
pub async fn require_bearer(
    State(token): State<Option<Arc<BearerToken>>>,
    req: Request,
    next: Next,
) -> Response {
    let Some(token) = token else {
        return next.run(req).await;
    };
    if req.uri().path() == "/health" {
        return next.run(req).await;
    }
    match bearer_from(req.headers()) {
        Some(candidate) if token.matches(candidate) => next.run(req).await,
        _ => unauthorized(),
    }
}

/// `router` with the token check in front of all of it, the Swagger routes and the fallback
/// included. With `None`, requests pass through unchanged.
pub fn with_auth<S>(router: Router<S>, token: Option<String>) -> Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    let token = token.map(|t| Arc::new(BearerToken::new(&t)));
    router.layer(middleware::from_fn_with_state(token, require_bearer))
}

/// What the startup check found about the bind address and the token.
#[derive(Debug, PartialEq, Eq)]
pub enum BindCheck {
    /// Loopback without a token: nothing to say.
    Ok,
    /// A non-loopback bind without a token: anyone who reaches the port can call the API.
    WarnNoToken,
    /// A token is configured, and the bind is loopback.
    AuthOn,
    /// A token on a non-loopback plain-HTTP bind, allowed by `--allow-plain-http`.
    AuthOnPlainHttp,
}

impl BindCheck {
    /// Log what this check found. Never logs the token.
    pub fn log(&self, host: IpAddr) {
        match self {
            BindCheck::Ok => {}
            BindCheck::WarnNoToken => tracing::warn!(
                host = %host,
                "the server is bound to a non-loopback address (--host or CONDUCTOR_HOST) and no \
                 server token is configured: anyone who can reach this host can call the conductor API. Use \
                 127.0.0.1 (the default), or create a token with `conductor server token` and put \
                 a TLS terminator (tailscale serve, Caddy) in front of this server."
            ),
            BindCheck::AuthOn => {
                tracing::info!("Bearer token auth is on: every route but /health needs the token")
            }
            BindCheck::AuthOnPlainHttp => tracing::warn!(
                host = %host,
                "Bearer token auth is on, but --allow-plain-http serves it over plain HTTP on a \
                 non-loopback address: the token can be read off the network."
            ),
        }
    }
}

/// Check the bind address against the token. A token on a non-loopback plain-HTTP bind is
/// refused unless `allow_plain_http`, because the token would cross the network in clear text.
pub fn check_bind(
    host: IpAddr,
    has_token: bool,
    allow_plain_http: bool,
) -> Result<BindCheck, String> {
    match (host.is_loopback(), has_token) {
        (true, false) => Ok(BindCheck::Ok),
        (true, true) => Ok(BindCheck::AuthOn),
        (false, false) => Ok(BindCheck::WarnNoToken),
        (false, true) if allow_plain_http => Ok(BindCheck::AuthOnPlainHttp),
        (false, true) => Err(format!(
            "refusing to start: a server token is configured but {host} (--host or CONDUCTOR_HOST) \
             is not a loopback address, and conductor server serves plain HTTP, so the token would cross the \
             network in clear text. Bind 127.0.0.1 and put a TLS terminator in front (`tailscale \
             serve`, or Caddy's reverse_proxy to 127.0.0.1), or pass --allow-plain-http to start \
             anyway."
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::routing::get;
    use tower::ServiceExt;

    fn app(token: Option<&str>) -> Router {
        let router = Router::new()
            .route("/health", get(|| async { "ok" }))
            .route("/api/repos", get(|| async { "repos" }))
            .fallback(|| async { StatusCode::NOT_FOUND });
        with_auth(router, token.map(str::to_string))
    }

    async fn status(app: Router, path: &str, auth: Option<&str>) -> Response {
        let mut req = axum::http::Request::builder().uri(path);
        if let Some(auth) = auth {
            req = req.header(header::AUTHORIZATION, auth);
        }
        app.oneshot(req.body(Body::empty()).unwrap()).await.unwrap()
    }

    #[tokio::test]
    async fn no_token_configured_passes_everything() {
        let resp = status(app(None), "/api/repos", None).await;
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn health_is_open() {
        let resp = status(app(Some("s3cret")), "/health", None).await;
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn missing_header_is_401_with_empty_body() {
        let resp = status(app(Some("s3cret")), "/api/repos", None).await;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(resp.headers()[header::WWW_AUTHENTICATE], "Bearer");
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        assert!(body.is_empty());
    }

    #[tokio::test]
    async fn wrong_token_is_401() {
        let resp = status(app(Some("s3cret")), "/api/repos", Some("Bearer nope")).await;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn wrong_scheme_is_401() {
        let resp = status(app(Some("s3cret")), "/api/repos", Some("Basic s3cret")).await;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn right_token_passes_in_any_scheme_case() {
        for auth in ["Bearer s3cret", "bearer s3cret"] {
            let resp = status(app(Some("s3cret")), "/api/repos", Some(auth)).await;
            assert_eq!(resp.status(), StatusCode::OK, "{auth}");
        }
    }

    #[tokio::test]
    async fn fallback_is_covered() {
        let resp = status(app(Some("s3cret")), "/api/nope", None).await;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        let resp = status(app(Some("s3cret")), "/api/nope", Some("Bearer s3cret")).await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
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
            Ok(BindCheck::WarnNoToken)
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
