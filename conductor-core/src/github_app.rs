//! GitHub App authentication: JWT generation and installation token exchange.
//!
//! When a GitHub App is configured in `config.toml`, this module generates
//! short-lived installation tokens so that PR comments appear under the bot
//! identity (e.g. `conductor-ai[bot]`) instead of the human `gh` user.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use jsonwebtoken::{encode, Algorithm, EncodingKey, Header};
use serde::{Deserialize, Serialize};

use crate::config::{Config, GitHubAppConfig};
use crate::error::{ConductorError, Result};

/// JWT claims for GitHub App authentication (RS256).
#[derive(Serialize)]
struct Claims {
    iat: u64,
    exp: u64,
    iss: String,
}

/// Response from the GitHub installation token endpoint.
#[derive(Deserialize)]
struct InstallationTokenResponse {
    token: String,
}

/// What an installation token may do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenAccess {
    /// Everything the app may do.
    Full,
    /// The app's permissions with `contents` lowered to `read` (#4786): the token can't push,
    /// delete a branch or merge.
    ReadContents,
}

/// An app's installation for one owner.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Installation {
    id: u64,
    /// The permissions GitHub lists for it, such as `contents: write`. Empty when it lists none.
    permissions: serde_json::Map<String, serde_json::Value>,
}

impl Installation {
    /// The body of the token request for `access`: `None` asks for everything the app may do.
    fn token_request(&self, access: TokenAccess) -> Result<Option<serde_json::Value>> {
        if access == TokenAccess::Full {
            return Ok(None);
        }
        // Without the list, a request for `contents: read` alone would drop the others.
        if self.permissions.is_empty() {
            return Err(ConductorError::TicketSync(
                "GitHub lists no permissions for the GitHub App installation, so a token without \
                 write access to contents can't be asked for"
                    .to_string(),
            ));
        }
        let mut permissions = self.permissions.clone();
        // An app without `contents` isn't given it: GitHub refuses a request for more than it has.
        if let Some(contents) = permissions.get_mut("contents") {
            *contents = "read".into();
        }
        Ok(Some(serde_json::json!({ "permissions": permissions })))
    }
}

const GITHUB_API: &str = "https://api.github.com";

type InstallationCache = Mutex<HashMap<(u64, String), Installation>>;

/// Process-level cache: `(app_id, owner) → installation`.
///
/// Installation IDs don't expire (they are only revoked), so process-lifetime
/// is appropriate.  The per-owner token cache in `GitHubTokenCache` handles
/// short-lived access-token TTL separately.  No token is kept here: the key
/// doesn't say which [`TokenAccess`] a token has.
static INSTALLATION_CACHE: OnceLock<InstallationCache> = OnceLock::new();

fn installation_cache() -> &'static InstallationCache {
    INSTALLATION_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Generate a short-lived JWT for the GitHub App.
///
/// The JWT is valid for 10 minutes (GitHub's maximum) and is signed with
/// the App's private key using RS256.
fn generate_jwt(app_config: &GitHubAppConfig) -> Result<String> {
    let key_path = shellexpand_tilde(&app_config.private_key_path);
    let pem = std::fs::read(&key_path).map_err(|e| {
        ConductorError::Config(format!(
            "failed to read GitHub App private key at {key_path}: {e}"
        ))
    })?;

    let encoding_key = EncodingKey::from_rsa_pem(&pem)
        .map_err(|e| ConductorError::Config(format!("invalid GitHub App private key: {e}")))?;

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();

    let iss = app_config
        .client_id
        .clone()
        .unwrap_or_else(|| app_config.app_id.to_string());

    // GitHub App client IDs follow the pattern "Iv..." (e.g. "Iv23liXXXXXXXXXXXXXX").
    // Warn early when a configured value looks wrong so auth failures are easier to diagnose.
    if let Some(ref cid) = app_config.client_id {
        if !cid.starts_with("Iv") {
            tracing::warn!(
                client_id = %cid,
                "github.app.client_id does not match the expected GitHub App client ID format \
                 (\"Iv...\"). Verify the value on your App's settings page."
            );
        }
    }

    let claims = Claims {
        // Issue 60s in the past to account for clock drift
        iat: now.saturating_sub(60),
        // Expire in 10 minutes (GitHub maximum)
        exp: now + 600,
        iss,
    };

    let header = Header::new(Algorithm::RS256);
    encode(&header, &claims, &encoding_key)
        .map_err(|e| ConductorError::Config(format!("failed to sign JWT: {e}")))
}

