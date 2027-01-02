//! The pool routes (#4038), the pool assignments (#4086) and the queue's routes (#4147, #4148) as `main.rs`
//! mounts them: who may call them, under which host names, and the `pools_changed` event. runkon's
//! own tests cover what the pool routes do, and `queue_contract.rs` what the queue's answer.
//!
//! A server that never had a key (#4538) takes no change, from this machine either, and answers a
//! read only from this machine: the check in front of every route decides that, for runkon's pool
//! and queue routes and `/api/events` too.

use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use crate::common;
use common::{get_raw, gunzip, key_check, raw_client};

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::Request;
use axum::Router;
use chrono::{DateTime, Utc};
use conductor_core::config::Config;
use conductor_core::queue::pools::{open_pools, set_pool_size, ChangeWatcher, PoolOps};
use conductor_core::server_keys;
use conductor_core::test_helpers::open_test_db_file;
use conductor_core::test_helpers::queue_fixture as fx;
use conductor_server::auth::{KeyCheck, NO_KEY_MESSAGE, SERVER_HAS_NO_KEY};
use conductor_server::checks::with_checks;
use conductor_server::events::ConductorEvent;
use conductor_server::fallback::app_router;
use conductor_server::state::AppState;
use conductor_server::{pool_assignments, pools, queue_routes};
use http_body_util::BodyExt;
use reqwest::{Method, StatusCode};
use runkon_http::LiveUpdates;
use serde_json::{json, Value};
use tower::ServiceExt;

const TOKEN: &str = "test-token-4038";
const AGENT: &str = "/api/pools/agent/capacity";
const ASSIGNMENTS: &str = "/api/pool-assignments";
const PAUSE: &str = "/api/queue/pause";
const TAILSCALE_HOST: &str = "mac.example.ts.net";

/// A database with the pools of the contract fixture, and the server's state on it.
struct Db {
    dir: tempfile::TempDir,
    state: AppState,
    /// The ID of one queue item.
    item: String,
    /// The time the database was seeded at. The routes read the real clock themselves (runkon-http
    /// for the pools and the queue), so this is the real clock, read once: what the fixture seeds
    /// ends hours after it, which a slow test or a clock set back by seconds doesn't reach (#4448).
    now: DateTime<Utc>,
}

impl Db {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("conductor.db");
        let conn = open_test_db_file(&path);
        let now = Utc::now();
        let fixture = fx::seed_at(&conn, now);
        fx::pools_at(&conn, &fixture, now);
        let item = fixture.item(fx::GATED).to_string();
        let state = AppState::new(conn, Config::default(), path, 64);
        Db {
            dir,
            state,
            item,
            now,
        }
    }

    /// The pools as another process sees them.
    fn pools(&self) -> PoolOps {
        open_pools(&self.dir.path().join("conductor.db")).unwrap()
    }

    fn agent_places(&self) -> u32 {
        let agent = self.pools().get("agent", self.now).unwrap();
        agent.size.limit().expect("the agents' pool has a size")
    }

    /// The pool of `review-pr` runs started outside the queue.
    fn review_pool(&self) -> Option<String> {
        use conductor_core::queue::assignments::{resolve, Runs};
        let conn = conductor_core::db::open_database(&self.state.db_path).unwrap();
        let queue = Config::default().queue;
        let found = resolve(&conn, &queue, "review-pr", None, Runs::Outside, self.now);
        found.unwrap().pool
    }

    /// The key check over this database ([`key_check`]).
    fn keys(&self, token: Option<&str>) -> Arc<KeyCheck> {
        key_check(&self.state.db_path, token)
    }

    /// The app on `port`, wired as in `main.rs`.
    fn app(&self, port: u16, hosts: &[&str], token: Option<&str>) -> Router {
        let hosts: Vec<String> = hosts.iter().map(|host| host.to_string()).collect();
        let bind = [127, 0, 0, 1].into();
        let config = pools::http_config(bind, port, &hosts).unwrap();
        let keys = self.keys(token);
        let routes = pools::router(
            self.pools(),
            &self.state.db_path,
            config.clone(),
            keys.clone(),
        )
        .merge(pool_assignments::router(keys.clone()))
        .merge(queue_routes::router(
            self.pools(),
            config.clone(),
            keys.clone(),
        ));
        let app = app_router().merge(routes);
        with_checks(app, &config, keys, port, self.state.timings.clone())
            .with_state(self.state.clone())
    }

    /// Serve the app on a loopback socket. Returns its address.
    async fn serve(&self, hosts: &[&str], token: Option<&str>) -> SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = self.app(addr.port(), hosts, token);
        tokio::spawn(async move {
            let app = app.into_make_service_with_connect_info::<SocketAddr>();
            axum::serve(listener, app).await.unwrap();
        });
        addr
    }
}

/// Ask for three agent places, with `headers`.
async fn set_agent(addr: SocketAddr, headers: &[(&str, &str)]) -> (StatusCode, String) {
    let mut request = reqwest::Client::new()
        .put(format!("http://{addr}{AGENT}"))
        .json(&json!({"capacity": 3}));
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let response = request.send().await.unwrap();
    (response.status(), response.text().await.unwrap())
}

fn json_of(text: &str) -> Value {
    serde_json::from_str(text).unwrap_or_else(|e| panic!("{e}: {text:?}"))
}

/// A peer on this machine.
fn here() -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], 4000))
}

/// A peer on another machine.
fn other() -> SocketAddr {
    SocketAddr::from(([192, 168, 1, 100], 4000))
}

/// The body of the 401 of a server that never had a key.
fn no_key_body() -> Value {
    json!({
        "code": SERVER_HAS_NO_KEY,
        "message": NO_KEY_MESSAGE,
        "ids": [],
        "error": NO_KEY_MESSAGE,
    })
}

/// The answer of `app` to `method path` from `peer` (none: nothing says where it comes from),
/// under `localhost:3000`, with `headers`, and with `body` as JSON if any.
async fn call(
    app: &Router,
    method: &Method,
    path: &str,
    peer: Option<SocketAddr>,
    headers: &[(&str, &str)],
    body: Option<&Value>,
) -> axum::response::Response {
    let mut request = Request::builder()
        .method(method.clone())
        .uri(path)
        .header("host", "localhost:3000");
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let body = match body {
        Some(body) => {
            request = request.header("content-type", "application/json");
            Body::from(body.to_string())
        }
        None => Body::empty(),
    };
    let mut request = request.body(body).unwrap();
    if let Some(peer) = peer {
        request.extensions_mut().insert(ConnectInfo(peer));
    }
    app.clone().oneshot(request).await.unwrap()
}

/// `response` is the 401 of a server that never had a key: `WWW-Authenticate: Bearer` and the
/// `server_has_no_key` body.
async fn assert_no_key_refused(response: axum::response::Response, case: &str) {
    assert_eq!(response.status(), 401, "{case}");
    assert_eq!(response.headers()["www-authenticate"], "Bearer", "{case}");
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let body: Value = serde_json::from_slice(&body).unwrap_or_else(|e| panic!("{case}: {e}"));
    assert_eq!(body, no_key_body(), "{case}");
}

/// The IDs of the queue's items, in their order.
fn queue_order(db: &Path) -> Vec<String> {
    let conn = conductor_core::db::open_database(db).unwrap();
    let items = conductor_core::queue::list_items(&conn).unwrap();
    items.into_iter().map(|item| item.id).collect()
}

