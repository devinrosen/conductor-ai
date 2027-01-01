//! The requests to another server.
//!
//! Each call asks `/health` first, which needs no key, and sends the key only once that answers as
//! conductor. Redirects aren't followed, and no error has the body, a header or the key.

use std::io::Read;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use serde_json::Value;

use super::{RemoteInfo, RemoteKey};
use crate::error::ConductorError;

/// How long a server has to answer, both requests together.
const ANSWER_LIMIT: Duration = Duration::from_secs(10);

/// The most of a body that is read: the API server's own limit for a list.
const BODY_LIMIT: u64 = 16 * 1024 * 1024;

const TIMED_OUT: &str = "connection timed out";

/// Why an answer isn't conductor's: it is JSON of another shape.
pub(super) const WRONG_SHAPE: &str = "its answer doesn't have the form of conductor's";

/// Asks another server.
#[derive(Debug, Clone, Copy)]
pub(super) struct Client {
    /// How long the server has to answer, the name lookup included.
    pub(super) limit: Duration,
}

impl Default for Client {
    fn default() -> Self {
        Client {
            limit: ANSWER_LIMIT,
        }
    }
}

/// What a server answered.
#[derive(Debug)]
pub(super) struct Answer {
    /// The conductor release it runs, from `/health`.
    pub(super) release: String,
    pub(super) body: Value,
}

/// Why there is no answer.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum CallError {
    /// Nothing answered, for this reason.
    NoAnswer(String),
    /// Something answered that isn't conductor, or not in its form.
    NotConductor(String),
    /// 401.
    KeyRefused,
    /// Another status than 200; the release, when `/health` had told it.
    Status { code: u16, release: Option<String> },
}

impl CallError {
    /// The error for the server `name` at `url`. A refused key is told by [`key_refused`], which
    /// knows the key's name.
    pub(super) fn into_error(self, name: &str, url: &str) -> ConductorError {
        let not_conductor = |what: &str| {
            format!(
                "{name} didn't answer as a conductor server ({url}): {what}. Is that the address \
                 of its server?"
            )
        };
        ConductorError::RemoteUnavailable(match self {
            CallError::NoAnswer(why) => {
                format!("{name} didn't answer ({url}): {why}. Is it on, and its server running?")
            }
            CallError::NotConductor(what) => not_conductor(&what),
            CallError::KeyRefused => not_conductor("status 401"),
            CallError::Status { code, .. } if (300..400).contains(&code) => not_conductor(
                &format!("status {code}, a redirect, which isn't followed"),
            ),
            CallError::Status { code, .. } => not_conductor(&format!("status {code}")),
        })
    }
}

/// The error for a stored key that its server refuses.
pub(super) fn key_refused(remote: &RemoteInfo) -> ConductorError {
    let RemoteInfo {
        name,
        url,
        key_name,
    } = remote;
    ConductorError::RemoteKeyRefused(format!(
        "{name} refused the key \"{key_name}\". Make a new one there with \"conductor server key \
         create <name> --role machine\", then run \"conductor server remote add {name} {url} \
         --replace\" here."
    ))
}

impl Client {
    /// `GET path` of the server at `url` with `key`, after its `/health`.
    ///
    /// The requests run on a thread of their own, because ureq's timeout leaves out the lookup of
    /// the host name. One that takes longer than the limit is left behind and ends by itself.
    pub(super) fn ask(
        self,
        url: &str,
        key: &RemoteKey,
        path: &'static str,
    ) -> Result<Answer, CallError> {
        let (tx, rx) = mpsc::channel();
        let (url, key) = (url.to_string(), key.clone());
        let deadline = Instant::now() + self.limit;
        std::thread::spawn(move || {
            let _ = tx.send(ask_now(&url, &key, path, deadline));
        });
        rx.recv_timeout(self.limit)
            .unwrap_or_else(|_| Err(CallError::NoAnswer(TIMED_OUT.to_string())))
    }
}