/// Exchange a GitHub App JWT for a short-lived installation access token.
///
/// Makes a direct HTTPS request to the GitHub API instead of using `gh api`,
/// so that the JWT is kept in memory and never exposed as a command-line
/// argument (which would be visible to other processes via `ps`/`/proc`).
/// The `base_url` parameter exists so tests can point at a local mockito server.
fn exchange_installation_token(
    jwt: &str,
    installation: &Installation,
    access: TokenAccess,
    base_url: &str,
) -> Result<String> {
    let id = installation.id;
    let url = format!("{base_url}/app/installations/{id}/access_tokens");
    let body = installation.token_request(access)?;

    let request = ureq::post(&url)
        .set("Authorization", &format!("Bearer {jwt}"))
        .set("Accept", "application/vnd.github+json")
        .set("X-GitHub-Api-Version", "2022-11-28")
        .set("User-Agent", "conductor-ai");
    let resp = match body {
        Some(body) => request.send_json(body),
        None => request.call(),
    }
    .map_err(|e| ConductorError::TicketSync(format!("GitHub App token exchange failed: {e}")))?;

    let token_resp: InstallationTokenResponse = resp.into_json().map_err(|e| {
        ConductorError::TicketSync(format!("failed to parse installation token response: {e}"))
    })?;

    Ok(token_resp.token)
}

/// Discover the GitHub App installation for the given owner.
///
/// Tries `GET {base_url}/orgs/{owner}/installation` first; on any error falls
/// back to `GET {base_url}/users/{owner}/installation`.  The `base_url`
/// parameter exists so tests can point at a local mockito server.
fn discover_installation_with_base(
    _app_id: u64,
    jwt: &str,
    owner: &str,
    base_url: &str,
) -> Result<Installation> {
    // Try org endpoint first.
    let org_url = format!("{base_url}/orgs/{owner}/installation");
    let org_resp = ureq::get(&org_url)
        .set("Authorization", &format!("Bearer {jwt}"))
        .set("Accept", "application/vnd.github+json")
        .set("X-GitHub-Api-Version", "2022-11-28")
        .set("User-Agent", "conductor-ai")
        .call();

    let json: serde_json::Value = match org_resp {
        Ok(r) => r.into_json().map_err(|e| {
            ConductorError::TicketSync(format!(
                "failed to parse org installation response for '{owner}': {e}"
            ))
        })?,
        Err(_) => {
            // Org endpoint failed — try user endpoint.
            let user_url = format!("{base_url}/users/{owner}/installation");
            let user_resp = ureq::get(&user_url)
                .set("Authorization", &format!("Bearer {jwt}"))
                .set("Accept", "application/vnd.github+json")
                .set("X-GitHub-Api-Version", "2022-11-28")
                .set("User-Agent", "conductor-ai")
                .call()
                .map_err(|e| {
                    ConductorError::TicketSync(format!(
                        "failed to discover GitHub App installation for owner '{owner}': {e}"
                    ))
                })?;
            user_resp.into_json().map_err(|e| {
                ConductorError::TicketSync(format!(
                    "failed to parse user installation response for '{owner}': {e}"
                ))
            })?
        }
    };

    let id = json["id"].as_u64().ok_or_else(|| {
        ConductorError::TicketSync(format!(
            "GitHub App installation response for '{owner}' missing 'id' field"
        ))
    })?;
    let permissions = json["permissions"].as_object().cloned().unwrap_or_default();
    Ok(Installation { id, permissions })
}

/// Obtain a GitHub App installation token with everything the app may do, for the given owner.
pub fn get_app_token(app_config: &GitHubAppConfig, owner: &str) -> Result<String> {
    get_app_token_with(app_config, owner, TokenAccess::Full)
}