#[tokio::test]
async fn a_size_is_set_and_reset_with_a_person_key() {
    let db = Db::new();
    let right = format!("Bearer {}", db.make_key("iPhone"));
    let addr = db.serve(&[], None).await;
    let origin = format!("http://{addr}");
    let headers = [
        ("origin", origin.as_str()),
        ("authorization", right.as_str()),
    ];
    let (status, body) = set_agent(addr, &headers).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(json_of(&body)["pools"][0]["capacity"], 3);
    assert_eq!(db.agent_places(), 3);

    let reset = reqwest::Client::new().delete(format!("http://{addr}{AGENT}"));
    let reset = reset.header("authorization", &right).send().await.unwrap();
    assert_eq!(reset.status(), 200);
    let reset: Value = reset.json().await.unwrap();
    assert_eq!(reset["had_override"], true);
    assert_eq!(db.agent_places(), 2);
}

/// A command run with `conductor queue pool run` (#4153) has its own label.
#[tokio::test]
async fn a_command_with_a_place_is_listed_with_its_label() {
    let db = Db::new();
    let conn = conductor_core::db::open_database(&db.state.db_path).unwrap();
    // Its paused variant has such a command.
    fx::pause_at(&conn, db.now);
    let addr = db.serve(&[], None).await;
    let url = format!("http://{addr}/api/pools");
    let list: Value = reqwest::get(url).await.unwrap().json().await.unwrap();
    let pools = list["pools"].as_array().unwrap();
    let pool = pools.iter().find(|p| p["key"] == "simulator").unwrap();
    let holder = &pool["holders"][0];
    assert_eq!(holder["holder"]["kind"], "process");
    assert_eq!(holder["label"], "ui-test.sh (pid 4242)");
    assert_eq!(pool["capacity"], 1);
}

/// Without a key a pool change is refused from this machine too, and a read answered only there.
#[tokio::test]
async fn a_pool_change_without_a_key_is_refused_from_anywhere_and_a_read_answered_only_here() {
    let db = Db::new();
    let app = db.app(3000, &[], None);
    let size = json!({"capacity": 3});
    for (method, path, peer, expected) in [
        (Method::PUT, AGENT, Some(other()), 401),
        (Method::DELETE, AGENT, Some(other()), 401),
        (Method::PUT, AGENT, Some(here()), 401),
        (Method::DELETE, AGENT, Some(here()), 401),
        // Nothing says where it comes from.
        (Method::PUT, AGENT, None, 401),
        (Method::GET, "/api/pools", Some(other()), 401),
        (Method::GET, "/api/pools", None, 401),
        (Method::GET, "/api/pools", Some(here()), 200),
    ] {
        let response = call(&app, &method, path, peer, &[], Some(&size)).await;
        let case = format!("{method} {path} from {peer:?}");
        if expected == 401 {
            assert_no_key_refused(response, &case).await;
        } else {
            assert_eq!(response.status(), expected, "{case}");
        }
    }
    assert_eq!(db.agent_places(), 1);
}

#[tokio::test]
async fn a_change_by_a_foreign_page_is_refused() {
    let db = Db::new();
    let addr = db.serve(&[], None).await;
    for header in [
        ("origin", "https://example.com"),
        ("origin", "http://localhost:1"),
        ("sec-fetch-site", "cross-site"),
    ] {
        let (status, body) = set_agent(addr, &[header]).await;
        assert_eq!(status, 403, "{header:?}: {body}");
    }
    assert_eq!(db.agent_places(), 1);
}

#[tokio::test]
async fn the_token_guards_reads_and_changes() {
    let db = Db::new();
    let addr = db.serve(&[], Some(TOKEN)).await;
    for auth in [None, Some("Bearer wrong")] {
        let headers: Vec<(&str, &str)> = auth.iter().map(|a| ("authorization", *a)).collect();
        let (status, _) = set_agent(addr, &headers).await;
        assert_eq!(status, 401, "{auth:?}");
        let mut read = reqwest::Client::new().get(format!("http://{addr}/api/pools"));
        if let Some(auth) = auth {
            read = read.header("authorization", auth);
        }
        assert_eq!(read.send().await.unwrap().status(), 401, "{auth:?}");
    }
    assert_eq!(db.agent_places(), 1);
    let right = format!("Bearer {TOKEN}");
    let (status, body) = set_agent(addr, &[("authorization", &right)]).await;
    assert_eq!(status, 200, "{body}");
}

/// The queue and one item of it need the token when there is one, and a name the server has. A
/// server without a key answers them only under this machine's name: under another name it has,
/// as through `tailscale serve`, the caller is elsewhere.
#[tokio::test]
async fn the_queues_reads_need_the_token_and_a_known_host() {
    // The keys are in the database: a server without one is over another database.
    let db = Db::new();
    let open_db = Db::new();
    let get = |addr: SocketAddr, path: &str, headers: &[(&str, &str)]| {
        let mut request = reqwest::Client::new().get(format!("http://{addr}{path}"));
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        request.send()
    };
    let right = format!("Bearer {TOKEN}");
    let guarded = db.serve(&[], Some(TOKEN)).await;
    let open = open_db.serve(&[TAILSCALE_HOST], None).await;
    let paths = [
        ("/api/queue".to_string(), "/api/queue".to_string()),
        (
            format!("/api/queue/{}", db.item),
            format!("/api/queue/{}", open_db.item),
        ),
    ];
    for (path, open_path) in &paths {
        let (path, open_path) = (path.as_str(), open_path.as_str());
        for (headers, expected) in [
            (vec![], 401),
            (vec![("authorization", "Bearer wrong")], 401),
            (vec![("authorization", right.as_str())], 200),
        ] {
            let response = get(guarded, path, &headers).await.unwrap();
            assert_eq!(response.status(), expected, "{path} with {headers:?}");
        }
        for (host, expected, code) in [
            ("localhost", 200, None),
            (TAILSCALE_HOST, 401, Some(SERVER_HAS_NO_KEY)),
            ("evil.example", 403, Some("foreign_host")),
        ] {
            let path = open_path;
            let response = get(open, path, &[("host", host)]).await.unwrap();
            assert_eq!(response.status(), expected, "{path} under {host}");
            let body: Value = response.json().await.unwrap();
            if let Some(code) = code {
                assert_eq!(body["code"], code, "{path} under {host}: {body}");
            } else {
                assert_ne!(body["code"], "foreign_host", "{path} under {host}: {body}");
            }
        }
    }
}

/// The queue's router asks for the token itself too, and shows the queue to another machine.
#[tokio::test]
async fn the_queue_router_alone_needs_the_token_too() {
    let db = Db::new();
    let config = pools::http_config([127, 0, 0, 1].into(), 3000, &[]).unwrap();
    let keys = db.keys(Some(TOKEN));
    let app = queue_routes::router(db.pools(), config, keys).with_state(db.state.clone());
    let other: SocketAddr = "192.168.1.100:4000".parse().unwrap();
    for (auth, expected) in [("Bearer wrong", 401), ("Bearer test-token-4038", 200)] {
        let mut request = Request::builder()
            .uri("/api/queue")
            .header("host", "localhost")
            .header("authorization", auth)
            .body(Body::empty())
            .unwrap();
        request.extensions_mut().insert(ConnectInfo(other));
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), expected, "{auth}");
    }
}

