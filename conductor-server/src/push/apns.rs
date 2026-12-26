//! Signing and sending one [`Notice`] to one device over APNs, whatever the notice says.
//!
//! The token key is read from `[notifications.apns] key_path` when a token is signed, and is
//! never kept, logged or put in an error: errors name the path only. The signed token is kept and
//! signed again after [`TOKEN_RENEW_SECS`] (Apple takes one 20 to 60 minutes old).
//!
//! [`Transport`] is the HTTP call. [`ReqwestTransport`] posts over HTTP/2 to Apple; the tests
//! stub it. A relay (RFC 013) would be one more transport, or a sender of its own after
//! [`Notice`].

use std::future::Future;
use std::sync::Mutex;
use std::time::Duration;

use chrono::Utc;
use conductor_core::config::ApnsConfig;
use conductor_core::push_devices::{PushDevice, PushEnvironment};
use jsonwebtoken::{encode, Algorithm, EncodingKey, Header};
use serde::Serialize;

use super::notice::Notice;

/// APNs for an app from the App Store or TestFlight.
pub const PRODUCTION_HOST: &str = "https://api.push.apple.com";
/// APNs for a development build.
pub const SANDBOX_HOST: &str = "https://api.sandbox.push.apple.com";
/// A signed token is used this long, then signed again.
pub const TOKEN_RENEW_SECS: i64 = 50 * 60;
/// After a key that can't be read or used, the next try is this much later.
const KEY_RETRY_SECS: i64 = 60;
/// How long one APNs call may take.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

/// One HTTP POST to APNs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: String,
}

impl Request {
    /// The value of the header `name`.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }
}

/// The HTTP call: posts a request and gives the status and body of the answer, or why there was
/// none.
pub trait Transport: Send + Sync {
    fn post(&self, request: Request) -> impl Future<Output = Result<(u16, String), String>> + Send;
}

/// What APNs made of one push.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Sent,
    /// The device token is no longer valid: `410`, or `400` with `BadDeviceToken`. It is removed.
    Gone,
    /// Anything else, with why. It is logged and nothing more.
    Failed(String),
}

/// The APNs host of a device of `environment`.
pub fn host(environment: PushEnvironment) -> &'static str {
    match environment {
        PushEnvironment::Production => PRODUCTION_HOST,
        PushEnvironment::Development => SANDBOX_HOST,
    }
}

/// What APNs answered with `status` and `body` means.
pub fn outcome(status: u16, body: &str) -> Outcome {
    if status == 200 {
        return Outcome::Sent;
    }
    let reason = serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|v| v.get("reason").and_then(|r| r.as_str()).map(String::from));
    let gone = status == 410
        || (status == 400 && matches!(reason.as_deref(), Some("BadDeviceToken" | "Unregistered")));
    if gone {
        return Outcome::Gone;
    }
    match reason {
        Some(reason) => Outcome::Failed(format!("APNs answered {status}: {reason}")),
        None => Outcome::Failed(format!("APNs answered {status}")),
    }
}

#[derive(Serialize)]
struct Claims<'a> {
    iss: &'a str,
    iat: i64,
}

/// The provider token APNs takes: ES256, with the key ID as `kid` and the team ID as `iss`,
/// issued at `iat`. The key is read from its path for this and dropped after.
pub fn sign_token(config: &ApnsConfig, iat: i64) -> Result<String, String> {
    let path = config.key_path.display();
    let pem = std::fs::read(&config.key_path)
        .map_err(|e| format!("the APNs key {path} can't be read: {}", e.kind()))?;
    // jsonwebtoken's error isn't shown: only the path says which key.
    let key = EncodingKey::from_ec_pem(&pem)
        .map_err(|_| format!("the APNs key {path} isn't an ES256 `.p8` key"))?;
    let mut header = Header::new(Algorithm::ES256);
    header.kid = Some(config.key_id.clone());
    let claims = Claims {
        iss: &config.team_id,
        iat,
    };
    encode(&header, &claims, &key).map_err(|_| format!("the APNs key {path} can't sign a token"))
}

enum Cached {
    Token { value: String, iat: i64 },
    Failed { error: String, at: i64 },
}

/// Sends a [`Notice`] to a device over APNs, through `T`.
pub struct ApnsSender<T> {
    config: ApnsConfig,
    transport: T,
    cached: Mutex<Option<Cached>>,
}

impl<T: Transport> ApnsSender<T> {
    pub fn new(config: ApnsConfig, transport: T) -> Self {
        Self {
            config,
            transport,
            cached: Mutex::new(None),
        }
    }

    pub fn config(&self) -> &ApnsConfig {
        &self.config
    }

    pub fn transport(&self) -> &T {
        &self.transport
    }