/// [`get_app_token`] with the access the token gets.
fn get_app_token_with(
    app_config: &GitHubAppConfig,
    owner: &str,
    access: TokenAccess,
) -> Result<String> {
    let jwt = generate_jwt(app_config)?;
    installation_token(app_config.app_id, &jwt, owner, access, GITHUB_API)
}

/// A new installation token for the app `app_id` and `owner`.
///
/// Checks the process-level `(app_id, owner)` cache first.  On cache miss, calls the
/// GitHub API to discover the installation and stores it in the cache, then exchanges
/// the app JWT for an access token.
fn installation_token(
    app_id: u64,
    jwt: &str,
    owner: &str,
    access: TokenAccess,
    base_url: &str,
) -> Result<String> {
    let lock = || {
        installation_cache()
            .lock()
            .map_err(|e| ConductorError::TicketSync(format!("installation cache poisoned: {e}")))
    };
    let key = (app_id, owner.to_string());
    let cached = lock()?.get(&key).cloned();
    let installation = match cached {
        Some(installation) => installation,
        None => {
            let found = discover_installation_with_base(app_id, jwt, owner, base_url)?;
            lock()?.insert(key, found.clone());
            found
        }
    };
    exchange_installation_token(jwt, &installation, access, base_url)
}

/// Result of attempting to resolve a GitHub App installation token.
///
/// Makes the authentication identity explicit so callers can distinguish
/// between a real App token and a fallback to the `gh` CLI user identity.
#[derive(Clone, PartialEq, Eq)]
pub enum TokenResolution {
    /// Successfully obtained a GitHub App installation token.
    AppToken(String),
    /// No GitHub App is configured; falling back to `gh` CLI user identity.
    NotConfigured,
    /// GitHub App is configured but token acquisition failed; falling back
    /// to `gh` CLI user identity.
    Fallback { reason: String },
}

impl std::fmt::Debug for TokenResolution {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TokenResolution::AppToken(_) => write!(f, "AppToken([REDACTED])"),
            TokenResolution::NotConfigured => write!(f, "NotConfigured"),
            TokenResolution::Fallback { reason } => {
                f.debug_struct("Fallback").field("reason", reason).finish()
            }
        }
    }
}

impl TokenResolution {
    /// Returns the token string if an App token was obtained, `None` otherwise.
    pub fn token(&self) -> Option<&str> {
        match self {
            TokenResolution::AppToken(t) => Some(t),
            TokenResolution::NotConfigured | TokenResolution::Fallback { .. } => None,
        }
    }

    /// Returns `true` when using the `gh` CLI identity due to a token failure.
    pub fn is_fallback(&self) -> bool {
        matches!(self, TokenResolution::Fallback { .. })
    }
}

/// Resolve a GitHub App installation token, optionally looking up a named identity.
///
/// Resolution order:
/// 1. If `name` is `Some(n)`, look up `config.github.apps[n]` and obtain a token.
/// 2. If not found or `name` is `None`, fall back to `config.github.app`.
/// 3. If neither is configured, return [`TokenResolution::NotConfigured`].
///
/// `owner` is the GitHub org or user name (e.g. `"devinrosen"`).  It is used
/// to discover the correct App installation ID via the GitHub API.  Pass an
/// empty string for non-GitHub repos — discovery will fail and
/// `TokenResolution::Fallback` is returned, matching the previous behaviour.
///
/// The token may do everything the app may. An agent's comes from [`resolve_agent_app_token`].
pub fn resolve_named_app_token(
    config: &Config,
    name: Option<&str>,
    owner: &str,
    context: &str,
) -> TokenResolution {
    resolve_app_token_with(config, name, owner, TokenAccess::Full, context)
}

/// [`resolve_named_app_token`] for an agent, whose token gets `access` (#4786).
///
/// When a token without write access to contents can't be had, the result is
/// [`TokenResolution::Fallback`], never the full token.
pub fn resolve_agent_app_token(
    config: &Config,
    name: Option<&str>,
    owner: &str,
    access: TokenAccess,
) -> TokenResolution {
    resolve_app_token_with(config, name, owner, access, "agent-run")
}

