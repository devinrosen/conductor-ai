//! The outward shapes of the milestone queue in the web API (#4017): `GET /api/queue`, the retry
//! route with its refusals, the pool routes (#4038) and the `queue_changed` and `pools_changed`
//! events, over one fixture database, against
//! golden files in `tests/snapshots/`. See *Queue contract goldens* in `docs/development.md`.
//!
//! Two refusals have no golden: `queue_item_changed`, which only a race gives
//! (`contract_two_queue_retries_at_once_take_effect_once` in `api_tests.rs` covers it), and the
//! 502 of `close_as_fixed`, whose text comes from `gh`. Both have the body of the ones here.

use std::net::SocketAddr;
use std::path::Path;
use std::time::Duration;

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::Request;
use conductor_core::config::Config;
use conductor_core::queue::pools::{open_pools, set_pool_size, ChangeWatcher};
use conductor_core::queue::{self, QueueState};
use conductor_core::test_helpers::golden::{assert_every_field_seen, Goldens};
use conductor_core::test_helpers::queue_fixture::{self as fx, QueueFixture};
use conductor_core::test_helpers::{database_of_0_35, open_test_db_file};
use conductor_web::db_events::QueueWatcher;
use conductor_web::fallback::app_router;
use conductor_web::state::AppState;
use conductor_web::{pool_assignments, pools};
use http_body_util::BodyExt;
use runkon_http::LiveUpdates;
use rusqlite::Connection;
use serde_json::{json, Value};
use tower::ServiceExt;

conductor_core::isolate_test_home!();

const LOCALHOST: &str = "127.0.0.1:4000";
const OTHER_MACHINE: &str = "192.168.1.100:4000";

/// The API over a database, by default a freshly seeded fixture one.
struct Server<F = QueueFixture> {
    _dir: tempfile::TempDir,
    conn: Connection,
    fixture: F,
    state: AppState,
}

impl Server {
    fn new() -> Self {
        Server::over(|db_path| {
            let conn = open_test_db_file(db_path);
            let fixture = fx::seed(&conn);
            (conn, fixture)
        })
    }
}

impl<F> Server<F> {
    /// The API over the database that `seed` makes at the path it is given.
    fn over(seed: impl FnOnce(&Path) -> (Connection, F)) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("conductor.db");
        let (conn, fixture) = seed(&db_path);
        let state_conn = conductor_core::db::open_database(&db_path).unwrap();
        Server {
            _dir: dir,
            conn,
            fixture,
            state: AppState::new(state_conn, Config::default(), db_path, 64),
        }
    }

    async fn send(
        &self,
        method: &str,
        path: &str,
        peer: &str,
        body: &str,
    ) -> axum::http::Response<Body> {
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .header("host", LOCALHOST)
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let peer: SocketAddr = peer.parse().unwrap();
        request.extensions_mut().insert(ConnectInfo(peer));
        let bind = [127, 0, 0, 1].into();
        let config = pools::http_config(bind, 4000, &[]).unwrap();
        let pool_routes = pools::router(
            open_pools(&self.state.db_path).unwrap(),
            &self.state.db_path,
            config,
            None,
        )
        .merge(pool_assignments::router(bind, 4000, &[], None));
        app_router()
            .merge(pool_routes)
            .with_state(self.state.clone())
            .oneshot(request)
            .await
            .unwrap()
    }

    /// The status and JSON body of a reply.
    async fn json(&self, method: &str, path: &str, peer: &str, body: &str) -> (u16, Value) {
        let response = self.send(method, path, peer, body).await;
        let status = response.status().as_u16();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let body = serde_json::from_slice(&bytes).unwrap();
        (status, fx::mask_delays(&body))
    }
}

fn goldens() -> Goldens {
    Goldens::new(env!("CARGO_MANIFEST_DIR"), "queue_contract")
}

#[tokio::test]
async fn get_queue() {
    let mut goldens = goldens();
    let server = Server::new();
    goldens.know(&server.fixture.names);
    let (status, queue) = server.json("GET", "/api/queue", LOCALHOST, "").await;
    assert_eq!(status, 200, "{queue}");
    goldens.check("queue", "GET /api/queue", &queue);

    fx::pause(&server.conn);
    let (status, paused) = server.json("GET", "/api/queue", LOCALHOST, "").await;
    assert_eq!(status, 200, "{paused}");
    goldens.check("queue-paused", "GET /api/queue (paused)", &paused);
    goldens.finish();
    assert_every_field_seen("GET /api/queue", &[&queue, &paused], fx::UNSET_IN_STATUS);
}