/// The reply of `app` to a pause of the queue, and to a retry that conductor has a route of its own
/// for, asked with `headers` from `peer`.
async fn change_queue(
    app: &Router,
    item: &str,
    peer: Option<SocketAddr>,
    headers: &[(&str, &str)],
) -> [(StatusCode, String); 2] {
    let pause = Request::builder().method(Method::PUT).uri(PAUSE);
    let retry = Request::builder()
        .method(Method::POST)
        .uri(format!("/api/queue/{item}/fix-from-note"));
    let mut replies = Vec::new();
    for mut request in [pause, retry] {
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let mut request = request
            .header("content-type", "application/json")
            .body(Body::from(json!({"reason": "release"}).to_string()))
            .unwrap();
        if let Some(peer) = peer {
            request.extensions_mut().insert(ConnectInfo(peer));
        }
        let response = app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let body = response.into_body().collect().await.unwrap().to_bytes();
        replies.push((status, String::from_utf8(body.to_vec()).unwrap()));
    }
    replies.try_into().unwrap()
}

/// With a token, whoever has it may change the queue, from any machine. Without one no one may,
/// from this machine either (#4538).
#[tokio::test]
async fn a_queue_change_needs_a_key_in_use_from_any_machine() {
    // The keys are in the database: a server without one is over another database.
    let db = Db::new();
    let open_db = Db::new();
    let paused = |db: &Db| {
        let conn = conductor_core::db::open_database(&db.state.db_path).unwrap();
        conductor_core::queue::read_pause(&conn).unwrap().is_some()
    };
    let here: SocketAddr = "127.0.0.1:4000".parse().unwrap();
    let other: SocketAddr = "192.168.1.100:4000".parse().unwrap();
    let host = ("host", "localhost:3000");

    let open = open_db.app(3000, &[], None);
    for peer in [Some(here), Some(other), None] {
        for (status, body) in change_queue(&open, &open_db.item, peer, &[host]).await {
            assert_eq!(status, 401, "{peer:?}: {body}");
            assert_eq!(json_of(&body), no_key_body(), "{peer:?}");
        }
    }
    assert!(!paused(&open_db));

    let guarded = db.app(3000, &[], Some(TOKEN));
    for auth in [None, Some("Bearer wrong")] {
        let mut headers = vec![host];
        headers.extend(auth.map(|auth| ("authorization", auth)));
        for peer in [here, other] {
            for (status, body) in change_queue(&guarded, &db.item, Some(peer), &headers).await {
                assert_eq!(status, 401, "{auth:?} from {peer}: {body}");
            }
        }
    }
    assert!(!paused(&db));

    let right = format!("Bearer {TOKEN}");
    let headers = [host, ("authorization", right.as_str())];
    let [pause, retry] = change_queue(&guarded, &db.item, Some(other), &headers).await;
    assert_eq!(pause.0, 200, "{}", pause.1);
    // Allowed too, and then refused: the item is at a gate, not failed.
    assert_eq!(retry.0, 409, "{}", retry.1);
    assert!(paused(&db));
}

/// The token doesn't open a host name the server doesn't have.
#[tokio::test]
async fn a_queue_change_needs_a_known_host() {
    let db = Db::new();
    let other: SocketAddr = "192.168.1.100:4000".parse().unwrap();
    let right = format!("Bearer {TOKEN}");
    let app = db.app(3000, &[TAILSCALE_HOST], Some(TOKEN));
    for (host, expected) in [("evil.example", [403, 403]), (TAILSCALE_HOST, [200, 409])] {
        let headers = [("host", host), ("authorization", right.as_str())];
        let replies = change_queue(&app, &db.item, Some(other), &headers).await;
        for ((status, body), expected) in replies.into_iter().zip(expected) {
            assert_eq!(status, expected, "{host}: {body}");
            let refused = body.contains("foreign_host");
            assert_eq!(refused, expected == 403, "{host}: {body}");
        }
    }
}

/// The queue's router asks for the token on its own changes too, when nothing in front of it does.
#[tokio::test]
async fn the_queue_router_alone_guards_the_changes_too() {
    let db = Db::new();
    let config = pools::http_config([127, 0, 0, 1].into(), 3000, &[]).unwrap();
    let keys = db.keys(Some(TOKEN));
    let app = queue_routes::router(db.pools(), config, keys).with_state(db.state.clone());
    let here: SocketAddr = "127.0.0.1:4000".parse().unwrap();
    let wrong = [("host", "localhost"), ("authorization", "Bearer wrong")];
    for (status, body) in change_queue(&app, &db.item, Some(here), &wrong).await {
        assert_eq!(status, 401, "{body}");
    }
}

/// The router asks for the token itself, also when nothing in front of it does.
#[tokio::test]
async fn the_pool_router_alone_needs_the_token_too() {
    let db = Db::new();
    let config = pools::http_config([127, 0, 0, 1].into(), 3000, &[]).unwrap();
    let keys = db.keys(Some(TOKEN));
    let app: Router = pools::router(db.pools(), &db.state.db_path, config, keys);
    for (auth, expected) in [("Bearer wrong", 401), ("Bearer test-token-4038", 200)] {
        let request = Request::builder()
            .uri("/api/pools")
            .header("host", "localhost")
            .header("authorization", auth)
            .body(Body::empty())
            .unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), expected, "{auth}");
    }
}

/// A server bound to one address answers under it, and one bound to every address under no
/// address but loopback.
#[tokio::test]
async fn the_bind_address_is_a_host_name() {
    let db = Db::new();
    for (bind, host, expected) in [
        ("10.0.0.5", "10.0.0.5:3000", 200),
        ("fd00::5", "[fd00::5]:3000", 200),
        ("0.0.0.0", "10.0.0.5:3000", 403),
        ("::", "[fd00::5]:3000", 403),
    ] {
        let config = pools::http_config(bind.parse().unwrap(), 3000, &[]).unwrap();
        let app: Router = pools::router(db.pools(), &db.state.db_path, config, db.keys(None));
        let request = Request::builder()
            .uri("/api/pools")
            .header("host", host)
            .body(Body::empty())
            .unwrap();
        let response = app.oneshot(request).await.unwrap();
        assert_eq!(response.status(), expected, "{host} on {bind}");
    }
}

/// `tailscale serve` forwards from loopback, with the tailnet's name in `Host`. That is a caller
/// elsewhere, so it brings a key.
#[tokio::test]
async fn another_host_name_needs_web_hosts() {
    let db = Db::new();
    let right = format!("Bearer {}", db.make_key("iPhone"));
    let host = [("host", TAILSCALE_HOST), ("authorization", right.as_str())];

    let addr = db.serve(&[], None).await;
    let (status, body) = set_agent(addr, &host).await;
    assert_eq!(status, 403, "{body}");
    let body = json_of(&body);
    assert_eq!(body["code"], "foreign_host");
    assert_eq!(body["ids"], json!([]));
    let message = body["message"].as_str().unwrap();
    for part in [TAILSCALE_HOST, "`[server] hosts`", "restart"] {
        assert!(message.contains(part), "{part:?} in {message}");
    }
    assert_eq!(db.agent_places(), 1);

    // Conductor's other routes check the name too (#4051).
    let queue = reqwest::Client::new().get(format!("http://{addr}/api/queue"));
    let queue = queue
        .header("host", TAILSCALE_HOST)
        .header("authorization", &right);
    let queue = queue.send().await.unwrap();
    assert_eq!(queue.status(), 403);
    let queue: Value = queue.json().await.unwrap();
    assert_eq!(queue["code"], "foreign_host", "{queue}");

    let addr = db.serve(&[TAILSCALE_HOST], None).await;
    let (status, body) = set_agent(addr, &host).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(db.agent_places(), 3);
}