fn resolve_app_token_with(
    config: &Config,
    name: Option<&str>,
    owner: &str,
    access: TokenAccess,
    context: &str,
) -> TokenResolution {
    // Try named app first
    if let Some(n) = name {
        if let Some(app_config) = config.github.apps.get(n) {
            return match get_app_token_with(app_config, owner, access) {
                Ok(token) => TokenResolution::AppToken(token),
                Err(e) => {
                    tracing::warn!(context, name = n, error = %e,
                        "Named GitHub App token failed, falling back to gh user");
                    TokenResolution::Fallback {
                        reason: e.to_string(),
                    }
                }
            };
        }
        // Named app not configured — warn and fall through to singleton
        tracing::warn!(
            context,
            name = n,
            "Named GitHub App '{}' not found in [github.apps], falling back to singleton [github.app]",
            n
        );
    }
    // Fall back to the singleton [github.app]
    let app_config = match config.github.app.as_ref() {
        Some(c) => c,
        None => return TokenResolution::NotConfigured,
    };
    match get_app_token_with(app_config, owner, access) {
        Ok(token) => TokenResolution::AppToken(token),
        Err(e) => {
            tracing::warn!(context, error = %e, "GitHub App token failed, falling back to gh user");
            TokenResolution::Fallback {
                reason: e.to_string(),
            }
        }
    }
}

/// Attempt to obtain a GitHub App installation token from the config.
///
/// Returns a [`TokenResolution`] that tells callers exactly which identity
/// is being used and why, instead of silently falling back to `None`.
///
/// This is a thin wrapper around [`resolve_named_app_token`] with `name = None`.
pub fn resolve_app_token(config: &Config, owner: &str, context: &str) -> TokenResolution {
    resolve_named_app_token(config, None, owner, context)
}

