//! Who made a change over the API (#4536). Every changing route of the API, called with a person
//! key, adds exactly one row to `queue_actions` with the key's id and name. The same call with a
//! machine key is refused and adds none, and so does a call that the route itself refuses. A
//! gate's step has the key that answered it, `gate_approved_key`, and keeps it after the key is
//! revoked or its name is used again. A server that never had a key takes no change (#4538), so
//! nothing is recorded there.

use std::collections::BTreeSet;
use std::net::SocketAddr;

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::Request;
use chrono::{DateTime, Utc};
use conductor_core::agent::AgentManager;
use conductor_core::config::Config;
use conductor_core::queue::pools::open_pools;
use conductor_core::queue::{self, Actor, GateAnswer};
use conductor_core::test_helpers::queue_fixture::{self as fx, QueueFixture};
use conductor_core::test_helpers::{
    insert_test_approval_gate, insert_test_pushback_gate, insert_test_worktree, make_machine_key,
    make_person_key, open_test_db_file, revoke_key, StubTicketFetch,
};
use conductor_server::auth::{with_auth, KeyCheck, NO_KEY_MESSAGE, SERVER_HAS_NO_KEY};
use conductor_server::fallback::app_router;
use conductor_server::openapi::ApiDoc;
use conductor_server::state::AppState;
use conductor_server::{pool_assignments, pools, queue_routes};
use http_body_util::BodyExt;
use rusqlite::Connection;
use serde_json::{json, Value};
use tower::ServiceExt;
use utoipa::OpenApi;

const LOCALHOST: &str = "127.0.0.1:4000";
const PUSH_TOKEN: &str = "a1b2c3d4e5f60718293a4b5c6d7e8f90a1b2c3d4e5f60718293a4b5c6d7e8f90";
/// The run and the waiting gate [`Server::gate`] makes.
const GATE_RUN: &str = "gate-run";
const GATE_STEP: &str = "gate-step";

/// The API over the queue fixture, with a person key `iPhone` and a machine key `Build PC`.
struct Server {
    _dir: tempfile::TempDir,
    conn: Connection,
    fixture: QueueFixture,
    state: AppState,
    now: DateTime<Utc>,
    /// The secret of the person key `iPhone`; empty on a server [`Server::without_keys`].
    person: String,
    /// The secret of the machine key `Build PC`; empty on a server [`Server::without_keys`].
    machine: String,
}

impl Server {
    fn new() -> Self {
        Self::with_keys(true)
    }

    /// The API over the queue fixture on a server that never had a key.
    fn without_keys() -> Self {
        Self::with_keys(false)
    }