/// With `tailscale status --json` naming this machine, the pool routes answer under that name
/// without a `[server] hosts` entry, and still refuse another one.
#[cfg(unix)]
#[tokio::test]
async fn the_tailscale_name_needs_no_web_hosts() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let stub = dir.path().join("tailscale");
    let status = format!(
        r#"{{"Self": {{"DNSName": "{TAILSCALE_HOST}.", "TailscaleIPs": ["100.64.0.1"]}}}}"#
    );
    std::fs::write(&stub, format!("#!/bin/sh\ncat <<'EOF'\n{status}\nEOF\n")).unwrap();
    std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
    let config = conductor_core::config::ServerConfig::default();
    let hosts = conductor_server::tailscale::accepted_hosts(&config, &stub).await;
    assert_eq!(hosts, [TAILSCALE_HOST, "100.64.0.1"]);

    let db = Db::new();
    // A caller under the tailnet's name is elsewhere, so it brings a key.
    let right = format!("Bearer {}", db.make_key("iPhone"));
    let hosts: Vec<&str> = hosts.iter().map(String::as_str).collect();
    let addr = db.serve(&hosts, None).await;
    let get = |host: &'static str| {
        let request = reqwest::Client::new().get(format!("http://{addr}/api/pools"));
        request
            .header("host", host)
            .header("authorization", &right)
            .send()
    };
    let response = get(TAILSCALE_HOST).await.unwrap();
    assert_eq!(response.status(), 200);

    let response = get("evil.example").await.unwrap();
    assert_eq!(response.status(), 403);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["code"], "foreign_host");
}

#[tokio::test]
async fn only_the_pool_paths_are_runkons() {
    let db = Db::new();
    let addr = db.serve(&[], None).await;
    let get = |path: &str| reqwest::get(format!("http://{addr}{path}"));
    for path in ["/api/pools/agent/nope", "/api/pools/agent/capacity/x"] {
        let response = get(path).await.unwrap();
        assert_eq!(response.status(), 404, "{path}");
        let body: Value = response.json().await.unwrap();
        assert_eq!(body["error"], format!("no such API route: GET {path}"));
        assert_eq!(body["message"], body["error"], "{path}");
        assert_eq!(body["code"], "no_such_route", "{path}");
    }
    let lane = get("/api/pools/merge:alpha~2Fmain").await.unwrap();
    let lane: Value = lane.json().await.unwrap();
    assert_eq!(lane["key"], "merge:alpha/main");
}

/// `GET /api/pools` lists the running steps in no pool beside runkon's pools (#4189), and a
/// single pool's answer stays runkon's.
#[tokio::test]
async fn the_pool_list_has_the_running_steps_in_no_pool() {
    use conductor_core::test_helpers::{insert_test_wf_run, insert_test_wf_step};
    let db = Db::new();
    {
        let conn = conductor_core::db::open_database(&db.state.db_path).unwrap();
        insert_test_wf_run(&conn, "01RUNLINT", "lint-only", "running", None);
        insert_test_wf_step(
            &conn,
            "01STEPLINT",
            "01RUNLINT",
            "lint",
            "script",
            "running",
            0,
            "2026-12-21T10:00:00Z",
            None,
            None,
        );
    }
    let addr = db.serve(&[], None).await;
    let list: Value = reqwest::get(format!("http://{addr}/api/pools"))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(list["pools"].is_array(), "{list}");
    let unpooled = list["unpooled"].as_array().unwrap();
    let lint = unpooled
        .iter()
        .find(|step| step["run_id"] == "01RUNLINT")
        .unwrap_or_else(|| panic!("{list}"));
    assert_eq!(lint["step"], "lint");
    assert_eq!(lint["workflow"], "lint-only");
    assert_eq!(lint["since"], "2026-12-21T10:00:00Z");
    assert_eq!(lint["ticket"], Value::Null);

    let one: Value = reqwest::get(format!("http://{addr}/api/pools/agent"))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(one.get("unpooled").is_none(), "{one}");
}

/// runkon-http's answers pass through the server's gzip too (#4505): a pool list of 1 KB or more
/// comes gzipped to a client that asks, and unpacked it is the answer a client without the header
/// gets, which has no `Content-Encoding`.
#[tokio::test]
async fn a_large_pool_list_is_gzipped_for_a_client_that_asks() {
    use conductor_core::test_helpers::{insert_test_wf_run, insert_test_wf_step};
    let db = Db::new();
    {
        let conn = conductor_core::db::open_database(&db.state.db_path).unwrap();
        for i in 0..20 {
            let run = format!("01RUNGZIP{i:02}");
            insert_test_wf_run(&conn, &run, "lint-only", "running", None);
            insert_test_wf_step(
                &conn,
                &format!("01STEPGZIP{i:02}"),
                &run,
                "lint",
                "script",
                "running",
                0,
                "2026-12-21T10:00:00Z",
                None,
                None,
            );
        }
    }
    let addr = db.serve(&[], None).await;
    let client = raw_client();
    let url = format!("http://{addr}/api/pools");

    let (plain_encoding, plain) = get_raw(&client, &url, false).await;
    assert!(plain_encoding.is_none());
    assert!(plain.len() >= 1024, "a large list: {} bytes", plain.len());

    let (encoding, gzipped) = get_raw(&client, &url, true).await;
    assert_eq!(encoding.as_deref(), Some("gzip"));
    let unpacked = gunzip(&gzipped);
    assert_eq!(unpacked, plain.to_vec());
}

/// A holder or waiter of `GET /api/pools` whose run belongs to a queue item carries the item's
/// `item_id` (#4264): here a `prepare-merge` run that waits for an agent, and the merge lane's
/// queue item holder.
#[tokio::test]
async fn the_pool_list_names_the_queue_item_of_a_holder_and_a_waiter() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("conductor.db");
    let conn = open_test_db_file(&path);
    let now = Utc::now();
    let fixture = fx::seed_at(&conn, now);
    fx::pools_at(&conn, &fixture, now);
    let (preparing, prepare_run) = fx::prepare_waiter_at(&conn, &fixture, now);
    let merging = fixture.item(fx::MERGING).to_string();
    let state = AppState::new(conn, Config::default(), path, 64);
    let item = merging.clone();
    let db = Db {
        dir,
        state,
        item,
        now,
    };
    let addr = db.serve(&[], None).await;
    let list: Value = reqwest::get(format!("http://{addr}/api/pools"))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let agent = list["pools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|pool| pool["key"] == "agent")
        .unwrap_or_else(|| panic!("{list}"));
    let waiter = agent["waiters"]
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["holder"]["run_id"] == prepare_run.as_str())
        .unwrap_or_else(|| panic!("{agent}"));
    assert_eq!(waiter["item_id"], preparing.as_str(), "{waiter}");

    let lane = list["pools"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|pool| pool["holders"].as_array().unwrap())
        .find(|h| h["holder"]["kind"] == "queue_item")
        .unwrap_or_else(|| panic!("{list}"));
    assert_eq!(lane["item_id"], merging.as_str(), "{lane}");

    let one: Value = reqwest::get(format!("http://{addr}/api/pools/agent"))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    // A single pool's answer stays runkon's.
    for side in ["holders", "waiters"] {
        for entry in one[side].as_array().unwrap() {
            assert!(entry.get("item_id").is_none(), "{one}");
        }
    }
}

