//! The outward shapes of the milestone queue in the web API (#4017): `GET /api/queue` and one item
//! of it (#4147), the changes of the queue with their refusals (#4148), the pool routes (#4038) and
//! the `queue_changed` and `pools_changed` events, over one fixture database, against golden files
//! in `tests/snapshots/`. See *Queue contract goldens* in `docs/development.md`.
//!
//! A change answers with the item as `GET /api/queue` has it, so the tests compare the two and
//! there is no golden of it. The golden of a retry has the rest of its answer. Two refusals have none either: `queue_item_changed`, which only a race
//! gives, and the 502 of `close-as-fixed`, whose text comes from `gh`. Both have the body of the
//! ones here.

use std::net::SocketAddr;
use std::path::Path;
use std::time::Duration;

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::Request;
use chrono::{DateTime, Utc};
use conductor_core::config::Config;
use conductor_core::queue::pools::{open_pools, set_pool_size, ChangeWatcher};
use conductor_core::queue::{self, CheckState, QueueState};
use conductor_core::test_helpers::golden::{assert_every_field_seen, Goldens};
use conductor_core::test_helpers::queue_fixture::{self as fx, QueueFixture};
use conductor_core::test_helpers::{
    database_of_0_35, insert_test_pushback_gate, open_test_db_file, StubTicketFetch,
};
use conductor_server::auth::KeyCheck;
use conductor_server::db_events::QueueWatcher;
use conductor_server::fallback::app_router;
use conductor_server::state::AppState;
use conductor_server::{pool_assignments, pools, queue_routes};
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
    /// The time the database was seeded at. runkon-http's routes read the real clock themselves,
    /// so this is the real clock, read once: the fixture's leases, holds and marks end hours after
    /// it, which a slow test or a clock set back by seconds doesn't reach (#4448).
    now: DateTime<Utc>,
}

impl Server {
    fn new() -> Self {
        Server::over(|db_path, now| {
            let conn = open_test_db_file(db_path);
            let fixture = fx::seed_at(&conn, now);
            (conn, fixture)
        })
    }
}

impl<F> Server<F> {
    /// The API over the database that `seed` makes at the path and the time it is given.
    fn over(seed: impl FnOnce(&Path, DateTime<Utc>) -> (Connection, F)) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("conductor.db");
        let now = Utc::now();
        let (conn, fixture) = seed(&db_path, now);
        let state_conn = conductor_core::db::open_database(&db_path).unwrap();
        Server {
            _dir: dir,
            conn,
            fixture,
            now,
            // An add of a ticket the database doesn't know syncs its repo: never with `gh` here.
            state: AppState::new(state_conn, Config::default(), db_path, 64)
                .with_ticket_fetch(std::sync::Arc::new(StubTicketFetch::default())),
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
        let pool_ops = open_pools(&self.state.db_path).unwrap();
        let keys = KeyCheck::open(&self.state.db_path).unwrap();
        let queue = queue_routes::router(pool_ops.clone(), config.clone(), keys.clone());
        let pool_routes = pools::router(pool_ops, &self.state.db_path, config, keys.clone())
            .merge(pool_assignments::router(keys));
        app_router()
            .merge(pool_routes)
            .merge(queue)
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

    fx::pause_at(&server.conn, server.now);
    let (status, paused) = server.json("GET", "/api/queue", LOCALHOST, "").await;
    assert_eq!(status, 200, "{paused}");
    goldens.check("queue-paused", "GET /api/queue (paused)", &paused);

    fx::pause_except_at(&server.conn, server.now);
    let (status, except) = server.json("GET", "/api/queue", LOCALHOST, "").await;
    assert_eq!(status, 200, "{except}");
    let except = &except["runner_status"]["pause"];
    let surface = "GET /api/queue (paused except for a ticket): runner_status.pause";
    goldens.check("pause-except", surface, except);
    goldens.finish();
    let except = json!({"runner_status": {"pause": except}});
    assert_every_field_seen(
        "GET /api/queue",
        &[&queue, &paused, &except],
        fx::UNSET_IN_QUEUE_VIEW,
    );
}

/// Conductor's fields of an item, the runner's and `in_flight` are those of `conductor queue
/// status --json`, so the golden of the CLI covers their names and values here too.
#[tokio::test]
async fn get_queue_has_the_fields_of_the_cli() {
    let server = Server::new();
    fx::pause_at(&server.conn, server.now);
    let (status, queue) = server
        .json("GET", "/api/queue?items=all", LOCALHOST, "")
        .await;
    assert_eq!(status, 200, "{queue}");
    // `queue status --json` adds `agent_handling` to the items with a request, from the same
    // read (#4473); `GET /api/queue` doesn't, so it is added here as the CLI does.
    let handling = conductor_core::needs_you::agent_handling_by_item(
        &server.conn,
        &Config::default(),
        server.now,
    )
    .unwrap();
    // It adds `agent_may` the same way (#4514), read from the entries of the same queue.
    let config = Config::default();
    let entries = queue::readiness::snapshot_at(&server.conn, &config, server.now).unwrap();
    let may = queue::agent_may_of_entries(&server.conn, &config, &entries, server.now);
    let details: Vec<Value> = queue["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| {
            let mut detail = item["detail"].clone();
            if !detail["person_request"].is_null() {
                if let Some(handling) = detail["id"].as_str().and_then(|id| handling.get(id)) {
                    detail["agent_handling"] = serde_json::to_value(handling).unwrap();
                }
            }
            if let Some(may) = detail["id"].as_str().and_then(|id| may.get(id)) {
                let may = serde_json::to_value(may).unwrap();
                if !detail["waiting_gate"].is_null() {
                    detail["waiting_gate"]["agent_may"] = may.clone();
                }
                detail["agent_may"] = may;
            }
            detail
        })
        .collect();
    let shown = json!({
        "runner": queue["runner_status"],
        "items": details,
        "in_flight": queue["in_flight"],
        "watch_mode": queue["watch_mode"],
    });
    let cli = concat!(env!("CARGO_MANIFEST_DIR"), "/../conductor-cli");
    let mut goldens = Goldens::compare_only(cli, "queue_contract");
    goldens.know(&server.fixture.names);
    goldens.check("status-paused", "GET /api/queue", &shown);
    goldens.finish();
}