    /// The token to send with at `now` (Unix seconds): the kept one while it is young enough,
    /// else a new one. A key that can't be used is logged once, and tried again a minute later.
    fn bearer(&self, now: i64) -> Result<String, String> {
        let mut cached = self.cached.lock().unwrap_or_else(|p| p.into_inner());
        match &*cached {
            Some(Cached::Token { value, iat }) if (0..TOKEN_RENEW_SECS).contains(&(now - iat)) => {
                return Ok(value.clone());
            }
            Some(Cached::Failed { error, at }) if (0..KEY_RETRY_SECS).contains(&(now - at)) => {
                return Err(error.clone());
            }
            _ => {}
        }
        match sign_token(&self.config, now) {
            Ok(value) => {
                *cached = Some(Cached::Token {
                    value: value.clone(),
                    iat: now,
                });
                Ok(value)
            }
            Err(error) => {
                tracing::warn!("Apple push: {error}; nothing is sent");
                *cached = Some(Cached::Failed {
                    error: error.clone(),
                    at: now,
                });
                Err(error)
            }
        }
    }

    /// The request that sends `notice` to `device` with the token `bearer`.
    pub fn request(&self, device: &PushDevice, notice: &Notice, bearer: &str) -> Request {
        let background = notice.is_background();
        let mut headers = vec![
            ("authorization".to_string(), format!("bearer {bearer}")),
            ("apns-topic".to_string(), self.config.bundle_id.clone()),
            (
                "apns-push-type".to_string(),
                if background { "background" } else { "alert" }.to_string(),
            ),
            (
                "apns-priority".to_string(),
                if background { "5" } else { "10" }.to_string(),
            ),
        ];
        if let Some(collapse) = &notice.collapse_id {
            headers.push(("apns-collapse-id".to_string(), collapse.clone()));
        }
        Request {
            url: format!("{}/3/device/{}", host(device.environment), device.token),
            headers,
            body: notice.payload(device.server_ref.as_deref()).to_string(),
        }
    }

    /// Send `notice` to `device` now.
    pub async fn send(&self, device: &PushDevice, notice: &Notice) -> Outcome {
        self.send_at(device, notice, Utc::now().timestamp()).await
    }

    /// [`Self::send`] at `now`, in Unix seconds.
    pub async fn send_at(&self, device: &PushDevice, notice: &Notice, now: i64) -> Outcome {
        let bearer = match self.bearer(now) {
            Ok(bearer) => bearer,
            Err(error) => return Outcome::Failed(error),
        };
        let request = self.request(device, notice, &bearer);
        match self.transport.post(request).await {
            Ok((status, body)) => outcome(status, &body),
            Err(error) => Outcome::Failed(error),
        }
    }
}

/// HTTP/2 over TLS to Apple, with reqwest.
pub struct ReqwestTransport {
    client: reqwest::Client,
}

impl ReqwestTransport {
    pub fn new() -> Result<Self, String> {
        let client = reqwest::Client::builder()
            .use_rustls_tls()
            .timeout(REQUEST_TIMEOUT)
            .build()
            .map_err(|e| format!("the APNs client can't be built: {e}"))?;
        Ok(Self { client })
    }
}