fn ask_now(
    url: &str,
    key: &RemoteKey,
    path: &str,
    deadline: Instant,
) -> Result<Answer, CallError> {
    let agent = ureq::AgentBuilder::new()
        .redirects(0)
        .user_agent(concat!("conductor/", env!("CARGO_PKG_VERSION")))
        .build();
    let health = get(&agent, &format!("{url}/health"), None, deadline).map_err(|e| match e {
        // `/health` needs no key: whoever asks for one there isn't conductor.
        CallError::KeyRefused => CallError::Status {
            code: 401,
            release: None,
        },
        e => e,
    })?;
    let release = match (health["status"].as_str(), health["release"].as_str()) {
        (Some("ok"), Some(release)) => release.to_string(),
        _ => return Err(CallError::NotConductor(WRONG_SHAPE.to_string())),
    };
    match get(&agent, &format!("{url}{path}"), Some(key), deadline) {
        Ok(body) => Ok(Answer { release, body }),
        Err(CallError::Status { code, .. }) => Err(CallError::Status {
            code,
            release: Some(release),
        }),
        Err(e) => Err(e),
    }
}

/// The JSON body of a 200 to `GET url`.
fn get(
    agent: &ureq::Agent,
    url: &str,
    key: Option<&RemoteKey>,
    deadline: Instant,
) -> Result<Value, CallError> {
    let left = deadline.saturating_duration_since(Instant::now());
    if left.is_zero() {
        return Err(CallError::NoAnswer(TIMED_OUT.to_string()));
    }
    let mut request = agent
        .get(url)
        .timeout(left)
        .set("Accept", "application/json");
    if let Some(key) = key {
        // ureq leaves the value of this header out of its log.
        request = request.set("Authorization", &format!("Bearer {}", key.reveal()));
    }
    let response = match request.call() {
        Ok(response) if response.status() == 200 => response,
        Ok(response) => return Err(status(response.status())),
        Err(ureq::Error::Status(401, _)) => return Err(CallError::KeyRefused),
        Err(ureq::Error::Status(code, _)) => return Err(status(code)),
        Err(ureq::Error::Transport(e)) => return Err(CallError::NoAnswer(transport_words(&e))),
    };
    let mut body = Vec::new();
    response
        .into_reader()
        .take(BODY_LIMIT + 1)
        .read_to_end(&mut body)
        .map_err(|e| CallError::NoAnswer(io_words(e.kind()).to_string()))?;
    if body.len() as u64 > BODY_LIMIT {
        return Err(CallError::NotConductor("its answer is too long".into()));
    }
    serde_json::from_slice(&body)
        .map_err(|_| CallError::NotConductor("its answer isn't JSON".into()))
}

fn status(code: u16) -> CallError {
    CallError::Status {
        code,
        release: None,
    }
}

/// A transport error in short words.
fn transport_words(error: &ureq::Transport) -> String {
    if error.kind() == ureq::ErrorKind::Dns {
        return "the name isn't known".to_string();
    }
    let mut kind = std::io::ErrorKind::Other;
    let mut source = std::error::Error::source(error);
    while let Some(e) = source {
        if e.to_string().to_ascii_lowercase().contains("certificate") {
            return "its certificate isn't valid".to_string();
        }
        if let Some(io) = e.downcast_ref::<std::io::Error>() {
            kind = io.kind();
        }
        source = e.source();
    }
    io_words(kind).to_string()
}

fn io_words(kind: std::io::ErrorKind) -> &'static str {
    use std::io::ErrorKind;
    match kind {
        // A socket's read timeout is `WouldBlock` on Unix.
        ErrorKind::TimedOut | ErrorKind::WouldBlock => TIMED_OUT,
        ErrorKind::ConnectionRefused => "connection refused",
        ErrorKind::ConnectionReset
        | ErrorKind::ConnectionAborted
        | ErrorKind::BrokenPipe
        | ErrorKind::UnexpectedEof => "the connection was closed",
        _ => "the connection failed",
    }
}