#[tokio::test]
async fn get_queue_lists_finished_items_when_asked() {
    let server = Server::new();
    let ids = |queue: &Value| -> Vec<String> {
        let items = queue["items"].as_array().unwrap();
        items
            .iter()
            .map(|item| item["id"].as_str().unwrap().to_string())
            .collect()
    };
    let every: Vec<String> = server.fixture.rows.iter().map(|i| i.id.clone()).collect();
    let (status, all) = server
        .json("GET", "/api/queue?items=all", LOCALHOST, "")
        .await;
    assert_eq!(status, 200, "{all}");
    assert_eq!(ids(&all), every);
    let (_, open) = server
        .json("GET", "/api/queue?items=open", LOCALHOST, "")
        .await;
    let finished = [fx::MERGED, fx::CLOSED].map(|label| server.fixture.item(label));
    let unfinished: Vec<String> = every
        .into_iter()
        .filter(|id| !finished.contains(&id.as_str()))
        .collect();
    assert_eq!(ids(&open), unfinished);
}

/// One item is what the list says of it, and a finished one is found too.
#[tokio::test]
async fn get_queue_item() {
    let server = Server::new();
    let (_, all) = server
        .json("GET", "/api/queue?items=all", LOCALHOST, "")
        .await;
    for label in [
        fx::READY,
        fx::GATED,
        fx::FAILED,
        fx::RETRY_AFTER,
        fx::MERGED,
    ] {
        let id = server.fixture.item(label);
        let path = format!("/api/queue/{id}");
        let (status, item) = server.json("GET", &path, LOCALHOST, "").await;
        assert_eq!(status, 200, "{label}: {item}");
        let listed = all["items"].as_array().unwrap();
        let listed = listed.iter().find(|i| i["id"] == id).unwrap();
        assert_eq!(&item, listed, "{label}");
        assert_eq!(item["label"], label);
        assert_eq!(item["detail"]["id"], id);
    }

    let unknown = conductor_core::new_id();
    for (id, expected, code) in [
        (unknown.as_str(), 404, "item_not_found"),
        ("nope", 422, "invalid_item_id"),
    ] {
        let path = format!("/api/queue/{id}");
        let (status, body) = server.json("GET", &path, LOCALHOST, "").await;
        assert_eq!(status, expected, "{body}");
        assert_eq!(body["code"], code);
        assert_eq!(body["ids"], json!([{"kind": "item", "id": id}]));
    }
}

#[tokio::test]
async fn an_unreadable_item_is_listed_without_a_detail() {
    let server = Server::new();
    let broken = server.fixture.item(fx::READY);
    server
        .conn
        .execute(
            "UPDATE runkon_queue_items SET payload = '{}' WHERE id = ?1",
            [broken],
        )
        .unwrap();
    let (status, queue) = server.json("GET", "/api/queue", LOCALHOST, "").await;
    assert_eq!(status, 200, "{queue}");
    for item in queue["items"].as_array().unwrap() {
        assert_eq!(item["detail"].is_null(), item["id"] == broken, "{item}");
    }
    let path = format!("/api/queue/{broken}");
    let (status, item) = server.json("GET", &path, LOCALHOST, "").await;
    assert_eq!(status, 200, "{item}");
    assert!(item["detail"].is_null(), "{item}");
}

/// An approved item that waits to prepare because its PR conflicts with an item ahead of it
/// (#4587) names that item in `waiting_for_merge`, as the runner noted it, and waits on its merge.
/// A note about an item that is no longer ahead shows nothing.
#[tokio::test]
async fn an_approved_item_names_the_conflicting_item_ahead_of_it() {
    let server = Server::new();
    let approved = server.fixture.item(fx::APPROVED).to_string();
    let detail = |queue: &Value| -> Value {
        let items = queue["items"].as_array().unwrap();
        let item = items.iter().find(|i| i["id"] == approved.as_str()).unwrap();
        item["detail"].clone()
    };

    queue::seed_conflict_wait(&server.conn, &approved, server.fixture.item(fx::MERGING));
    let (status, queue) = server.json("GET", "/api/queue", LOCALHOST, "").await;
    assert_eq!(status, 200, "{queue}");
    let shown = detail(&queue);
    assert_eq!(shown["state"], "approved");
    assert_eq!(
        shown["waiting_for_merge"],
        json!({
            "repo": "alpha",
            "ticket": "10",
            "base_branch": "main",
            "state": "merging",
            "pr_number": 110,
        })
    );
    assert_eq!(
        shown["wait"],
        json!({"resource": {"kind": "merge", "pr": 110, "ticket": "alpha#10"}})
    );
    let path = format!("/api/queue/{approved}");
    let (_, one) = server.json("GET", &path, LOCALHOST, "").await;
    assert_eq!(
        one["detail"]["waiting_for_merge"],
        shown["waiting_for_merge"]
    );

    queue::seed_conflict_wait(&server.conn, &approved, server.fixture.item(fx::MERGED));
    let (_, queue) = server.json("GET", "/api/queue", LOCALHOST, "").await;
    assert_eq!(detail(&queue)["waiting_for_merge"], Value::Null);
}