/// A command of `queue pool run` in a run of a queue item (#4808) has, in `GET /api/pools`, the
/// `command` that `queue pool list --json` gives it, and the item of its run.
#[tokio::test]
async fn the_pool_list_says_which_run_and_item_a_command_is_for() {
    use conductor_core::queue::pool_run::{check_pool_name, Caller, PoolLine, Turn};
    use conductor_core::queue::pools::pool_overview_json;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("conductor.db");
    let conn = open_test_db_file(&path);
    let now = Utc::now();
    let fixture = fx::seed_at(&conn, now);
    fx::pools_at(&conn, &fixture, now);
    let item = fixture.item(fx::RUNNING).to_string();
    let run = conductor_core::queue::get_item(&conn, &item)
        .unwrap()
        .workflow_run_id
        .unwrap();
    let state = AppState::new(conn, Config::default(), path.clone(), 64);
    let db = Db {
        dir,
        state,
        item: item.clone(),
        now,
    };

    let conn = conductor_core::db::open_database(&path).unwrap();
    let config = Config::default();
    let caller = Caller {
        run_id: Some(run.clone()),
        step: Some("implement".to_string()),
        under: Vec::new(),
        pid: 4242,
        label: None,
        worktree: None,
    };
    let command = ["/x/ui-test.sh", "--token", "s3cret"].map(str::to_string);
    let pool = check_pool_name("simulator").unwrap();
    let mut line = PoolLine::new(&conn, &config, pool, &caller, &command).unwrap();
    assert_eq!(line.try_start(Utc::now()).unwrap(), Turn::HasPlace);
    let id = line.holder_env();
    let holder_of = |list: &Value| -> Value {
        let pools = list["pools"].as_array().unwrap().iter();
        let mut holders = pools.flat_map(|pool| pool["holders"].as_array().unwrap());
        let found = holders.find(|h| h["holder"]["id"] == id.as_str());
        found
            .cloned()
            .unwrap_or_else(|| panic!("no holder {id}: {list}"))
    };

    let addr = db.serve(&[], None).await;
    let list: Value = reqwest::get(format!("http://{addr}/api/pools"))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let served = holder_of(&list);
    assert_eq!(
        served["command"],
        json!({
            "program": "ui-test.sh",
            "purpose": null,
            "run_id": run,
            "step": "implement",
        }),
        "{served}"
    );
    assert_eq!(served["item_id"], item.as_str(), "{served}");
    let listed = holder_of(&pool_overview_json(&conn, &config.queue, Utc::now()).unwrap());
    assert_eq!(served["command"], listed["command"]);
    assert_eq!(served["holder"], listed["holder"]);
    // `item_id` is in `GET /api/pools` only.
    assert!(listed.get("item_id").is_none(), "{listed}");
    let shown = served.to_string();
    for hidden in ["--token", "s3cret", "/x/"] {
        assert!(!shown.contains(hidden), "{hidden} in {shown}");
    }
    // A run holder has no `command`.
    let run_holder = list["pools"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|pool| pool["holders"].as_array().unwrap())
        .find(|h| h["holder"]["kind"] == "run")
        .unwrap_or_else(|| panic!("{list}"));
    assert!(run_holder.get("command").is_none(), "{run_holder}");
}

/// The `external` pool (#4274) is listed with its holder and its item, and has no size to set.
#[tokio::test]
async fn the_external_pool_is_listed_and_its_size_can_not_be_set() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("conductor.db");
    let conn = open_test_db_file(&path);
    let now = Utc::now();
    let fixture = fx::seed_at(&conn, now);
    let item = fixture.item(fx::RUNNING).to_string();
    let run = conductor_core::queue::get_item(&conn, &item).unwrap();
    let run = run.workflow_run_id.unwrap();
    let step = "wait-for-pr-checks";
    conductor_core::queue::give_step_an_external_place_at(&conn, &run, step, now);
    let state = AppState::new(conn, Config::default(), path, 64);
    let db = Db {
        dir,
        state,
        item: item.clone(),
        now,
    };
    let right = format!("Bearer {}", db.make_key("iPhone"));
    let addr = db.serve(&[], None).await;

    let url = format!("http://{addr}/api/pools");
    let client = reqwest::Client::new();
    let listed = client.get(&url).header("authorization", &right);
    let list: Value = listed.send().await.unwrap().json().await.unwrap();
    let pools = list["pools"].as_array().unwrap();
    let pool = pools.iter().find(|pool| pool["key"] == "external");
    let pool = pool.unwrap_or_else(|| panic!("{list}"));
    assert_eq!(pool["external"], true, "{pool}");
    assert_eq!(pool["unlimited"], true, "{pool}");
    assert!(pool["capacity"].is_null(), "{pool}");
    let holder = &pool["holders"][0];
    assert_eq!(holder["holder"]["step"], "wait-for-pr-checks", "{pool}");
    assert_eq!(holder["item_id"], item.as_str(), "{pool}");

    let capacity = format!("{url}/external/capacity");
    let set = client.put(&capacity).json(&json!({"capacity": 3}));
    for request in [set, client.delete(&capacity)] {
        let response = request
            .header("authorization", &right)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 422);
        let refused: Value = response.json().await.unwrap();
        assert_eq!(refused["code"], "pool_unlimited", "{refused}");
    }
}

/// Read events from `stream` until the one named `name`. Returns what came before it too.
async fn events_until(stream: &mut reqwest::Response, name: &str) -> String {
    let mut text = String::new();
    while !(text.contains(&format!("event: {name}\n")) && text.ends_with("\n\n")) {
        let chunk = tokio::time::timeout(Duration::from_secs(30), stream.chunk())
            .await
            .unwrap_or_else(|_| panic!("no {name} on /api/events: {text:?}"))
            .unwrap()
            .expect("/api/events ended");
        text.push_str(std::str::from_utf8(&chunk).unwrap());
    }
    text
}

fn set_size(db: &Path, capacity: u32, now: DateTime<Utc>) {
    let pools = open_pools(db).unwrap();
    set_pool_size(&pools, "agent", capacity, None, now).unwrap();
}