impl Transport for ReqwestTransport {
    fn post(&self, request: Request) -> impl Future<Output = Result<(u16, String), String>> + Send {
        let mut builder = self.client.post(&request.url).body(request.body);
        for (name, value) in &request.headers {
            builder = builder.header(name.as_str(), value.as_str());
        }
        async move {
            // The error is reqwest's, without the headers, so the token stays out of the log.
            let response = builder
                .send()
                .await
                .map_err(|e| format!("APNs can't be reached: {}", e.without_url()))?;
            let status = response.status().as_u16();
            // Without the body the reason (BadDeviceToken) is lost, so this is an error.
            let body = response.text().await.map_err(|e| {
                format!(
                    "APNs answered {status}, its answer can't be read: {}",
                    e.without_url()
                )
            })?;
            Ok((status, body))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::push::test_support::{device, test_config, StubTransport, TEST_PUBLIC_PEM};
    use jsonwebtoken::{decode, decode_header, DecodingKey, Validation};

    const NOW: i64 = 1_800_000_000;

    #[derive(serde::Deserialize)]
    struct ReadClaims {
        iss: String,
        iat: i64,
    }

    #[tokio::test]
    async fn an_alert_goes_with_the_alert_headers_and_the_collapse_id() {
        let (_dir, config) = test_config();
        let sender = ApnsSender::new(config, StubTransport::ok());
        let notice = Notice::alert("idle", "Idle", "Nothing.").collapse("conductor-idle");
        let dev = device("aa11", PushEnvironment::Production, &["idle"], None);
        assert_eq!(sender.send_at(&dev, &notice, NOW).await, Outcome::Sent);
        let sent = sender.transport().requests();
        assert_eq!(sent.len(), 1);
        let req = &sent[0];
        assert_eq!(req.url, "https://api.push.apple.com/3/device/aa11");
        assert_eq!(req.header("apns-push-type"), Some("alert"));
        assert_eq!(req.header("apns-priority"), Some("10"));
        assert_eq!(req.header("apns-topic"), Some("com.example.conductor"));
        assert_eq!(req.header("apns-collapse-id"), Some("conductor-idle"));
        assert!(req.header("authorization").unwrap().starts_with("bearer "));
    }

    #[tokio::test]
    async fn a_background_push_goes_at_priority_5_and_a_development_device_to_the_sandbox() {
        let (_dir, config) = test_config();
        let sender = ApnsSender::new(config, StubTransport::ok());
        let dev = device("bb22", PushEnvironment::Development, &["idle"], None);
        sender.send_at(&dev, &Notice::background("idle"), NOW).await;
        let req = &sender.transport().requests()[0];
        assert_eq!(req.url, "https://api.sandbox.push.apple.com/3/device/bb22");
        assert_eq!(req.header("apns-push-type"), Some("background"));
        assert_eq!(req.header("apns-priority"), Some("5"));
        assert_eq!(req.header("apns-collapse-id"), None);
    }

    #[test]
    fn the_token_has_kid_and_iss_and_verifies_with_the_public_key() {
        let (_dir, config) = test_config();
        let token = sign_token(&config, NOW).unwrap();
        let header = decode_header(&token).unwrap();
        assert_eq!(header.alg, Algorithm::ES256);
        assert_eq!(header.kid.as_deref(), Some("KEYID12345"));
        let mut validation = Validation::new(Algorithm::ES256);
        validation.required_spec_claims.clear();
        validation.validate_exp = false;
        let key = DecodingKey::from_ec_pem(TEST_PUBLIC_PEM.as_bytes()).unwrap();
        let claims = decode::<ReadClaims>(&token, &key, &validation)
            .unwrap()
            .claims;
        assert_eq!(claims.iss, "TEAMID1234");
        assert_eq!(claims.iat, NOW);
    }

    #[tokio::test]
    async fn the_token_is_kept_for_50_minutes_then_signed_again() {
        let (_dir, config) = test_config();
        let sender = ApnsSender::new(config, StubTransport::ok());
        let dev = device("aa11", PushEnvironment::Production, &["idle"], None);
        let notice = Notice::background("idle");
        for at in [NOW, NOW + TOKEN_RENEW_SECS - 1, NOW + TOKEN_RENEW_SECS] {
            sender.send_at(&dev, &notice, at).await;
        }
        let bearers: Vec<String> = sender
            .transport()
            .requests()
            .iter()
            .map(|r| r.header("authorization").unwrap().to_string())
            .collect();
        assert_eq!(bearers[0], bearers[1]);
        assert_ne!(bearers[1], bearers[2]);
    }

    #[test]
    fn gone_tokens_and_failures_are_told_apart() {
        assert_eq!(outcome(200, ""), Outcome::Sent);
        assert_eq!(outcome(410, r#"{"reason":"Unregistered"}"#), Outcome::Gone);
        assert_eq!(
            outcome(400, r#"{"reason":"BadDeviceToken"}"#),
            Outcome::Gone
        );
        assert_eq!(
            outcome(400, r#"{"reason":"BadTopic"}"#),
            Outcome::Failed("APNs answered 400: BadTopic".into())
        );
        assert_eq!(
            outcome(500, ""),
            Outcome::Failed("APNs answered 500".into())
        );
    }

    #[tokio::test]
    async fn a_key_that_cant_be_read_is_named_by_its_path_only_and_nothing_is_sent() {
        let (dir, mut config) = test_config();
        let missing = dir.path().join("missing.p8");
        config.key_path = missing.clone();
        let err = sign_token(&config, NOW).unwrap_err();
        assert!(err.contains(&missing.display().to_string()), "{err}");
        let sender = ApnsSender::new(config, StubTransport::ok());
        let dev = device("aa11", PushEnvironment::Production, &["idle"], None);
        let got = sender.send_at(&dev, &Notice::background("idle"), NOW).await;
        assert!(matches!(got, Outcome::Failed(_)), "{got:?}");
        assert!(sender.transport().requests().is_empty());
    }

    /// A file that isn't a key: the error names the path, and none of what the file holds.
    #[test]
    fn a_bad_key_file_s_content_is_never_in_the_error() {
        let (dir, mut config) = test_config();
        let bad = dir.path().join("bad.p8");
        let secret = "-----BEGIN PRIVATE KEY-----\nTOPSECRETBYTES\n-----END PRIVATE KEY-----\n";
        std::fs::write(&bad, secret).unwrap();
        config.key_path = bad.clone();
        let err = sign_token(&config, NOW).unwrap_err();
        assert!(err.contains(&bad.display().to_string()), "{err}");
        assert!(!err.contains("TOPSECRET"), "{err}");
    }
}