/// A queue that can't be read is an error, never a shorter queue.
#[tokio::test]
async fn a_failing_database_is_an_error() {
    let server = Server::new();
    server
        .conn
        .execute_batch("ALTER TABLE ticket_dependencies RENAME TO gone")
        .unwrap();
    let item = format!("/api/queue/{}", server.fixture.item(fx::READY));
    for path in ["/api/queue", "/api/queue?items=all", item.as_str()] {
        let (status, body) = server.json("GET", path, LOCALHOST, "").await;
        assert_eq!(status, 500, "{path}: {body}");
        assert_eq!(body["code"], "failed", "{path}");
        assert!(body["message"].is_string(), "{path}: {body}");
    }
}

/// See `every_waiting_gate_has_its_run_and_step` of the CLI's contract tests.
#[tokio::test]
async fn every_waiting_gate_has_its_run_and_step() {
    let server = Server::new();
    let in_child = fx::child_gate(&server.conn, &server.fixture);
    let (_, queue) = server.json("GET", "/api/queue", LOCALHOST, "").await;
    fx::assert_gates_can_be_answered("GET /api/queue", &queue, &server.fixture, &in_child);
}

/// A parked item's wait offers the retries its park does (runkon/runkon#467): none for an item
/// that waits for a sign-off, and the same ones for a failed item.
#[tokio::test]
async fn a_waits_retry_options_are_its_parks() {
    let server = Server::new();
    let (status, queue) = server.json("GET", "/api/queue", LOCALHOST, "").await;
    assert_eq!(status, 200, "{queue}");
    let items = queue["items"].as_array().unwrap();
    let item = |label: &str| {
        let id = server.fixture.item(label);
        items
            .iter()
            .find(|item| item["id"] == id)
            .unwrap_or_else(|| panic!("GET /api/queue has no {label}: {queue}"))
    };

    let sign_off = item(fx::SIGN_OFF);
    assert_eq!(sign_off["wait"]["options"], json!([]), "{sign_off}");
    assert_eq!(
        sign_off["wait"]["options"], sign_off["park"]["options"],
        "{sign_off}"
    );

    let failed = item(fx::FAILED);
    let options = &failed["wait"]["options"];
    assert!(!options.as_array().unwrap().is_empty(), "{failed}");
    assert_eq!(*options, failed["park"]["options"], "{failed}");

    for item in items {
        if item["wait"]["options"].is_array() && item["park"]["options"].is_array() {
            assert_eq!(item["wait"]["options"], item["park"]["options"], "{item}");
        }
    }
}

/// Every row of the queue and of its runner, as text.
fn stored(conn: &Connection) -> Vec<String> {
    let mut rows = Vec::new();
    for table in [
        "runkon_queue_items",
        "runkon_queue_parks",
        "runkon_queue_after",
        "runkon_queue_runner",
    ] {
        let mut stmt = conn.prepare(&format!("SELECT * FROM {table}")).unwrap();
        let columns = stmt.column_count();
        let mut found = stmt.query([]).unwrap();
        while let Some(row) = found.next().unwrap() {
            let values: Vec<_> = (0..columns).map(|i| row.get_ref_unwrap(i)).collect();
            rows.push(format!("{table}: {values:?}"));
        }
    }
    rows
}

impl Server {
    /// Change the queue from this machine. Panics unless the change is made.
    async fn change(&self, method: &str, path: &str, body: Value) -> Value {
        let body = body.to_string();
        let (status, body) = self.json(method, path, LOCALHOST, &body).await;
        assert_eq!(status, 200, "{method} {path}: {body}");
        // The fixture's runner is live.
        assert_eq!(body["runner_live"], true, "{method} {path}: {body}");
        body
    }

    /// Ask for a change that is refused with `code`, and changes nothing.
    async fn refused(&self, method: &str, path: &str, body: Value, status: u16, code: &str) {
        let before = stored(&self.conn);
        let case = format!("{method} {path} {body}");
        let body = body.to_string();
        let (got, body) = self.json(method, path, LOCALHOST, &body).await;
        assert_eq!(got, status, "{case}: {body}");
        assert_eq!(body["code"], code, "{case}: {body}");
        assert!(body["message"].is_string(), "{case}: {body}");
        assert_eq!(stored(&self.conn), before, "{case}");
    }

    /// The path of the item `label`, followed by `change`.
    fn item_path(&self, label: &str, change: &str) -> String {
        format!("/api/queue/{}{change}", self.fixture.item(label))
    }

    /// The item `label`, as the queue shows it now.
    async fn item(&self, label: &str) -> Value {
        let path = self.item_path(label, "");
        let (status, item) = self.json("GET", &path, LOCALHOST, "").await;
        assert_eq!(status, 200, "{item}");
        item
    }
}

/// The IDs of every item, in queue order.
fn order(conn: &Connection) -> Vec<String> {
    let items = queue::list_items(conn).unwrap();
    items.into_iter().map(|item| item.id).collect()
}