#[tokio::test]
async fn a_size_set_by_another_process_reaches_the_event_stream() {
    let db = Db::new();
    let addr = db.serve(&[], None).await;
    let mut stream = reqwest::get(format!("http://{addr}/api/events"))
        .await
        .unwrap();

    let watcher = ChangeWatcher::new(db.pools());
    let live = LiveUpdates::with_interval(watcher, Duration::from_millis(100));
    let forwarder = tokio::spawn(pools::forward_pool_changes(
        live.clone(),
        db.state.events.clone(),
    ));
    // The pools were read once, so a change from here on is seen.
    assert!(live.subscribe().next().await.is_some());

    set_size(&db.dir.path().join("conductor.db"), 4, db.now);
    let seen = events_until(&mut stream, "pools_changed").await;
    assert!(
        seen.contains(r#"{"event":"pools_changed","data":{}}"#),
        "{seen}"
    );

    // It is still conductor's stream.
    db.state.events.emit(ConductorEvent::QueueChanged {});
    events_until(&mut stream, "queue_changed").await;

    live.close();
    tokio::time::timeout(Duration::from_secs(30), forwarder)
        .await
        .expect("the forwarder ends with its source")
        .unwrap();
}

// ---------------------------------------------------------------------------------------
// The assignments
// ---------------------------------------------------------------------------------------

/// Give `review-pr` runs the agents' pool, with `headers`.
async fn assign_reviews(addr: SocketAddr, headers: &[(&str, &str)]) -> (StatusCode, String) {
    let mut request = reqwest::Client::new()
        .put(format!("http://{addr}{ASSIGNMENTS}"))
        .json(&json!({"workflow": "review-pr", "pool": "agent"}));
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let response = request.send().await.unwrap();
    (response.status(), response.text().await.unwrap())
}

#[tokio::test]
async fn a_pool_is_assigned_and_unassigned_with_a_person_key() {
    let db = Db::new();
    let right = format!("Bearer {}", db.make_key("iPhone"));
    let addr = db.serve(&[], None).await;
    let origin = format!("http://{addr}");
    let headers = [
        ("origin", origin.as_str()),
        ("authorization", right.as_str()),
    ];
    let (status, body) = assign_reviews(addr, &headers).await;
    assert_eq!(status, 200, "{body}");
    let body = json_of(&body);
    assert_eq!(body["assigned"][0]["runs"], "outside", "the default");
    assert!(body["message"].as_str().unwrap().contains("review-pr"));
    assert_eq!(db.review_pool().as_deref(), Some("agent"));

    let url = format!("http://{addr}{ASSIGNMENTS}?workflow=review-pr");
    let removed = reqwest::Client::new()
        .delete(url)
        .header("authorization", &right);
    let removed = removed.send().await.unwrap();
    assert_eq!(removed.status(), 200);
    let removed: Value = removed.json().await.unwrap();
    assert_eq!(removed["removed"][0]["pool"], "agent");
    assert_eq!(db.review_pool(), None);
}

/// Without a key an assignment is refused from this machine too, and the list answered only there.
#[tokio::test]
async fn an_assignment_without_a_key_is_refused_from_anywhere_and_the_list_answered_only_here() {
    let db = Db::new();
    let app = db.app(3000, &[], None);
    let remove = format!("{ASSIGNMENTS}?workflow=review-pr");
    let assignment = json!({"workflow": "review-pr", "pool": "agent"});
    for (method, path, peer, expected) in [
        (Method::PUT, ASSIGNMENTS, Some(other()), 401),
        (Method::DELETE, remove.as_str(), Some(other()), 401),
        (Method::PUT, ASSIGNMENTS, Some(here()), 401),
        (Method::DELETE, remove.as_str(), Some(here()), 401),
        // Nothing says where it comes from.
        (Method::PUT, ASSIGNMENTS, None, 401),
        (Method::GET, ASSIGNMENTS, Some(other()), 401),
        (Method::GET, ASSIGNMENTS, Some(here()), 200),
    ] {
        let body = (method != Method::GET).then_some(&assignment);
        let response = call(&app, &method, path, peer, &[], body).await;
        let case = format!("{method} {path} from {peer:?}");
        if expected == 401 {
            assert_no_key_refused(response, &case).await;
        } else {
            assert_eq!(response.status(), expected, "{case}");
        }
    }
    assert_eq!(db.review_pool(), None);
}

#[tokio::test]
async fn a_foreign_page_or_host_name_can_not_assign_a_pool() {
    let db = Db::new();
    let right = format!("Bearer {}", db.make_key("iPhone"));
    let key = ("authorization", right.as_str());
    let addr = db.serve(&[], None).await;
    for header in [
        ("origin", "https://example.com"),
        ("origin", "http://localhost:1"),
        ("sec-fetch-site", "cross-site"),
        ("host", TAILSCALE_HOST),
    ] {
        let (status, body) = assign_reviews(addr, &[header, key]).await;
        assert_eq!(status, 403, "{header:?}: {body}");
    }
    assert_eq!(db.review_pool(), None);

    let addr = db.serve(&[TAILSCALE_HOST], None).await;
    let (status, body) = assign_reviews(addr, &[("host", TAILSCALE_HOST), key]).await;
    assert_eq!(status, 200, "{body}");
}

/// As for the pools: the router asks for the token itself.
#[tokio::test]
async fn the_assignments_need_the_token() {
    let db = Db::new();
    let app = pool_assignments::router(db.keys(Some(TOKEN))).with_state(db.state.clone());
    for (auth, expected) in [
        (None, 401),
        (Some("Bearer wrong"), 401),
        (Some("Bearer test-token-4038"), 200),
    ] {
        let mut request = Request::builder()
            .uri(ASSIGNMENTS)
            .header("host", "localhost");
        if let Some(auth) = auth {
            request = request.header("authorization", auth);
        }
        let request = request.body(Body::empty()).unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), expected, "{auth:?}");
    }
}

// ---------------------------------------------------------------------------------------
// The server keys (#4534)
// ---------------------------------------------------------------------------------------

/// A route of each kind: a conductor route, the API reference (Swagger and its JSON), the
/// fallback, a pool route, a queue change and the live events.
const GUARDED: [(Method, &str); 7] = [
    (Method::GET, "/api/repos"),
    (Method::GET, "/api/docs/"),
    (Method::GET, "/api/openapi.json"),
    (Method::GET, "/api/nope"),
    (Method::GET, "/api/pools"),
    (Method::PUT, PAUSE),
    (Method::GET, "/api/events"),
];

impl Db {
    /// A person key named `name`, made as `conductor server key create` makes it.
    fn make_key(&self, name: &str) -> String {
        conductor_core::test_helpers::make_person_key(&self.state.db_path, name)
    }

    fn revoke_key(&self, name: &str) {
        conductor_core::test_helpers::revoke_key(&self.state.db_path, name);
    }
}

/// The answer of `app` to `method path` from this machine, with `auth` as the `Authorization`.
async fn ask(
    app: &Router,
    method: &Method,
    path: &str,
    auth: Option<&str>,
) -> axum::response::Response {
    let mut request = Request::builder()
        .method(method.clone())
        .uri(path)
        .header("host", "localhost:3000")
        .header("content-type", "application/json");
    if let Some(auth) = auth {
        request = request.header("authorization", auth);
    }
    let mut request = request
        .body(Body::from(json!({"reason": "keys"}).to_string()))
        .unwrap();
    let here: SocketAddr = "127.0.0.1:4000".parse().unwrap();
    request.extensions_mut().insert(ConnectInfo(here));
    app.clone().oneshot(request).await.unwrap()
}

/// Every guarded route answers `auth` with the empty 401, and `/health` stays open.
async fn assert_every_route_refuses(app: &Router, auth: Option<&str>) {
    for (method, path) in &GUARDED {
        let response = ask(app, method, path, auth).await;
        assert_eq!(response.status(), 401, "{method} {path} with {auth:?}");
        assert_eq!(
            response.headers()["www-authenticate"],
            "Bearer",
            "{method} {path} with {auth:?}"
        );
        let body = response.into_body().collect().await.unwrap().to_bytes();
        assert!(body.is_empty(), "{method} {path} with {auth:?}: {body:?}");
    }
    let health = ask(app, &Method::GET, "/health", auth).await;
    assert_eq!(health.status(), 200, "/health with {auth:?}");
}