/// Expand `~` at the start of a path to the user's home directory.
fn shellexpand_tilde(path: &str) -> String {
    if let Some(rest) = path.strip_prefix("~/") {
        if let Some(home) = dirs::home_dir() {
            return home.join(rest).to_string_lossy().into_owned();
        }
    }
    path.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_shellexpand_tilde() {
        let expanded = shellexpand_tilde("~/some/path");
        assert!(!expanded.starts_with('~'));
        assert!(expanded.ends_with("some/path"));
    }

    #[test]
    fn test_shellexpand_no_tilde() {
        assert_eq!(shellexpand_tilde("/absolute/path"), "/absolute/path");
        assert_eq!(shellexpand_tilde("relative/path"), "relative/path");
    }

    #[test]
    fn test_jwt_generation_bad_key() {
        let config = GitHubAppConfig {
            app_id: 12345,
            client_id: None,
            private_key_path: "/nonexistent/key.pem".to_string(),
            installation_id: None,
        };
        let result = generate_jwt(&config);
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(err.contains("failed to read"));
    }

    #[test]
    fn test_token_resolution_token_returns_value_for_app_token() {
        let res = TokenResolution::AppToken("ghp_abc123".to_string());
        assert_eq!(res.token(), Some("ghp_abc123"));
        assert!(!res.is_fallback());
    }

    #[test]
    fn test_token_resolution_token_returns_none_for_not_configured() {
        let res = TokenResolution::NotConfigured;
        assert_eq!(res.token(), None);
        assert!(!res.is_fallback());
    }

    #[test]
    fn test_token_resolution_token_returns_none_for_fallback() {
        let res = TokenResolution::Fallback {
            reason: "API unreachable".to_string(),
        };
        assert_eq!(res.token(), None);
        assert!(res.is_fallback());
    }

    #[test]
    fn test_resolve_app_token_not_configured() {
        let config = Config::default();
        let res = resolve_app_token(&config, "", "test");
        assert_eq!(res, TokenResolution::NotConfigured);
    }

    #[test]
    fn test_resolve_named_app_token_uses_named_app() {
        let mut config = Config::default();
        config.github.apps.insert(
            "developer".to_string(),
            GitHubAppConfig {
                app_id: 11111,
                client_id: None,
                private_key_path: "/nonexistent/dev.pem".to_string(),
                installation_id: None,
            },
        );
        let res = resolve_named_app_token(&config, Some("developer"), "test-owner", "test");
        // No real key, so should return Fallback (not NotConfigured)
        assert!(res.is_fallback());
    }

    #[test]
    fn test_resolve_named_app_token_falls_back_to_singleton() {
        // Named app not configured, but singleton is
        let mut config = Config::default();
        config.github.app = Some(GitHubAppConfig {
            app_id: 99999,
            client_id: None,
            private_key_path: "/nonexistent/singleton.pem".to_string(),
            installation_id: None,
        });
        let res = resolve_named_app_token(&config, Some("developer"), "test-owner", "test");
        // Named "developer" not in apps, falls back to singleton → Fallback (bad key)
        assert!(res.is_fallback());
    }

    #[test]
    fn test_resolve_named_app_token_not_configured_when_nothing() {
        let config = Config::default();
        let res = resolve_named_app_token(&config, Some("developer"), "test-owner", "test");
        assert_eq!(res, TokenResolution::NotConfigured);
    }

    #[test]
    fn test_resolve_app_token_bad_key_returns_fallback() {
        let mut config = Config::default();
        config.github.app = Some(GitHubAppConfig {
            app_id: 12345,
            client_id: None,
            private_key_path: "/nonexistent/key.pem".to_string(),
            installation_id: None,
        });
        let res = resolve_app_token(&config, "test-owner", "test");
        assert!(res.is_fallback());
        assert_eq!(res.token(), None);
        if let TokenResolution::Fallback { reason } = &res {
            assert!(reason.contains("failed to read"));
        } else {
            panic!("expected Fallback variant");
        }
    }

    #[test]
    fn test_discover_installation_id_both_fail_returns_error() {
        // Both org and user endpoints return 404 → expect an error.
        let mut server = mockito::Server::new();
        let base_url = server.url();

        let _m1 = server
            .mock("GET", "/orgs/testowner/installation")
            .with_status(404)
            .create();
        let _m2 = server
            .mock("GET", "/users/testowner/installation")
            .with_status(404)
            .create();

        let result = discover_installation_with_base(12345, "fake-jwt", "testowner", &base_url);
        assert!(
            result.is_err(),
            "expected error when both endpoints return 404"
        );
    }

    #[test]
    fn test_discover_installation_id_org_endpoint_happy_path() {
        let mut server = mockito::Server::new();
        let base_url = server.url();

        let _m = server
            .mock("GET", "/orgs/myorg/installation")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"id": 123456, "account": {"login": "myorg"}}"#)
            .create();

        let result = discover_installation_with_base(12345, "fake-jwt", "myorg", &base_url);
        assert_eq!(result.unwrap().id, 123456);
    }

    #[test]
    fn test_discover_installation_id_org_404_falls_back_to_user() {
        let mut server = mockito::Server::new();
        let base_url = server.url();

        let _m1 = server
            .mock("GET", "/orgs/myuser/installation")
            .with_status(404)
            .create();
        let _m2 = server
            .mock("GET", "/users/myuser/installation")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"id": 789, "account": {"login": "myuser"}}"#)
            .create();

        let result = discover_installation_with_base(12345, "fake-jwt", "myuser", &base_url);
        assert_eq!(result.unwrap().id, 789);
    }

    const PERMISSIONS: &str =
        r#"{"contents": "write", "issues": "write", "metadata": "read", "pull_requests": "write"}"#;

    /// Mocks the app's installation 42 for `owner` with `permissions`, found at most once.
    fn mock_installation(
        server: &mut mockito::ServerGuard,
        owner: &str,
        permissions: &str,
    ) -> mockito::Mock {
        server
            .mock("GET", format!("/orgs/{owner}/installation").as_str())
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(format!(r#"{{"id": 42, "permissions": {permissions}}}"#))
            .expect(1)
            .create()
    }

    /// Mocks the token request with the body `body`, answered with `token`, `times` times.
    fn mock_token(
        server: &mut mockito::ServerGuard,
        body: mockito::Matcher,
        token: &str,
        times: usize,
    ) -> mockito::Mock {
        server
            .mock("POST", "/app/installations/42/access_tokens")
            .match_body(body)
            .with_status(201)
            .with_header("content-type", "application/json")
            .with_body(format!(r#"{{"token": "{token}"}}"#))
            .expect(times)
            .create()
    }

    /// One process asks for both kinds for one app and owner: the installation is looked up
    /// once, and each request gets the token it asked for.
    #[test]
    fn an_agents_token_and_a_scripts_are_asked_for_apart_and_never_mixed_up() {
        let mut server = mockito::Server::new();
        let base_url = server.url();
        let found = mock_installation(&mut server, "mixowner", PERMISSIONS);
        let full = mock_token(
            &mut server,
            mockito::Matcher::Exact(String::new()),
            "full",
            2,
        );
        let reduced = mock_token(
            &mut server,
            // Not `Matcher::Json`, which panics on the other request's empty body.
            mockito::Matcher::Exact(
                serde_json::json!({"permissions": {
                    "contents": "read",
                    "issues": "write",
                    "metadata": "read",
                    "pull_requests": "write",
                }})
                .to_string(),
            ),
            "reduced",
            1,
        );

        let token =
            |access| installation_token(99_992, "jwt", "mixowner", access, &base_url).unwrap();
        assert_eq!(token(TokenAccess::Full), "full");
        assert_eq!(token(TokenAccess::ReadContents), "reduced");
        assert_eq!(token(TokenAccess::Full), "full");
        found.assert();
        full.assert();
        reduced.assert();
    }

    #[test]
    fn an_app_without_contents_is_not_given_it() {
        let installation = Installation {
            id: 1,
            permissions: serde_json::json!({"issues": "write"})
                .as_object()
                .unwrap()
                .clone(),
        };
        assert_eq!(
            installation
                .token_request(TokenAccess::ReadContents)
                .unwrap(),
            Some(serde_json::json!({"permissions": {"issues": "write"}}))
        );
    }

    /// Asking for `contents: read` alone would drop the app's other permissions, and the full
    /// token is never the way out.
    #[test]
    fn an_installation_without_listed_permissions_gives_no_reduced_token() {
        let mut server = mockito::Server::new();
        let base_url = server.url();
        let _found = mock_installation(&mut server, "nolist", "{}");
        let asked = mock_token(&mut server, mockito::Matcher::Any, "full", 0);
        let err = installation_token(
            99_993,
            "jwt",
            "nolist",
            TokenAccess::ReadContents,
            &base_url,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("lists no permissions"), "{err}");
        asked.assert();
    }

    #[test]
    fn an_agents_token_falls_back_to_the_gh_user() {
        let mut config = Config::default();
        config.github.app = Some(GitHubAppConfig {
            app_id: 12345,
            client_id: None,
            private_key_path: "/nonexistent/key.pem".to_string(),
            installation_id: None,
        });
        let res = resolve_agent_app_token(&config, None, "o", TokenAccess::ReadContents);
        assert!(res.is_fallback());
        let none = Config::default();
        let res = resolve_agent_app_token(&none, None, "o", TokenAccess::ReadContents);
        assert_eq!(res, TokenResolution::NotConfigured);
    }

    #[test]
    fn test_discover_installation_id_cache_hit() {
        // Seed the cache manually and verify get_app_token with a bad key
        // fails at the JWT step (not at the discovery step), proving the
        // cache path is taken.  We can't call get_app_token end-to-end
        // without a real key, so instead we verify discovery skips the mock
        // by calling discover_installation_with_base once and checking
        // the cache was populated.
        let mut server = mockito::Server::new();
        let base_url = server.url();

        // Mock responds exactly once.
        let _m = server
            .mock("GET", "/orgs/cachetest/installation")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"id": 55555}"#)
            .expect(1)
            .create();

        let app_id: u64 = 99991;
        let owner = "cachetest";

        // First call — hits the mock.
        let found = discover_installation_with_base(app_id, "jwt", owner, &base_url).unwrap();
        assert_eq!(found.id, 55555);

        // Populate the process-level cache as get_app_token would.
        {
            let mut cache = installation_cache().lock().unwrap();
            cache.insert((app_id, owner.to_string()), found.clone());
        }

        // Verify the cache now holds the value.
        {
            let cache = installation_cache().lock().unwrap();
            assert_eq!(cache.get(&(app_id, owner.to_string())), Some(&found));
        }

        // The mock was only set up for 1 call; _m.assert() would panic if called twice.
        _m.assert();
    }
}