#[tokio::test]
async fn runkons_changes_of_the_queue_are_served() {
    let server = Server::new();
    let [failed, ready] = [fx::FAILED, fx::READY].map(|label| server.fixture.item(label));

    // The merged-PR check of this ticket asks GitHub nothing.
    let ticket = json!({"repo": "alpha", "ticket": fx::UNQUEUED[1], "base": "main"});
    let add = json!({"items": [ticket]});
    let added = server.change("POST", "/api/queue", add.clone()).await;
    assert_eq!(added["items"][0]["already_queued"], false, "{added}");
    let new = &added["items"][0]["item"];
    assert_eq!(new["detail"]["ticket"], fx::UNQUEUED[1], "{added}");
    assert_eq!(new["detail"]["workflow"], "ticket-to-pr", "{added}");
    assert_eq!(new["id"], order(&server.conn).last().unwrap().as_str());
    let again = server.change("POST", "/api/queue", add).await;
    assert_eq!(again["items"][0]["already_queued"], true, "{again}");
    assert_eq!(again["items"][0]["item"]["id"], new["id"]);

    let place = json!({"items": [failed, ready], "place": "last"});
    let moved = server.change("POST", "/api/queue/move", place).await;
    let now = order(&server.conn);
    assert_eq!(moved["order"], json!(now));
    assert_eq!(now[now.len() - 2..], [failed, ready]);

    let path = server.item_path(fx::FAILED, "/after");
    let held = server.change("POST", &path, json!({"other": ready})).await;
    // Only a retry that is made now says what it does.
    assert!(held.get("message").is_none(), "{held}");
    let item = &held["item"];
    // On Linux the answer's time has nanoseconds, and the stored one has microseconds.
    let mut answered = item.clone();
    let mut stored = server.item(fx::FAILED).await;
    let [answered_since, stored_since] = [&mut answered, &mut stored].map(|item| {
        let since = item["after"]["since"].take();
        let since = chrono::DateTime::parse_from_rfc3339(since.as_str().unwrap()).unwrap();
        since.timestamp_micros()
    });
    assert_eq!(answered_since, stored_since);
    assert_eq!(answered, stored);
    assert!(item["park"].is_null(), "{item}");
    assert_eq!(item["detail"]["waiting_after"]["item_id"], ready, "{item}");

    // Marked again, within conductor's limits.
    let before: i64 = server
        .conn
        .query_row(
            "SELECT COALESCE(MAX(rowid), 0) FROM queue_actions",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let path = server.item_path(fx::BEING_FIXED, "/fixing");
    let until = (server.now + chrono::Duration::hours(2)).to_rfc3339();
    let mark = json!({"note": "on it again", "until": until});
    let marked = server.change("POST", &path, mark).await;
    let note = &marked["item"]["detail"]["being_fixed"]["note"];
    assert_eq!(note, "on it again", "{marked}");
    let cleared = server.change("DELETE", &path, json!({})).await;
    assert_eq!(cleared["cleared"], true, "{cleared}");
    assert!(cleared["item"]["detail"]["being_fixed"].is_null());
    // A web route's change is a person's (#4004).
    let recorded: Vec<(String, String, Option<String>)> = server
        .conn
        .prepare("SELECT actor, kind, note FROM queue_actions WHERE rowid > ?1 ORDER BY rowid")
        .unwrap()
        .query_map([before], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    let person = |kind: &str, note: Option<&str>| {
        (
            "person".to_string(),
            kind.to_string(),
            note.map(str::to_string),
        )
    };
    assert_eq!(
        recorded,
        [
            person("fixing", Some("on it again")),
            person("fixing_clear", None)
        ]
    );

    let items = json!({"items": [server.fixture.item(fx::BEING_FIXED), failed]});
    let removed = server.change("POST", "/api/queue/remove", items).await;
    let labels = [&removed["items"][0], &removed["items"][1]].map(|item| &item["label"]);
    assert_eq!(labels, [fx::BEING_FIXED, fx::FAILED]);
    // As it was: its detail is there, although the item is gone.
    assert_eq!(removed["items"][1]["detail"]["id"], failed, "{removed}");
    assert!(!order(&server.conn).contains(&failed.to_string()));

    let pause = json!({"reason": "release", "allow": "started_runs_and_finish_phases"});
    let paused = server.change("PUT", "/api/queue/pause", pause).await;
    assert_eq!(paused["pause"]["reason"], "release", "{paused}");
    let in_force = queue::read_pause(&server.conn).unwrap().unwrap();
    assert!(in_force.let_merges_finish);
    let resumed = server.change("DELETE", "/api/queue/pause", json!({})).await;
    assert_eq!(resumed["cleared"]["reason"], "release", "{resumed}");
    assert!(queue::read_pause(&server.conn).unwrap().is_none());

    // `in_flight` and `except` (#3911): conductor's own pause, and the answer lists the runs.
    let pause = json!({"reason": "go first", "in_flight": true, "except": ["424242"]});
    let paused = server.change("PUT", "/api/queue/pause", pause).await;
    assert!(paused["paused_runs"].is_array(), "{paused}");
    assert!(paused["kept_runs"].is_array(), "{paused}");
    assert_eq!(paused["unknown_except"], json!(["424242"]), "{paused}");
    let in_force = queue::read_pause(&server.conn).unwrap().unwrap();
    assert_eq!(in_force.reason.as_deref(), Some("go first"));
    assert_eq!(in_force.except, vec!["424242".to_string()]);
    let paused_runs = in_force.paused_runs;
    assert_eq!(
        paused_runs.len(),
        paused["paused_runs"].as_array().unwrap().len()
    );
    let resumed = server.change("DELETE", "/api/queue/pause", json!({})).await;
    assert_eq!(resumed["cleared"]["reason"], "go first", "{resumed}");
    assert_eq!(resumed["resumed_runs"], json!(paused_runs), "{resumed}");
    assert!(queue::read_pause(&server.conn).unwrap().is_none());

    // A pause of the whole queue replaces one with `except`, which doesn't hold again after it.
    let pause = json!({"reason": "go first", "except": ["424242"]});
    server.change("PUT", "/api/queue/pause", pause).await;
    let pause = json!({"reason": "everything", "allow": "started_runs"});
    server.change("PUT", "/api/queue/pause", pause).await;
    let in_force = queue::read_pause(&server.conn).unwrap().unwrap();
    assert_eq!(in_force.reason.as_deref(), Some("everything"));
    let stored: i64 = server
        .conn
        .query_row("SELECT COUNT(*) FROM conductor_queue_pause", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(stored, 0, "the exceptions are forgotten");
    server.change("DELETE", "/api/queue/pause", json!({})).await;
    assert!(queue::read_pause(&server.conn).unwrap().is_none());

    let runner = |change: &str| format!("/api/queue/runner/{change}");
    server
        .change("POST", &runner("drop-holds"), json!({}))
        .await;
    server.change("POST", &runner("stop"), json!({})).await;
    let path = runner("cancel-stop");
    let kept = server.change("POST", &path, json!({})).await;
    assert_eq!(kept["withdrawn"], true, "{kept}");
}

#[tokio::test]
async fn a_change_that_conductor_or_runkon_refuses_changes_nothing() {
    let server = Server::new();
    let id = |label: &str| server.fixture.item(label);
    let unknown = conductor_core::new_id();
    let ticket = json!({"repo": "alpha", "ticket": fx::UNQUEUED[1], "base": "main"});
    let items =
        |labels: &[&str]| json!({"items": labels.iter().map(|l| id(l)).collect::<Vec<_>>()});

    let (add, moves, remove) = ("/api/queue", "/api/queue/move", "/api/queue/remove");
    let typo = json!({"items": [{"repo": "alpha", "ticket": "1", "typo": 1}]});
    // One ticket that can't be added keeps the other out too.
    let one_unknown = json!({"items": [ticket, {"repo": "alpha", "ticket": "no-such"}]});
    let far = json!({"items": [ticket], "place": {"after": unknown}});
    for (path, body, status, code) in [
        (add, json!({}), 422, "invalid_body"),
        (add, typo, 422, "invalid_request"),
        (add, one_unknown, 422, "invalid_request"),
        (add, far, 404, "anchor_not_found"),
        (moves, items(&[fx::READY]), 422, "invalid_body"),
        (
            moves,
            json!({"items": [unknown], "place": "first"}),
            404,
            "item_not_found",
        ),
        (remove, json!({"items": ["nope"]}), 422, "invalid_item_id"),
        (
            remove,
            items(&[fx::FAILED, fx::RUNNING]),
            409,
            "item_in_flight",
        ),
        // Its merge may start.
        (remove, items(&[fx::APPROVED]), 409, "not_allowed"),
    ] {
        server.refused("POST", path, body, status, code).await;
    }

    let after = |other: &str| json!({"other": id(other)});
    let note = json!({"note": "n", "until": "2099-01-01T00:00:00Z"});
    let soon = (server.now + chrono::Duration::hours(1)).to_rfc3339();
    let long_note = json!({"note": "x".repeat(201), "until": soon});
    for (method, label, change, body, status, code) in [
        // One that merged already, and the item itself.
        (
            "POST",
            fx::FAILED,
            "/after",
            after(fx::MERGED),
            422,
            "invalid_after",
        ),
        (
            "POST",
            fx::FAILED,
            "/after",
            after(fx::FAILED),
            422,
            "invalid_after",
        ),
        // Conductor has no such changes.
        (
            "POST",
            fx::READY,
            "/after",
            after(fx::RUNNING),
            409,
            "not_allowed",
        ),
        (
            "DELETE",
            fx::RETRY_AFTER,
            "/after",
            json!({}),
            409,
            "not_allowed",
        ),
        // Over conductor's limits: a mark lasts at most a day, and its note is short.
        ("POST", fx::FAILED, "/fixing", note, 409, "not_allowed"),
        ("POST", fx::FAILED, "/fixing", long_note, 409, "not_allowed"),
        (
            "DELETE",
            fx::READY,
            "/fixing",
            json!({}),
            409,
            "item_not_parked",
        ),
    ] {
        let path = server.item_path(label, change);
        server.refused(method, &path, body, status, code).await;
    }
}

/// `report` isn't taken for an item's ID.
#[tokio::test]
async fn the_report_is_still_its_own_route() {
    let server = Server::new();
    let path = "/api/queue/milestone-report?milestone=9.9.9&repo=nope";
    let (status, body) = server.json("GET", path, LOCALHOST, "").await;
    assert_eq!(status, 404, "{body}");
    assert!(body["error"].is_string(), "{body}");
    // Conductor's own answer, with the code of its status, not one of runkon's.
    assert_eq!(body["code"], "not_found", "{body}");
    assert_eq!(body["message"], body["error"], "{body}");
}

/// The queue that 0.35 left shows the same after the upgrade that drops the tables of 0.34 (#4033).
#[tokio::test]
async fn get_queue_of_a_database_of_0_35() {
    let server = Server::over(|db_path, _| {
        drop(database_of_0_35(db_path));
        (conductor_core::db::open_database(db_path).unwrap(), ())
    });
    let (status, queue) = server.json("GET", "/api/queue", LOCALHOST, "").await;
    assert_eq!(status, 200, "{queue}");

    let shown: Vec<_> = queue["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| json!([item["detail"]["ticket"], item["detail"]["state"]]))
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

/// Every option that the queue shows for an item is one that the retry route takes, and none is the
/// first of them. The answer says what the retry does, and the fixture's live runner starts it.
#[tokio::test]
async fn retry_queue_item() {
    let resumes = "Retrying alpha#14: its run resumes from step verify. alpha#17, delta#1 go back \
                   to pending and become ready once it merges.";
    let starts_over = "Retrying alpha#14: it starts a new run once its blockers are done. \
                       alpha#17, delta#1 go back to pending and become ready once it merges.";
    let merges = "Retrying alpha#15: prepare-merge runs again.";
    let fixed_starts_over = "Retrying alpha#18: it starts a new run once its blockers are done.";
    let checks = "Retrying alpha#19: its ticket is checked again before it starts.";
    let fixing_starts_over = "Retrying alpha#21: it starts a new run once its blockers are done.";
    for (label, nth, action, says) in [
        (fx::FAILED, Some(0), "resume", resumes),
        (fx::FAILED, Some(1), "start_over", starts_over),
        (fx::FAILED, None, "resume", resumes),
        (fx::MERGE_FAILED, Some(0), "merge_again", merges),
        (fx::MERGE_FAILED, None, "merge_again", merges),
        (fx::ALREADY_FIXED, Some(1), "start_over", fixed_starts_over),
        (fx::NOT_READY, None, "check_again", checks),
        // Its run can't be resumed, so a retry without an option is refused (#4450).
        (fx::BEING_FIXED, Some(0), "start_over", fixing_starts_over),
    ] {
        let server = Server::new();
        let parked = server.item(label).await;
        let offered = &parked["detail"]["retry"]["options"];
        let shown = &offered[nth.unwrap_or(0)];
        assert_eq!(shown["action"], action, "{label}: {offered}");
        let body = match nth {
            Some(_) => json!({"option": shown["option"]}),
            None => json!({}),
        };
        let path = server.item_path(label, "/retry");
        let retried = server.change("POST", &path, body).await;
        let says = format!("{says} The queue runner picks it up at its next poll.");
        assert_eq!(retried["message"], says, "{label}");
        let item = &retried["item"];
        assert_eq!(item, &server.item(label).await, "{label}");
        assert!(item["park"].is_null(), "{label}: {item}");
        assert!(item["detail"]["parked_reason"].is_null(), "{label}: {item}");
        assert!(item["detail"]["retry"].is_null(), "{label}: {item}");
        // Only a resume keeps the ticket's run.
        let run = &item["detail"]["workflow_run_id"];
        assert_eq!(run.is_string(), action == "resume", "{label}: {item}");
    }
}

/// A retry's `max_turns` (#4089): the step the run resumes from gets that limit, and 0 or a retry
/// without a step to resume from are refused with a clear message, with nothing changed.
#[tokio::test]
async fn a_retry_with_max_turns_gives_its_step_the_limit() {
    use conductor_core::workflow::turn_limit::step_turn_limit;

    let server = Server::new();
    let path = server.item_path(fx::FAILED, "/retry");
    let parked = server.item(fx::FAILED).await;
    let mut option = parked["detail"]["retry"]["options"][0]["option"].clone();
    assert_eq!(option["option"], "resume_from", "{parked}");
    let run = option["run_id"].as_str().unwrap().to_string();
    let before = stored(&server.conn);
    let mut no_step = option.clone();
    no_step["step"] = Value::Null;
    let says = "needs the option `resume_from` with a `step`";
    for body in [
        json!({"option": no_step, "max_turns": 500}),
        json!({"max_turns": 500}),
        json!({"option": {"option": "start_over"}, "max_turns": 500}),
    ] {
        let (status, answer) = server
            .json("POST", &path, LOCALHOST, &body.to_string())
            .await;
        assert_eq!(status, 400, "{body}: {answer}");
        assert!(
            answer["message"].as_str().unwrap().contains(says),
            "{answer}"
        );
        assert_eq!(stored(&server.conn), before, "{body}");
    }
    option["step"] = json!("verify");
    let zero = json!({"option": option.clone(), "max_turns": 0});
    let (status, answer) = server
        .json("POST", &path, LOCALHOST, &zero.to_string())
        .await;
    assert_eq!(status, 400, "{answer}");
    assert!(
        answer["message"].as_str().unwrap().contains("at least 1"),
        "{answer}"
    );
    assert_eq!(stored(&server.conn), before);

    let body = json!({"option": option, "max_turns": 500});
    let retried = server.change("POST", &path, body).await;
    assert!(retried["item"]["park"].is_null(), "{retried}");
    assert_eq!(
        step_turn_limit(&server.conn, &run, "verify").unwrap(),
        Some(500)
    );
    assert_eq!(step_turn_limit(&server.conn, &run, "review").unwrap(), None);
}

/// A retry with `max_turns` that runkon refuses after the limit was written (the option belongs
/// to another item) leaves the run's limits as they were (#4089).
#[tokio::test]
async fn a_refused_retry_with_max_turns_leaves_the_limits_as_they_were() {
    use conductor_core::workflow::turn_limit::{
        set_step_turn_limit, step_turn_limits, SET_BY_PERSON,
    };

    let server = Server::new();
    let parked = server.item(fx::FAILED).await;
    let mut option = parked["detail"]["retry"]["options"][0]["option"].clone();
    assert_eq!(option["option"], "resume_from", "{parked}");
    let run = option["run_id"].as_str().unwrap().to_string();
    option["step"] = json!("verify");
    set_step_turn_limit(
        &server.conn,
        &run,
        "implement",
        300,
        SET_BY_PERSON,
        chrono::Utc::now(),
    )
    .unwrap();
    let limits = step_turn_limits(&server.conn, &run).unwrap();
    let before = stored(&server.conn);

    // The failed item's option, on an item that isn't failed.
    let path = server.item_path(fx::READY, "/retry");
    let body = json!({"option": option, "max_turns": 500});
    let (status, answer) = server
        .json("POST", &path, LOCALHOST, &body.to_string())
        .await;
    assert_ne!(status, 200, "{answer}");
    assert_eq!(stored(&server.conn), before, "{answer}");
    assert_eq!(step_turn_limits(&server.conn, &run).unwrap(), limits);
}

#[tokio::test]
async fn a_retrys_answer_has_a_message() {
    let mut goldens = goldens();
    let server = Server::new();
    goldens.know(&server.fixture.names);
    let path = server.item_path(fx::FAILED, "/retry");
    let (status, mut body) = server.json("POST", &path, LOCALHOST, "{}").await;
    // The item is what the queue shows of it, which `retry_queue_item` compares.
    let item = body.as_object_mut().unwrap().remove("item").unwrap();
    assert_eq!(item["id"], server.fixture.item(fx::FAILED));
    goldens.check(
        "retry",
        "POST /api/queue/{item_id}/retry (without its item)",
        &json!({"status": status, "body": body}),
    );
    goldens.finish();
}

/// One refused change of an item, on a fresh database.
struct Refused {
    golden: &'static str,
    /// The item's label in the fixture; `None` for an ID no item has.
    item: Option<&'static str>,
    change: &'static str,
    body: Value,
    peer: &'static str,
    status: u16,
}

#[tokio::test]
async fn refused_retries() {
    let case = |golden, item, change, status| Refused {
        golden,
        item: Some(item),
        change,
        body: json!({}),
        peer: LOCALHOST,
        status,
    };
    let (retry, note, close) = ("retry", "fix-from-note", "close-as-fixed");
    let no_step = json!({"option": "resume_from", "run_id": "RUN", "step": "nope"});
    let cases = [
        Refused {
            item: None,
            ..case("retry-not-found", "", retry, 404)
        },
        case("retry-not-failed", fx::RUNNING, retry, 409),
        case("retry-waiting", fx::DEPENDENT, retry, 409),
        case("retry-needs-sign-off", fx::SIGN_OFF, retry, 409),
        Refused {
            body: json!({"option": {"option": "close_as_done"}}),
            ..case("retry-unavailable", fx::FAILED, retry, 409)
        },
        Refused {
            body: json!({"option": no_step}),
            ..case("retry-bad-step", fx::FAILED, retry, 409)
        },
        // The recommended one closes the issue too, which this route doesn't.
        case("retry-close", fx::ALREADY_FIXED, retry, 409),
        Refused {
            peer: OTHER_MACHINE,
            ..case("retry-not-localhost", fx::FAILED, retry, 403)
        },
        Refused {
            item: None,
            ..case("fix-from-note-not-found", "", note, 404)
        },
        case("fix-from-note-not-failed", fx::RUNNING, note, 409),
        case("fix-from-note-waiting", fx::DEPENDENT, note, 409),
        case("fix-from-note-needs-sign-off", fx::SIGN_OFF, note, 409),
        case("fix-from-note-unavailable", fx::FAILED, note, 409),
        case("close-as-fixed-unavailable", fx::FAILED, close, 409),
        Refused {
            peer: OTHER_MACHINE,
            ..case(
                "close-as-fixed-not-localhost",
                fx::ALREADY_FIXED,
                close,
                403,
            )
        },
    ];
    let mut goldens = goldens();
    for case in cases {
        let server = Server::new();
        goldens.know(&server.fixture.names);
        let before = stored(&server.conn);
        let id = match case.item {
            Some(label) => server.fixture.item(label).to_string(),
            None => conductor_core::new_id(),
        };
        let mut body = case.body;
        if body["option"]["run_id"] == "RUN" {
            let item = queue::get_item(&server.conn, &id).unwrap();
            body["option"]["run_id"] = json!(item.workflow_run_id);
        }
        let path = format!("/api/queue/{id}/{}", case.change);
        let body = body.to_string();
        let (status, body) = server.json("POST", &path, case.peer, &body).await;
        assert_eq!(status, case.status, "{}: {body}", case.golden);
        goldens.check(
            case.golden,
            &format!(
                "POST /api/queue/{{item_id}}/{} ({})",
                case.change, case.golden
            ),
            &json!({"status": status, "body": body}),
        );
        assert_eq!(stored(&server.conn), before, "{}", case.golden);
    }
    goldens.finish();

    let server = Server::new();
    let path = server.item_path(fx::FAILED, "/retry");
    for body in [
        json!({"fromstep": "verify"}),
        json!({"option": {"option": "again"}}),
        // The body of the route before #4148.
        json!({"action": "start_over"}),
    ] {
        server
            .refused("POST", &path, body, 422, "invalid_body")
            .await;
    }
}

/// The two retries that runkon has no option for.
#[tokio::test]
async fn conductors_own_retries() {
    let mut goldens = goldens();
    let server = Server::new();
    goldens.know(&server.fixture.names);

    // A ticket of another tracker, so that no issue is closed on GitHub.
    let fixed = queue::get_item(&server.conn, server.fixture.item(fx::ALREADY_FIXED)).unwrap();
    server
        .conn
        .execute(
            "UPDATE tickets SET source_type = 'jira' WHERE id = ?1",
            [&fixed.ticket_id],
        )
        .unwrap();

    // A person rejected its gate with a note.
    let noted = queue::get_item(&server.conn, server.fixture.item(fx::MERGE_FAILED)).unwrap();
    let prepare = noted.prepare_run_id.unwrap();
    let at = "2026-01-01T00:30:00Z";
    insert_test_pushback_gate(
        &server.conn,
        "rejected-gate",
        &prepare,
        1,
        at,
        "failed",
        Some("someone"),
        Some(at),
        Some("say why in the log"),
    );
    queue::edit_item_at(&server.conn, &noted.id, server.now, |item| {
        item.parked_reason = Some("not merged: rejected at human_review".to_string());
    })
    .unwrap();
    let parked = server.item(fx::MERGE_FAILED).await;
    let offered = &parked["detail"]["retry"]["options"][0];
    assert_eq!(offered["action"], "fix_from_note");
    assert!(offered["option"].is_null(), "{offered}");

    let mut done = Vec::new();
    for (label, change, state) in [
        (fx::ALREADY_FIXED, "close-as-fixed", QueueState::Closed),
        (fx::MERGE_FAILED, "fix-from-note", QueueState::Approved),
    ] {
        let path = server.item_path(label, &format!("/{change}"));
        // Without a body, as documented.
        let (status, body) = server.json("POST", &path, LOCALHOST, "").await;
        assert_eq!(status, 200, "{change}: {body}");
        goldens.check(
            change,
            &format!("POST /api/queue/{{item_id}}/{change}"),
            &json!({"status": status, "body": body}),
        );
        let item = queue::get_item(&server.conn, server.fixture.item(label)).unwrap();
        assert_eq!(item.state, state, "{change}");
        assert_eq!(item.fix_from_note.is_some(), change == "fix-from-note");
        done.push(body);
    }
    goldens.finish();
    let done: Vec<&Value> = done.iter().collect();
    assert_every_field_seen("the two retries", &done, &["unparked"]);
}

/// `POST /api/queue/{item_id}/recheck` (#4303): the answers, and what is refused.
#[tokio::test]
async fn recheck_queue_item() {
    let mut goldens = goldens();
    let mut done = Vec::new();
    for (golden, label, peer, expected) in [
        ("recheck", Some(fx::NOT_READY), LOCALHOST, 200),
        ("recheck-already-due", Some(fx::CHECK_DUE), LOCALHOST, 200),
        ("recheck-started", Some(fx::RUNNING), LOCALHOST, 409),
        ("recheck-finished", Some(fx::MERGED), LOCALHOST, 409),
        ("recheck-not-found", None, LOCALHOST, 404),
        (
            "recheck-not-localhost",
            Some(fx::NOT_READY),
            OTHER_MACHINE,
            403,
        ),
    ] {
        let server = Server::new();
        goldens.know(&server.fixture.names);
        let before = stored(&server.conn);
        let id = match label {
            Some(label) => server.fixture.item(label).to_string(),
            None => conductor_core::new_id(),
        };
        // Without a body, as documented.
        let path = format!("/api/queue/{id}/recheck");
        let (status, body) = server.json("POST", &path, peer, "").await;
        assert_eq!(status, expected, "{golden}: {body}");
        goldens.check(
            golden,
            &format!("POST /api/queue/{{item_id}}/recheck ({golden})"),
            &json!({"status": status, "body": body}),
        );
        if golden == "recheck" {
            let item = queue::get_item(&server.conn, &id).unwrap();
            assert_eq!(item.state, QueueState::Pending);
            assert_eq!(item.check_state(), Some(CheckState::Due));
        } else {
            assert_eq!(stored(&server.conn), before, "{golden}");
        }
        if status == 200 {
            done.push(body);
        }
    }
    goldens.finish();
    let done: Vec<&Value> = done.iter().collect();
    assert_every_field_seen("the recheck", &done, &[]);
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
    fx::pools_at(&server.conn, &server.fixture, server.now);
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
    fx::pools_at(&server.conn, &server.fixture, server.now);
    fx::assignments_at(&server.conn, server.now);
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
    fx::pools_at(&server.conn, &server.fixture, server.now);
    let mut goldens = goldens();
    goldens.know(&server.fixture.names);
    let until = server.now + chrono::Duration::hours(1);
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
    fx::pools_at(&server.conn, &server.fixture, server.now);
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
    set_pool_size(&pools, "check", 2, None, server.now).unwrap();

    goldens.check(
        "event-pools-changed",
        "/api/events pools_changed",
        &next_event(&mut body).await,
    );
    goldens.finish();
}