#[tokio::test]
async fn no_key_an_unknown_key_and_a_revoked_key_are_refused_on_every_route_but_health() {
    let db = Db::new();
    let key = db.make_key("iPhone");
    let revoked = db.make_key("Old phone");
    db.revoke_key("Old phone");
    let app = db.app(3000, &[], None);
    let unknown = format!("Bearer {}deadbeef", server_keys::KEY_PREFIX);
    let revoked = format!("Bearer {revoked}");
    for auth in [None, Some(unknown.as_str()), Some(revoked.as_str())] {
        assert_every_route_refuses(&app, auth).await;
    }
    let right = format!("Bearer {key}");
    let response = ask(&app, &Method::GET, "/api/repos", Some(&right)).await;
    assert_eq!(response.status(), 200);
}

#[tokio::test]
async fn after_the_last_key_is_revoked_every_route_is_refused_also_after_a_restart() {
    let db = Db::new();
    let key = db.make_key("iPhone");
    let app = db.app(3000, &[], None);
    let right = format!("Bearer {key}");
    let response = ask(&app, &Method::GET, "/api/repos", Some(&right)).await;
    assert_eq!(response.status(), 200);
    db.revoke_key("iPhone");
    for auth in [None, Some(right.as_str())] {
        assert_every_route_refuses(&app, auth).await;
    }
    // A restart: a new key check over the same database.
    let restarted = db.app(3000, &[], None);
    for auth in [None, Some(right.as_str())] {
        assert_every_route_refuses(&restarted, auth).await;
    }
}

#[tokio::test]
async fn a_key_made_or_revoked_while_the_server_runs_counts_at_the_next_request() {
    let db = Db::new();
    let app = db.app(3000, &[], None);
    let repos = |auth: Option<String>| {
        let app = app.clone();
        async move {
            let response = ask(&app, &Method::GET, "/api/repos", auth.as_deref()).await;
            response.status()
        }
    };
    assert_eq!(repos(None).await, 200, "no key yet");
    let right = format!("Bearer {}", db.make_key("iPhone"));
    assert_eq!(repos(None).await, 401, "a key was made");
    assert_eq!(repos(Some(right.clone())).await, 200);
    db.revoke_key("iPhone");
    assert_eq!(repos(Some(right)).await, 401, "the key was revoked");
}

#[tokio::test]
async fn a_failure_to_read_the_keys_refuses_the_request() {
    let db = Db::new();
    let right = format!("Bearer {}", db.make_key("iPhone"));
    let app = db.app(3000, &[], None);
    let response = ask(&app, &Method::GET, "/api/repos", Some(&right)).await;
    assert_eq!(response.status(), 200);
    let conn = conductor_core::db::open_database(&db.state.db_path).unwrap();
    conn.execute_batch("ALTER TABLE server_keys RENAME TO server_keys_away")
        .unwrap();
    let response = ask(&app, &Method::GET, "/api/repos", Some(&right)).await;
    assert_eq!(response.status(), 401);
    assert_eq!(response.headers()["www-authenticate"], "Bearer");
}

#[tokio::test]
async fn two_requests_with_the_same_key_within_an_hour_write_last_used_once() {
    let db = Db::new();
    let right = format!("Bearer {}", db.make_key("iPhone"));
    let app = db.app(3000, &[], None);
    let conn = conductor_core::db::open_database(&db.state.db_path).unwrap();
    let last_used = || -> Option<String> {
        conn.query_row("SELECT last_used_at FROM server_keys", [], |r| r.get(0))
            .unwrap()
    };
    assert_eq!(last_used(), None);
    let response = ask(&app, &Method::GET, "/api/repos", Some(&right)).await;
    assert_eq!(response.status(), 200);
    let first = last_used().expect("the first use is written");
    // Half an hour ago: a second request leaves it.
    let half_hour_ago = (Utc::now() - chrono::Duration::minutes(30))
        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    conn.execute("UPDATE server_keys SET last_used_at = ?1", [&half_hour_ago])
        .unwrap();
    let response = ask(&app, &Method::GET, "/api/repos", Some(&right)).await;
    assert_eq!(response.status(), 200);
    assert_eq!(last_used().as_deref(), Some(half_hour_ago.as_str()));
    // Two hours ago: the next request writes it again.
    let two_hours_ago = (Utc::now() - chrono::Duration::hours(2))
        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    conn.execute("UPDATE server_keys SET last_used_at = ?1", [&two_hours_ago])
        .unwrap();
    let response = ask(&app, &Method::GET, "/api/repos", Some(&right)).await;
    assert_eq!(response.status(), 200);
    let again = last_used().unwrap();
    assert!(again > two_hours_ago && again >= first, "{again}");
}

/// A server that never had a key answers a read from this machine as before, refuses every
/// change, from this machine too, and every read from elsewhere, and answers `/health` to all.
#[tokio::test]
async fn a_server_that_never_had_a_key_takes_no_change_and_answers_only_this_machine() {
    let db = Db::new();
    let app = db.app(3000, &[], None);
    for (method, path, expected) in [
        (Method::GET, "/api/repos", 200),
        (Method::GET, "/api/openapi.json", 200),
        (Method::GET, "/api/pools", 200),
        (Method::GET, "/api/nope", 404),
        (Method::GET, "/health", 200),
    ] {
        let response = ask(&app, &method, path, None).await;
        assert_eq!(response.status(), expected, "{method} {path}");
    }
    for (method, path) in [
        (Method::PUT, PAUSE),
        (Method::PUT, AGENT),
        (Method::DELETE, AGENT),
        (Method::PUT, ASSIGNMENTS),
        (Method::POST, "/api/nope"),
    ] {
        let response = ask(&app, &method, path, None).await;
        assert_no_key_refused(response, &format!("{method} {path} from this machine")).await;
    }
    for path in ["/api/repos", "/api/openapi.json", "/api/pools", "/api/nope"] {
        let response = call(&app, &Method::GET, path, Some(other()), &[], None).await;
        assert_no_key_refused(response, &format!("GET {path} from another machine")).await;
    }
    let health = call(&app, &Method::GET, "/health", Some(other()), &[], None).await;
    assert_eq!(health.status(), 200, "/health from another machine");
    assert_eq!(db.agent_places(), 1);
    assert_eq!(db.review_pool(), None);
    let conn = conductor_core::db::open_database(&db.state.db_path).unwrap();
    assert!(conductor_core::queue::read_pause(&conn).unwrap().is_none());
}

/// The table of a server without a key holds for `/api/events`, the pools and the queue: a read
/// from this machine is answered, and one from another peer, or through a proxy (a forwarding
/// header) from loopback, gets the 401 `server_has_no_key`.
#[tokio::test]
async fn pools_queue_and_events_follow_the_no_key_table_from_this_machine_and_elsewhere() {
    let db = Db::new();
    let app = db.app(3000, &[], None);
    let forwarding = [
        ("forwarded", "for=192.168.1.100"),
        ("x-forwarded-for", "192.168.1.100"),
        ("x-forwarded-host", "localhost:3000"),
    ];
    for path in ["/api/events", "/api/pools", "/api/queue"] {
        // Only the status: the event stream never ends, so its body isn't read.
        let response = call(&app, &Method::GET, path, Some(here()), &[], None).await;
        assert_eq!(response.status(), 200, "GET {path} from this machine");
        drop(response);

        let response = call(&app, &Method::GET, path, Some(other()), &[], None).await;
        assert_no_key_refused(response, &format!("GET {path} from another machine")).await;

        for header in forwarding {
            let response = call(&app, &Method::GET, path, Some(here()), &[header], None).await;
            let case = format!("GET {path} from loopback with {header:?}");
            assert_no_key_refused(response, &case).await;
        }
    }
}