    fn with_keys(keys: bool) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("conductor.db");
        let now = Utc::now();
        let conn = open_test_db_file(&db_path);
        let fixture = fx::seed_at(&conn, now);
        // Push devices need Apple push set; the key isn't read by their routes.
        let mut config = Config::default();
        config.notifications.apns = Some(conductor_core::config::ApnsConfig {
            key_path: "/nonexistent/AuthKey_KEYID12345.p8".into(),
            key_id: "KEYID12345".into(),
            team_id: "TEAMID1234".into(),
            bundle_id: "com.example.conductor".into(),
        });
        let state_conn = conductor_core::db::open_database(&db_path).unwrap();
        // A ticket sync never runs `gh` here.
        let state = AppState::new(state_conn, config, db_path.clone(), 64)
            .with_ticket_fetch(std::sync::Arc::new(StubTicketFetch::default()));
        let (person, machine) = if keys {
            let person = make_person_key(&db_path, "iPhone");
            (person, make_machine_key(&db_path, "Build PC"))
        } else {
            (String::new(), String::new())
        };
        Server {
            _dir: dir,
            conn,
            fixture,
            state,
            now,
            person,
            machine,
        }
    }

    /// Every route, behind the key check, as `main.rs` mounts them.
    fn app(&self) -> axum::Router {
        let db = &self.state.db_path;
        let bind = [127, 0, 0, 1].into();
        let config = pools::http_config(bind, 4000, &[]).unwrap();
        let pool_ops = open_pools(db).unwrap();
        let keys = KeyCheck::open(db).unwrap();
        let queue = queue_routes::router(pool_ops.clone(), config.clone(), keys.clone());
        let pool_routes = pools::router(pool_ops, db, config, keys.clone())
            .merge(pool_assignments::router(keys.clone()));
        with_auth(app_router().merge(pool_routes).merge(queue), keys).with_state(self.state.clone())
    }

    /// The status and body of `method path` with `body`, from this machine, with the key `secret`.
    async fn send(&self, method: &str, path: &str, body: &str, secret: &str) -> (u16, String) {
        self.send_as(method, path, body, Some(secret)).await
    }

    /// The status and body of `method path` with `body`, from this machine, with the key `secret`
    /// if any.
    async fn send_as(
        &self,
        method: &str,
        path: &str,
        body: &str,
        secret: Option<&str>,
    ) -> (u16, String) {
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .header("host", LOCALHOST)
            .header("content-type", "application/json");
        if let Some(secret) = secret {
            request = request.header("authorization", format!("Bearer {secret}"));
        }
        let mut request = request.body(Body::from(body.to_string())).unwrap();
        let peer: SocketAddr = LOCALHOST.parse().unwrap();
        request.extensions_mut().insert(ConnectInfo(peer));
        let response = self.app().oneshot(request).await.unwrap();
        let status = response.status().as_u16();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (status, String::from_utf8_lossy(&bytes).to_string())
    }

    /// The JSON answer to `GET path` with the person key.
    async fn get(&self, path: &str) -> Value {
        let (status, body) = self.send("GET", path, "", &self.person).await;
        assert_eq!(status, 200, "GET {path}: {body}");
        serde_json::from_str(&body).unwrap()
    }

    /// The newest row of `queue_actions`, by rowid; 0 without one.
    fn last_row(&self) -> i64 {
        self.conn
            .query_row(
                "SELECT COALESCE(MAX(rowid), 0) FROM queue_actions",
                [],
                |r| r.get(0),
            )
            .unwrap()
    }

    /// The kind, key id and key name of every row after `rowid`.
    fn rows_after(&self, rowid: i64) -> Vec<(String, Option<String>, Option<String>)> {
        self.conn
            .prepare("SELECT kind, key_id, key_name FROM queue_actions WHERE rowid > ?1")
            .unwrap()
            .query_map([rowid], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    /// The id of the key in use named `name`.
    fn key_id(&self, name: &str) -> String {
        conductor_core::server_keys::list(&self.conn)
            .unwrap()
            .into_iter()
            .find(|key| key.name == name && key.revoked_at.is_none())
            .unwrap_or_else(|| panic!("no key in use is named {name}"))
            .id
    }

    /// The ID of the item `label`.
    fn item(&self, label: &str) -> String {
        self.fixture.item(label).to_string()
    }

    /// The path of the item `label`, followed by `change`.
    fn item_path(&self, label: &str, change: &str) -> String {
        format!("/api/queue/{}{change}", self.fixture.item(label))
    }

    /// The ticket run of the item `label`.
    fn run_of(&self, label: &str) -> String {
        queue::get_item(&self.conn, self.fixture.item(label))
            .unwrap()
            .workflow_run_id
            .unwrap()
    }

    /// The run [`GATE_RUN`], waiting at the gate [`GATE_STEP`].
    fn gate(&self) {
        conductor_core::test_helpers::insert_test_wf_run(
            &self.conn, GATE_RUN, "wf", "waiting", None,
        );
        insert_test_approval_gate(
            &self.conn,
            GATE_STEP,
            GATE_RUN,
            1,
            "2026-01-01T00:00:00Z",
            "waiting",
            None,
            None,
            None,
        );
    }

    /// The gate step of [`GATE_RUN`], as `GET /api/workflows/runs/{id}/steps` answers it.
    async fn gate_step(&self) -> Value {
        let steps = self
            .get(&format!("/api/workflows/runs/{GATE_RUN}/steps"))
            .await;
        steps
            .as_array()
            .unwrap()
            .iter()
            .find(|step| step["id"] == GATE_STEP)
            .cloned()
            .unwrap_or_else(|| panic!("{steps}"))
    }
}

/// What a route is called with, after its setup: the path and the body.
type Call = fn(&Server) -> (String, String);

/// One changing route of the API.
struct Case {
    method: &'static str,
    /// As the API's document names it.
    route: &'static str,
    /// The kind of the row a successful call adds; `None` for a route whose success the fixture
    /// can't give, which is called to be refused only.
    kind: Option<&'static str>,
    /// Sets the database up for the call that succeeds, and gives that call.
    call: Call,
}

fn case(method: &'static str, route: &'static str, kind: &'static str, call: Call) -> Case {
    Case {
        method,
        route,
        kind: Some(kind),
        call,
    }
}

fn body(value: Value) -> String {
    value.to_string()
}

/// Every changing route of the API, each with a call that succeeds on the fixture.
fn cases() -> Vec<Case> {
    vec![
        case("post", "/api/queue", "add", |_| {
            let ticket = json!({"repo": "alpha", "ticket": fx::UNQUEUED[1], "base": "main"});
            ("/api/queue".into(), body(json!({"items": [ticket]})))
        }),
        case("post", "/api/queue/move", "move", |s| {
            let items = [s.item(fx::FAILED), s.item(fx::READY)];
            let place = json!({"items": items, "place": "last"});
            ("/api/queue/move".into(), body(place))
        }),
        case("post", "/api/queue/remove", "remove", |s| {
            let items = json!({"items": [s.item(fx::FAILED)]});
            ("/api/queue/remove".into(), body(items))
        }),
        // A retry is recorded by core, once.
        case("post", "/api/queue/{item_id}/retry", "retry", |s| {
            (s.item_path(fx::FAILED, "/retry"), body(json!({})))
        }),
        case(
            "post",
            "/api/queue/{item_id}/close-as-fixed",
            "retry",
            |s| {
                // A ticket of another tracker, so that no issue is closed on GitHub.
                let fixed = queue::get_item(&s.conn, s.fixture.item(fx::ALREADY_FIXED)).unwrap();
                s.conn
                    .execute(
                        "UPDATE tickets SET source_type = 'jira' WHERE id = ?1",
                        [&fixed.ticket_id],
                    )
                    .unwrap();
                (
                    s.item_path(fx::ALREADY_FIXED, "/close-as-fixed"),
                    String::new(),
                )
            },
        ),
        case("post", "/api/queue/{item_id}/fix-from-note", "retry", |s| {
            // A person rejected its gate with a note.
            let noted = queue::get_item(&s.conn, s.fixture.item(fx::MERGE_FAILED)).unwrap();
            let at = "2026-01-01T00:30:00Z";
            insert_test_pushback_gate(
                &s.conn,
                "rejected-gate",
                &noted.prepare_run_id.unwrap(),
                1,
                at,
                "failed",
                Some("someone"),
                Some(at),
                Some("say why in the log"),
            );
            queue::edit_item_at(&s.conn, &noted.id, s.now, |item| {
                item.parked_reason = Some("not merged: rejected at human_review".to_string());
            })
            .unwrap();
            (
                s.item_path(fx::MERGE_FAILED, "/fix-from-note"),
                String::new(),
            )
        }),
        // The fixture has no ticket run that completed after its park, so this one is refused.
        // It answers through the same handler as close-as-fixed and fix-from-note, whose rows the
        // cases above check.
        Case {
            method: "post",
            route: "/api/queue/{item_id}/use-finished-run",
            kind: None,
            call: |s| (s.item_path(fx::FAILED, "/use-finished-run"), String::new()),
        },
        case("post", "/api/queue/{item_id}/recheck", "recheck", |s| {
            (s.item_path(fx::NOT_READY, "/recheck"), String::new())
        }),
        case("put", "/api/queue/watch-mode", "watch_mode", |_| {
            (
                "/api/queue/watch-mode".into(),
                body(json!({"mode": "night"})),
            )
        }),
        // A merge hold of an item that isn't parked: the hold of a parked one is its retry, which
        // core records.
        case("post", "/api/queue/{item_id}/after", "hold", |s| {
            let other = json!({"other": s.item(fx::READY), "phase": "merge"});
            (s.item_path(fx::READY_HELD_BY_USAGE, "/after"), body(other))
        }),
        case("delete", "/api/queue/{item_id}/after", "hold_clear", |s| {
            (s.item_path(fx::MERGE_HELD_AFTER, "/after"), body(json!({})))
        }),
        // A fixing mark is recorded by core, once.
        case("post", "/api/queue/{item_id}/fixing", "fixing", |s| {
            let until = (s.now + chrono::Duration::hours(2)).to_rfc3339();
            let mark = json!({"note": "on it again", "until": until});
            (s.item_path(fx::BEING_FIXED, "/fixing"), body(mark))
        }),
        case(
            "delete",
            "/api/queue/{item_id}/fixing",
            "fixing_clear",
            |s| (s.item_path(fx::BEING_FIXED, "/fixing"), body(json!({}))),
        ),
        case("put", "/api/queue/pause", "pause", |_| {
            let pause = json!({"reason": "release", "allow": "started_runs_and_finish_phases"});
            ("/api/queue/pause".into(), body(pause))
        }),
        case("delete", "/api/queue/pause", "resume", |s| {
            fx::pause_at(&s.conn, s.now);
            ("/api/queue/pause".into(), body(json!({})))
        }),
        case("post", "/api/queue/runner/stop", "runner_stop", |_| {
            ("/api/queue/runner/stop".into(), body(json!({})))
        }),
        case(
            "post",
            "/api/queue/runner/cancel-stop",
            "runner_cancel_stop",
            |_| ("/api/queue/runner/cancel-stop".into(), body(json!({}))),
        ),
        case(
            "post",
            "/api/queue/runner/drop-holds",
            "runner_drop_holds",
            |_| ("/api/queue/runner/drop-holds".into(), body(json!({}))),
        ),
        case("put", "/api/pools/{pool}/capacity", "pool_capacity", |s| {
            fx::pools_at(&s.conn, &s.fixture, s.now);
            let path = "/api/pools/merge:alpha~2Fmain/capacity";
            (path.into(), body(json!({"capacity": 2})))
        }),
        case(
            "delete",
            "/api/pools/{pool}/capacity",
            "pool_capacity_reset",
            |s| {
                fx::pools_at(&s.conn, &s.fixture, s.now);
                ("/api/pools/agent/capacity".into(), String::new())
            },
        ),
        case("put", "/api/pool-assignments", "pool_assign", |_| {
            let assign = json!({"workflow": "review-pr", "pool": "agent"});
            ("/api/pool-assignments".into(), body(assign))
        }),
        case("delete", "/api/pool-assignments", "pool_unassign", |s| {
            fx::assignments_at(&s.conn, s.now);
            (
                "/api/pool-assignments?workflow=review-pr".into(),
                String::new(),
            )
        }),
        case("post", "/api/push/devices", "push_device_add", |_| {
            let device = json!({"token": PUSH_TOKEN, "environment": "production"});
            ("/api/push/devices".into(), body(device))
        }),
        case(
            "delete",
            "/api/push/devices/{token}",
            "push_device_remove",
            |_| (format!("/api/push/devices/{PUSH_TOKEN}"), String::new()),
        ),
        case("post", "/api/tickets/sync", "ticket_sync", |_| {
            ("/api/tickets/sync?repo=alpha".into(), String::new())
        }),
        case(
            "post",
            "/api/workflows/runs/{id}/cancel",
            "run_cancel",
            |s| {
                let run = s.run_of(fx::GAMMA_RUNNING);
                (format!("/api/workflows/runs/{run}/cancel"), String::new())
            },
        ),
        case(
            "post",
            "/api/workflows/runs/{id}/dismiss",
            "run_dismiss",
            |s| {
                conductor_core::test_helpers::insert_test_wf_run(
                    &s.conn,
                    "done-run",
                    "wf",
                    "completed",
                    None,
                );
                ("/api/workflows/runs/done-run/dismiss".into(), String::new())
            },
        ),
        // The run of a queue item with a pause asked for: the resume takes the pause back, or the
        // queue runner resumes it. No run is started here.
        case(
            "post",
            "/api/workflows/runs/{id}/resume",
            "run_resume",
            |s| {
                let run = s.run_of(fx::RUNNING);
                queue::pause_run(&s.conn, &run, "sam", None).unwrap();
                (format!("/api/workflows/runs/{run}/resume"), body(json!({})))
            },
        ),
        case(
            "post",
            "/api/workflows/runs/{id}/gate/approve",
            "gate_approve",
            |s| {
                s.gate();
                let path = format!("/api/workflows/runs/{GATE_RUN}/gate/approve");
                (path, body(json!({"step_id": GATE_STEP})))
            },
        ),
        case(
            "post",
            "/api/workflows/runs/{id}/gate/reject",
            "gate_reject",
            |s| {
                s.gate();
                let path = format!("/api/workflows/runs/{GATE_RUN}/gate/reject");
                (path, body(json!({"step_id": GATE_STEP, "feedback": "no"})))
            },
        ),
        case("post", "/api/workflows/runs/{id}/pause", "run_pause", |s| {
            let run = s.run_of(fx::RUNNING);
            (format!("/api/workflows/runs/{run}/pause"), String::new())
        }),
        // The add is recorded when it starts; its clone, which fails at once here, comes after.
        case("post", "/api/repos", "repo_add", |_| {
            let add = json!({"source": "https://127.0.0.1:1/acme/walk.git"});
            ("/api/repos".into(), body(add))
        }),
        case("delete", "/api/repos/{id}", "repo_remove", |s| {
            conductor_core::test_helpers::insert_test_repo(&s.conn, "free", "free", "/nonexistent");
            ("/api/repos/free".into(), String::new())
        }),
        // A worktree whose folder and branch are gone, of a repo off GitHub: `gh` is never asked.
        case("delete", "/api/worktrees/{id}", "worktree_delete", |s| {
            conductor_core::test_helpers::insert_test_repo(
                &s.conn,
                "wt-repo",
                "wt-repo",
                "/nonexistent",
            );
            s.conn
                .execute(
                    "UPDATE repos SET remote_url = '/nonexistent/wt-repo.git' WHERE id = 'wt-repo'",
                    [],
                )
                .unwrap();
            insert_test_worktree(
                &s.conn,
                "wt-gone",
                "wt-repo",
                "wt-gone",
                "/nonexistent/wt-gone",
            );
            ("/api/worktrees/wt-gone".into(), String::new())
        }),
        case(
            "post",
            "/api/worktrees/{id}/agent/feedback/{feedback_id}/respond",
            "agent_answer",
            |s| {
                let feedback = agent_question(s);
                let path = format!("/api/worktrees/wt-agent/agent/feedback/{feedback}/respond");
                (path, body(json!({"response": "a"})))
            },
        ),
    ]
}

/// A pending question of an agent run in the worktree `wt-agent`; returns its id.
fn agent_question(s: &Server) -> String {
    let repo = queue::get_item(&s.conn, s.fixture.item(fx::FAILED))
        .unwrap()
        .repo_id;
    insert_test_worktree(
        &s.conn,
        "wt-agent",
        &repo,
        "wt-agent",
        "/nonexistent/wt-agent",
    );
    let mgr = AgentManager::new(&s.conn);
    let run = mgr.create_run(Some("wt-agent"), "a prompt", None).unwrap();
    mgr.request_feedback(&run.id, "Which one?", None)
        .unwrap()
        .id
}

/// The changing operations of the API's document: every method but GET, with its path.
fn documented_changes() -> BTreeSet<(String, String)> {
    let doc = serde_json::to_value(ApiDoc::openapi()).unwrap();
    doc["paths"]
        .as_object()
        .unwrap()
        .iter()
        .flat_map(|(path, ops)| {
            ops.as_object()
                .unwrap()
                .keys()
                .filter(|method| *method != "get")
                .map(move |method| (method.clone(), path.clone()))
        })
        .collect()
}

#[test]
fn the_walk_has_every_changing_route_of_the_api() {
    let walked: BTreeSet<(String, String)> = cases()
        .iter()
        .map(|case| (case.method.to_string(), case.route.to_string()))
        .collect();
    assert_eq!(walked.len(), cases().len(), "a route is in the walk twice");
    assert_eq!(walked, documented_changes());
}

/// Each changing route on a fresh fixture: refused with the machine key, which adds no row, then
/// made with the person key, which adds exactly one row with the key's id and name.
#[tokio::test]
async fn every_change_over_the_api_adds_one_row_with_its_key_and_a_refused_one_none() {
    for case in cases() {
        let server = Server::new();
        let label = format!("{} {}", case.method.to_uppercase(), case.route);
        let (path, request) = (case.call)(&server);
        let method = case.method.to_uppercase();
        let before = server.last_row();

        let (status, answer) = server.send(&method, &path, &request, &server.machine).await;
        assert_eq!(status, 403, "{label} with a machine key: {answer}");
        assert!(server.rows_after(before).is_empty(), "{label}: refused");

        let (status, answer) = server.send(&method, &path, &request, &server.person).await;
        let rows = server.rows_after(before);
        match case.kind {
            Some(kind) => {
                assert!((200..300).contains(&status), "{label}: {status} {answer}");
                let iphone = (
                    kind.to_string(),
                    Some(server.key_id("iPhone")),
                    Some("iPhone".to_string()),
                );
                assert_eq!(rows, [iphone], "{label}: {answer}");
            }
            None => {
                assert!(status >= 400, "{label}: {status} {answer}");
                assert!(rows.is_empty(), "{label}: refused");
            }
        }
    }
}

/// A pause over the API is recorded with its reason and its end, as the CLI's is (#4700).
#[tokio::test]
async fn a_pause_over_the_api_is_recorded_with_its_reason_and_end() {
    let server = Server::new();
    let before = server.last_row();
    let until = (server.now + chrono::Duration::hours(2)).to_rfc3339();
    let pause = json!({"reason": "release", "allow": "started_runs", "until": until});
    let (status, answer) = server
        .send("PUT", "/api/queue/pause", &body(pause), &server.person)
        .await;
    assert_eq!(status, 200, "{answer}");
    let (note, detail): (Option<String>, Option<String>) = server
        .conn
        .query_row(
            "SELECT note, detail FROM queue_actions WHERE rowid > ?1 AND kind = 'pause'",
            [before],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(note.as_deref(), Some("release"));
    let detail = detail.expect("an end time");
    assert!(detail.starts_with("{\"until\":"), "{detail}");
}

/// A call the route itself refuses, with the person key, adds no row.
#[tokio::test]
async fn a_change_the_route_refuses_adds_no_row() {
    let refused: [(&str, Call); 5] = [
        ("POST", |s| {
            (s.item_path(fx::READY, "/retry"), body(json!({})))
        }),
        ("POST", |s| {
            s.gate();
            let path = format!("/api/workflows/runs/{GATE_RUN}/gate/approve");
            (path, body(json!({"step_id": "no-such-step"})))
        }),
        ("POST", |s| {
            let run = s.run_of(fx::GAMMA_RUNNING);
            (format!("/api/workflows/runs/{run}/dismiss"), String::new())
        }),
        ("DELETE", |_| {
            ("/api/pools/release/capacity".into(), String::new())
        }),
        ("POST", |s| {
            let feedback = agent_question(s);
            let path = format!("/api/worktrees/other/agent/feedback/{feedback}/respond");
            (path, body(json!({"response": "a"})))
        }),
    ];
    for (method, call) in refused {
        let server = Server::new();
        let (path, request) = call(&server);
        let before = server.last_row();
        let (status, answer) = server.send(method, &path, &request, &server.person).await;
        assert!(status >= 400, "{method} {path}: {status} {answer}");
        assert!(server.rows_after(before).is_empty(), "{method} {path}");
    }
}

/// Who the server's gate answers are by: the user it runs as.
fn server_user() -> String {
    std::env::var("USER").unwrap_or_else(|_| "user".to_string())
}

#[tokio::test]
async fn a_gate_answered_with_a_key_has_it_beside_the_user() {
    for (action, feedback) in [("approve", None), ("reject", Some("no"))] {
        let server = Server::new();
        server.gate();
        let unanswered = server.gate_step().await;
        assert!(unanswered["gate_approved_key"].is_null(), "{unanswered}");
        assert!(
            unanswered.get("gate_approved_key").is_some(),
            "always there: {unanswered}"
        );

        let path = format!("/api/workflows/runs/{GATE_RUN}/gate/{action}");
        let answer = json!({"step_id": GATE_STEP, "feedback": feedback});
        let (status, reply) = server
            .send("POST", &path, &answer.to_string(), &server.person)
            .await;
        assert_eq!(status, 200, "{action}: {reply}");
        let step = server.gate_step().await;
        assert_eq!(
            step["gate_approved_key"],
            json!({"id": server.key_id("iPhone"), "name": "iPhone"}),
            "{action}: {step}"
        );
        assert_eq!(step["gate_approved_by"], server_user(), "{action}: {step}");
    }
}

/// A hold of a parked item takes it out of its park: core records that as its retry, and the
/// route adds no row of its own, so the change has one row, not two.
#[tokio::test]
async fn a_hold_that_retries_a_parked_item_adds_one_row() {
    let server = Server::new();
    let before = server.last_row();
    let path = server.item_path(fx::FAILED, "/after");
    let other = json!({"other": server.item(fx::READY)}).to_string();
    let (status, answer) = server.send("POST", &path, &other, &server.person).await;
    assert_eq!(status, 200, "{answer}");
    let iphone = (Some(server.key_id("iPhone")), Some("iPhone".to_string()));
    let rows = server.rows_after(before);
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!((rows[0].1.clone(), rows[0].2.clone()), iphone);
}

/// A gate answered outside the API, as `conductor` answers it, has no key.
#[tokio::test]
async fn a_gate_answered_outside_the_api_has_no_key() {
    let server = Server::new();
    server.gate();
    let approve = GateAnswer::Approve {
        feedback: None,
        selections: None,
    };
    queue::answer_gate(
        &server.conn,
        GATE_RUN,
        Some(GATE_STEP),
        "sam",
        approve,
        Actor::Person,
    )
    .unwrap();
    let step = server.gate_step().await;
    assert!(step["gate_approved_key"].is_null(), "{step}");
    assert_eq!(step["gate_approved_by"], "sam", "{step}");
}

/// On a server that never had a key a gate answer is a change, refused also from this machine
/// (#4538): the gate stays unanswered, and nothing is recorded.
#[tokio::test]
async fn a_gate_answer_on_a_server_without_a_key_is_refused_and_recorded_nowhere() {
    let refused = json!({
        "code": SERVER_HAS_NO_KEY,
        "message": NO_KEY_MESSAGE,
        "ids": [],
        "error": NO_KEY_MESSAGE,
    });
    for (action, feedback) in [("approve", None), ("reject", Some("no"))] {
        let server = Server::without_keys();
        server.gate();
        let before = server.last_row();
        let path = format!("/api/workflows/runs/{GATE_RUN}/gate/{action}");
        let answer = json!({"step_id": GATE_STEP, "feedback": feedback}).to_string();
        let (status, reply) = server.send_as("POST", &path, &answer, None).await;
        assert_eq!(status, 401, "{action}: {reply}");
        let reply: Value = serde_json::from_str(&reply).unwrap();
        assert_eq!(reply, refused, "{action}");
        assert!(server.rows_after(before).is_empty(), "{action}: refused");

        // A read from this machine is answered: the gate is still waiting, answered by no one.
        let steps = format!("/api/workflows/runs/{GATE_RUN}/steps");
        let (status, steps) = server.send_as("GET", &steps, "", None).await;
        assert_eq!(status, 200, "{action}: {steps}");
        let steps: Value = serde_json::from_str(&steps).unwrap();
        let step = steps
            .as_array()
            .unwrap()
            .iter()
            .find(|step| step["id"] == GATE_STEP)
            .unwrap_or_else(|| panic!("{steps}"));
        assert!(step["gate_approved_by"].is_null(), "{action}: {step}");
        assert!(step["gate_approved_key"].is_null(), "{action}: {step}");
        assert_eq!(step["status"], "waiting", "{action}: {step}");
    }
}

#[tokio::test]
async fn a_gate_answered_already_names_who_with_the_key() {
    let server = Server::new();
    server.gate();
    let path = format!("/api/workflows/runs/{GATE_RUN}/gate/approve");
    let answer = json!({"step_id": GATE_STEP}).to_string();
    let (status, reply) = server.send("POST", &path, &answer, &server.person).await;
    assert_eq!(status, 200, "{reply}");

    let (status, reply) = server.send("POST", &path, &answer, &server.person).await;
    assert_eq!(status, 409, "{reply}");
    let reply: Value = serde_json::from_str(&reply).unwrap();
    assert_eq!(reply["code"], "gate_already_answered", "{reply}");
    let message = reply["message"].as_str().unwrap();
    let by = format!("already approved by {} (iPhone) at ", server_user());
    assert!(message.starts_with(&by), "{message}");
}

#[tokio::test]
async fn a_revoked_key_and_a_name_used_again_leave_the_old_answer_as_it_was() {
    let server = Server::new();
    server.gate();
    let old_id = server.key_id("iPhone");
    let path = format!("/api/workflows/runs/{GATE_RUN}/gate/approve");
    let answer = json!({"step_id": GATE_STEP}).to_string();
    let (status, reply) = server.send("POST", &path, &answer, &server.person).await;
    assert_eq!(status, 200, "{reply}");

    // Another person key stays in use, so that the revoke is allowed.
    let db = server.state.db_path.clone();
    let mac = make_person_key(&db, "Mac");
    revoke_key(&db, "iPhone");
    make_person_key(&db, "iPhone");
    assert_ne!(server.key_id("iPhone"), old_id);

    let (status, step) = server
        .send(
            "GET",
            &format!("/api/workflows/runs/{GATE_RUN}/steps"),
            "",
            &mac,
        )
        .await;
    assert_eq!(status, 200, "{step}");
    let steps: Value = serde_json::from_str(&step).unwrap();
    let gate = steps
        .as_array()
        .unwrap()
        .iter()
        .find(|step| step["id"] == GATE_STEP)
        .unwrap();
    assert_eq!(
        gate["gate_approved_key"],
        json!({"id": old_id, "name": "iPhone"}),
        "{gate}"
    );
    let rows = server.rows_after(0);
    let answered = rows
        .iter()
        .find(|(kind, _, _)| kind == "gate_approve")
        .unwrap();
    assert_eq!(answered.1.as_deref(), Some(old_id.as_str()));
    assert_eq!(answered.2.as_deref(), Some("iPhone"));
}