/// The queue that 0.35 left shows the same after the upgrade that drops the tables of 0.34 (#4033).
#[tokio::test]
async fn get_queue_of_a_database_of_0_35() {
    let server = Server::over(|db_path| {
        drop(database_of_0_35(db_path));
        (conductor_core::db::open_database(db_path).unwrap(), ())
    });
    let (status, queue) = server.json("GET", "/api/queue", LOCALHOST, "").await;
    assert_eq!(status, 200, "{queue}");

    let shown: Vec<_> = queue["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| json!([item["ticket"], item["state"]]))
        .collect();
    assert_eq!(
        shown,
        [
            json!(["5", "pending"]),
            json!(["1", "parked"]),
            json!(["2", "pending"]),
            json!(["3", "parked"]),
            json!(["4", "pending"]),
        ]
    );
}

/// One retry on a fresh database.
struct Retry {
    golden: &'static str,
    /// The item's label in the fixture; `None` for an ID no item has.
    item: Option<&'static str>,
    body: &'static str,
    peer: &'static str,
    status: u16,
}

fn retry(golden: &'static str, item: &'static str, body: &'static str, status: u16) -> Retry {
    Retry {
        golden,
        item: Some(item),
        body,
        peer: LOCALHOST,
        status,
    }
}

#[tokio::test]
async fn retry_queue_item() {
    let mut goldens = goldens();
    let cases = [
        retry(
            "retry-start-over",
            fx::FAILED,
            r#"{"action":"start_over"}"#,
            200,
        ),
        retry("retry-resume", fx::FAILED, r#"{"action":"resume"}"#, 200),
        retry("retry-merge-again", fx::MERGE_FAILED, "", 200),
        retry("retry-check-again", fx::NOT_READY, "", 200),
        Retry {
            item: None,
            ..retry("retry-not-found", "", "", 404)
        },
        retry("retry-not-failed", fx::RUNNING, "", 409),
        retry("retry-waiting", fx::DEPENDENT, "", 409),
        retry("retry-needs-sign-off", fx::SIGN_OFF, "", 409),
        retry(
            "retry-unavailable",
            fx::FAILED,
            r#"{"action":"merge_again"}"#,
            409,
        ),
        retry(
            "retry-bad-body",
            fx::FAILED,
            r#"{"fromstep":"verify"}"#,
            422,
        ),
        retry(
            "retry-bad-step",
            fx::FAILED,
            r#"{"action":"start_over","from_step":"verify"}"#,
            422,
        ),
        Retry {
            peer: OTHER_MACHINE,
            ..retry("retry-not-localhost", fx::FAILED, "", 400)
        },
    ];
    let mut done = Vec::new();
    for case in cases {
        let server = Server::new();
        goldens.know(&server.fixture.names);
        let id = match case.item {
            Some(label) => server.fixture.item(label).to_string(),
            None => conductor_core::new_id(),
        };
        let path = format!("/api/queue/{id}/retry");
        let (status, body) = server.json("POST", &path, case.peer, case.body).await;
        assert_eq!(status, case.status, "{}: {body}", case.golden);
        goldens.check(
            case.golden,
            &format!("POST /api/queue/{{item_id}}/retry ({})", case.golden),
            &json!({"status": status, "body": body}),
        );
        if status == 200 {
            done.push(body);
        }
    }
    goldens.finish();
    let done: Vec<&Value> = done.iter().collect();
    assert_every_field_seen("POST /api/queue/{item_id}/retry", &done, &[]);
}

/// The next event of an `/api/events` body, as its `event` and `data` lines give it.
async fn next_event(body: &mut Body) -> Value {
    let mut text = String::new();
    while !text.contains("\n\n") {
        let frame = tokio::time::timeout(Duration::from_secs(30), body.frame())
            .await
            .expect("no event on /api/events")
            .expect("/api/events ended")
            .unwrap();
        if let Ok(data) = frame.into_data() {
            text.push_str(std::str::from_utf8(&data).unwrap());
        }
    }
    let line = |name: &str| {
        text.lines()
            .find_map(|l| l.strip_prefix(name))
            .unwrap_or_else(|| panic!("no {name} line: {text:?}"))
            .trim()
    };
    json!({
        "event": line("event:"),
        "data": serde_json::from_str::<Value>(line("data:")).unwrap(),
    })
}

#[tokio::test]
async fn queue_changed_event() {
    let mut goldens = goldens();
    let server = Server::new();
    goldens.know(&server.fixture.names);
    let mut body = server
        .send("GET", "/api/events", LOCALHOST, "")
        .await
        .into_body();

    // As the server's poll loop does it.
    let config = Config::default();
    let mut watcher = QueueWatcher::default();
    assert!(watcher.poll(&server.conn, &config).unwrap().is_none());
    let item = server.fixture.item(fx::READY_HELD_BY_USAGE);
    queue::set_state(&server.conn, item, QueueState::Running, None).unwrap();
    let event = watcher
        .poll(&server.conn, &config)
        .unwrap()
        .expect("a changed queue gives an event");
    server.state.events.emit(event);

    goldens.check(
        "event-queue-changed",
        "/api/events queue_changed",
        &next_event(&mut body).await,
    );
    goldens.finish();
}

/// `GET /api/pools` has the golden of `conductor-core`, which the CLI and the MCP tool match too.
#[tokio::test]
async fn get_pools() {
    let server = Server::new();
    fx::pools(&server.conn, &server.fixture);
    let core = concat!(env!("CARGO_MANIFEST_DIR"), "/../conductor-core");
    let mut goldens = Goldens::compare_only(core, "queue_contract");
    goldens.know(&server.fixture.names);
    let (status, mut pools) = server.json("GET", "/api/pools", LOCALHOST, "").await;
    assert_eq!(status, 200, "{pools}");
    // Conductor's `unpooled` (#4189) beside runkon's list, which has the golden.
    let unpooled = pools.as_object_mut().unwrap().remove("unpooled");
    assert!(unpooled.is_some_and(|steps| steps.is_array()), "{pools}");
    // And conductor's `item_id` on the holders and waiters of a queue item (#4264).
    let mut item_ids = Vec::new();
    for pool in pools["pools"].as_array_mut().unwrap() {
        for side in ["holders", "waiters"] {
            for entry in pool[side].as_array_mut().unwrap() {
                let label = entry["label"].clone();
                if let Some(item) = entry.as_object_mut().unwrap().remove("item_id") {
                    item_ids.push((label, item));
                }
            }
        }
    }
    let fixture = &server.fixture;
    for label in [fx::RUNNING, fx::ANSWERED, fx::MERGING] {
        let item = fixture.item(label);
        assert!(
            item_ids.iter().any(|(_, id)| id == item),
            "{label} has no item_id: {item_ids:?}"
        );
    }
    goldens.check("pools", "GET /api/pools", &pools);
    goldens.finish();
}

/// `GET /api/pool-assignments` has the golden of `conductor-core`, as the CLI and the MCP tool.
#[tokio::test]
async fn get_pool_assignments() {
    let server = Server::new();
    fx::pools(&server.conn, &server.fixture);
    fx::assignments(&server.conn);
    let core = concat!(env!("CARGO_MANIFEST_DIR"), "/../conductor-core");
    let mut goldens = Goldens::compare_only(core, "queue_contract");
    let path = "/api/pool-assignments";
    let (status, assignments) = server.json("GET", path, LOCALHOST, "").await;
    assert_eq!(status, 200, "{assignments}");
    goldens.check(
        "pool-assignments",
        "GET /api/pool-assignments",
        &assignments,
    );
    goldens.finish();
}

#[tokio::test]
async fn change_pool_size() {
    let server = Server::new();
    fx::pools(&server.conn, &server.fixture);
    let mut goldens = goldens();
    goldens.know(&server.fixture.names);
    let until = chrono::Utc::now() + chrono::Duration::hours(1);
    let size = json!({"capacity": 2, "until": until}).to_string();
    for (golden, method, path, body, expected) in [
        (
            "pool-set",
            "PUT",
            "/api/pools/merge:alpha~2Fmain/capacity",
            size.as_str(),
            200,
        ),
        ("pool-reset", "DELETE", "/api/pools/agent/capacity", "", 200),
        (
            "pool-refused",
            "DELETE",
            "/api/pools/release/capacity",
            "",
            404,
        ),
    ] {
        let (status, body) = server.json(method, path, LOCALHOST, body).await;
        assert_eq!(status, expected, "{golden}: {body}");
        goldens.check(
            golden,
            &format!("{method} /api/pools/{{pool}}/capacity ({golden})"),
            &json!({"status": status, "body": body}),
        );
    }
    goldens.finish();
}

#[tokio::test]
async fn pools_changed_event() {
    let mut goldens = goldens();
    let server = Server::new();
    fx::pools(&server.conn, &server.fixture);
    let mut body = server
        .send("GET", "/api/events", LOCALHOST, "")
        .await
        .into_body();

    let pools = open_pools(&server.state.db_path).unwrap();
    let watcher = ChangeWatcher::new(pools.clone());
    let live = LiveUpdates::with_interval(watcher, Duration::from_millis(100));
    tokio::spawn(pools::forward_pool_changes(
        live.clone(),
        server.state.events.clone(),
    ));
    // The pools were read once, so a change from here on is seen.
    assert!(live.subscribe().next().await.is_some());
    set_pool_size(&pools, "check", 2, None, chrono::Utc::now()).unwrap();

    goldens.check(
        "event-pools-changed",
        "/api/events pools_changed",
        &next_event(&mut body).await,
    );
    goldens.finish();
}