/// Without a key a pool's size and the queue's order can't be changed from this machine either,
/// with bodies the routes would take.
#[tokio::test]
async fn pool_and_queue_changes_are_refused_without_a_key_also_from_this_machine() {
    let db = Db::new();
    let app = db.app(3000, &[], None);
    let before = queue_order(&db.state.db_path);
    assert!(before.len() > 1, "{before:?}");
    let size = json!({"capacity": 2});
    let moved = json!({"items": [before[0].clone()], "place": "last"});
    for (method, path, body) in [
        (Method::PUT, AGENT, &size),
        (Method::POST, "/api/queue/move", &moved),
    ] {
        let response = call(&app, &method, path, Some(here()), &[], Some(body)).await;
        assert_no_key_refused(response, &format!("{method} {path} from this machine")).await;
    }
    assert_eq!(db.agent_places(), 1);
    assert_eq!(queue_order(&db.state.db_path), before);
}

/// `GET /api/caller` says `open_server` only to this machine: anyone else gets the 401.
#[tokio::test]
async fn the_caller_is_open_server_only_to_this_machine() {
    let db = Db::new();
    let app = db.app(3000, &[], None);
    let response = call(&app, &Method::GET, "/api/caller", Some(here()), &[], None).await;
    assert_eq!(response.status(), 200);
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let body: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(body, json!({"kind": "open_server"}));

    let response = call(&app, &Method::GET, "/api/caller", Some(other()), &[], None).await;
    assert_no_key_refused(response, "GET /api/caller from another machine").await;
}

/// On a server with keys the pool and queue routes answer as before #4538: a machine key's
/// change gets the 403 `role_not_allowed`, a caller without a key the empty 401, from this
/// machine too, and a machine key reads them from anywhere.
#[tokio::test]
async fn pool_and_queue_routes_on_a_server_with_keys_are_as_before() {
    let db = Db::new();
    db.make_key("iPhone");
    let machine = format!(
        "Bearer {}",
        conductor_core::test_helpers::make_machine_key(&db.state.db_path, "Build PC")
    );
    let machine = [("authorization", machine.as_str())];
    let app = db.app(3000, &[], None);
    let before = queue_order(&db.state.db_path);
    let refused = json!({
        "code": "role_not_allowed",
        "message": "The key \"Build PC\" can only read. Use a person key for this.",
        "ids": [],
        "error": "The key \"Build PC\" can only read. Use a person key for this.",
    });
    let size = json!({"capacity": 2});
    let moved = json!({"items": [before[0].clone()], "place": "last"});
    for (method, path, body) in [
        (Method::PUT, AGENT, &size),
        (Method::POST, "/api/queue/move", &moved),
    ] {
        for peer in [here(), other()] {
            let case = format!("{method} {path} from {peer}");
            let response = call(&app, &method, path, Some(peer), &machine, Some(body)).await;
            assert_eq!(response.status(), 403, "{case} with the machine key");
            let reply = response.into_body().collect().await.unwrap().to_bytes();
            let reply: Value = serde_json::from_slice(&reply).unwrap();
            assert_eq!(reply, refused, "{case} with the machine key");

            let response = call(&app, &method, path, Some(peer), &[], Some(body)).await;
            assert_empty_401(response, &format!("{case} without a key")).await;
        }
    }
    assert_eq!(db.agent_places(), 1);
    assert_eq!(queue_order(&db.state.db_path), before);

    for path in ["/api/pools", "/api/queue"] {
        for peer in [here(), other()] {
            let response = call(&app, &Method::GET, path, Some(peer), &machine, None).await;
            assert_eq!(
                response.status(),
                200,
                "GET {path} from {peer} with the machine key"
            );
            let response = call(&app, &Method::GET, path, Some(peer), &[], None).await;
            assert_empty_401(response, &format!("GET {path} from {peer} without a key")).await;
        }
    }
}

/// `response` is the 401 of a server with keys to a caller without one: `WWW-Authenticate: Bearer`
/// and no body.
async fn assert_empty_401(response: axum::response::Response, case: &str) {
    assert_eq!(response.status(), 401, "{case}");
    assert_eq!(response.headers()["www-authenticate"], "Bearer", "{case}");
    let body = response.into_body().collect().await.unwrap().to_bytes();
    assert!(body.is_empty(), "{case}: {body:?}");
}

/// `method path` with `body` from another machine, with `auth` as the `Authorization`.
async fn ask_from_another_machine(
    app: &Router,
    method: &Method,
    path: &str,
    body: &Value,
    auth: &str,
) -> (StatusCode, Value) {
    let mut request = Request::builder()
        .method(method.clone())
        .uri(path)
        .header("host", "localhost:3000")
        .header("content-type", "application/json")
        .header("authorization", auth)
        .body(Body::from(body.to_string()))
        .unwrap();
    let other: SocketAddr = "192.168.1.100:4000".parse().unwrap();
    request.extensions_mut().insert(ConnectInfo(other));
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, body)
}

/// On a server with keys "localhost only" is gone: a person key sets and resets a pool's size and
/// assigns a pool from another machine. A machine key may not, from anywhere.
#[tokio::test]
async fn a_person_key_sets_a_pool_size_and_assigns_a_pool_from_another_machine() {
    let db = Db::new();
    let person = format!("Bearer {}", db.make_key("iPhone"));
    let machine = format!(
        "Bearer {}",
        conductor_core::test_helpers::make_machine_key(&db.state.db_path, "Build PC")
    );
    let app = db.app(3000, &[], None);
    let size = json!({"capacity": 3});
    let assignment = json!({"workflow": "review-pr", "pool": "agent"});

    let refused = json!({
        "code": "role_not_allowed",
        "message": "The key \"Build PC\" can only read. Use a person key for this.",
        "ids": [],
        "error": "The key \"Build PC\" can only read. Use a person key for this.",
    });
    for (method, path, body) in [
        (Method::PUT, AGENT, &size),
        (Method::DELETE, AGENT, &size),
        (Method::PUT, ASSIGNMENTS, &assignment),
    ] {
        let (status, reply) = ask_from_another_machine(&app, &method, path, body, &machine).await;
        assert_eq!(status, 403, "{method} {path}: {reply}");
        assert_eq!(reply, refused, "{method} {path}");
    }
    assert_eq!(db.agent_places(), 1);
    assert_eq!(db.review_pool(), None);

    let (status, reply) = ask_from_another_machine(&app, &Method::PUT, AGENT, &size, &person).await;
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["pools"][0]["capacity"], 3);
    assert_eq!(db.agent_places(), 3);

    let (status, reply) =
        ask_from_another_machine(&app, &Method::DELETE, AGENT, &size, &person).await;
    assert_eq!(status, 200, "{reply}");
    assert_eq!(db.agent_places(), 2);

    let (status, reply) =
        ask_from_another_machine(&app, &Method::PUT, ASSIGNMENTS, &assignment, &person).await;
    assert_eq!(status, 200, "{reply}");
    assert_eq!(db.review_pool().as_deref(), Some("agent"));

    // A machine key reads the pools from another machine.
    let (status, reply) =
        ask_from_another_machine(&app, &Method::GET, "/api/pools", &Value::Null, &machine).await;
    assert_eq!(status, 200, "{reply}");
}
