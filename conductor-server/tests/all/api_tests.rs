use std::collections::BTreeSet;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::SubsecRound as _;
use conductor_core::agent::{AgentManager, FeedbackOption, FeedbackRequestParams, FeedbackType};
use conductor_core::config::Config;
use conductor_core::queue::pools::open_pools;
use conductor_core::queue::{self, QueueState};
use conductor_core::test_helpers::TestDb;
use conductor_core::tickets::TicketSyncer;
use conductor_core::waits::{collect_waits, AgentQuestionSource, GateSource, Wait};
use rusqlite::Connection;
use serde_json::{json, Value};
use utoipa::OpenApi;

use crate::common;
use common::{get_raw, gunzip, key_check, raw_client};

use conductor_server::auth::{KeyCheck, NO_KEY_MESSAGE, SERVER_HAS_NO_KEY};
use conductor_server::checks::with_checks;
use conductor_server::fallback::app_router;
use conductor_server::openapi::ApiDoc;
use conductor_server::state::AppState;
use conductor_server::{pool_assignments, pools, queue_routes};

/// Spawn a test server on a random port and return the base URL.
async fn spawn_test_server() -> String {
    spawn_test_server_with_setup(|_| {}).await
}

/// Spawn a test server with a DB setup callback invoked after migrations.
async fn spawn_test_server_with_setup(setup: impl Fn(&Connection)) -> String {
    TestServer::spawn(setup).await.base
}

/// The `HttpConfig` of a server on loopback `port` that also answers for `hosts`, as `main.rs`
/// builds it: the pool routes and the checks layer share it.
fn http_config(port: u16, hosts: &[String]) -> runkon_http::HttpConfig {
    pools::http_config([127, 0, 0, 1].into(), port, hosts).unwrap()
}

/// The routes made of runkon's, the pools' and the queue's, over the database file `db`, as
/// `main.rs` mounts them with `config`.
fn runkon_routes(
    db: &Path,
    config: &runkon_http::HttpConfig,
    keys: &Arc<KeyCheck>,
) -> axum::Router<AppState> {
    let pool_ops = open_pools(db).unwrap();
    pools::router(pool_ops.clone(), db, config.clone(), Arc::clone(keys))
        .merge(pool_assignments::router(Arc::clone(keys)))
        .merge(queue_routes::router(
            pool_ops,
            config.clone(),
            Arc::clone(keys),
        ))
}

/// A running test server and the database it serves.
struct TestServer {
    base: String,
    db_path: PathBuf,
}

/// Who calls a [`TestServer`] when a request brings no `Authorization` of its own.
#[derive(Clone, Copy, PartialEq, Eq)]
enum DefaultCaller {
    /// The holder of the person key [`TEST_PERSON_KEY`], which the server has from its start:
    /// a server without a key takes no changes, so the tests of the routes call as a person.
    Person,
    /// Nobody: the request goes as it was sent.
    AsSent,
}

/// The name of the person key a [`TestServer`] calls with by default.
const TEST_PERSON_KEY: &str = "tests";

impl TestServer {
    /// Uses a file-backed SQLite database so that `db_path` on `AppState` points to a
    /// live file — routes that open their own connection inside `spawn_blocking` will
    /// see the same data as the shared `db` handle.
    ///
    /// The server has the person key [`TEST_PERSON_KEY`], and a request without an
    /// `Authorization` of its own brings it, as an app with that key does.
    async fn spawn(setup: impl Fn(&Connection)) -> Self {
        Self::spawn_inner(setup, None, &[], Config::default(), DefaultCaller::Person).await
    }

    /// A test server that has never had a key, whose requests go as they were sent.
    async fn spawn_without_key(setup: impl Fn(&Connection)) -> Self {
        Self::spawn_inner(setup, None, &[], Config::default(), DefaultCaller::AsSent).await
    }

    /// A test server that requires `token` as a bearer token, as `main.rs` builds it when one
    /// is configured.
    async fn spawn_with_token(token: &str) -> Self {
        let token = Some(token.to_string());
        Self::spawn_inner(|_| {}, token, &[], Config::default(), DefaultCaller::AsSent).await
    }

    /// A test server that also answers for `hosts`, as for `[server] hosts`, called as
    /// [`TestServer::spawn`], or as sent with [`DefaultCaller::AsSent`].
    async fn spawn_with_hosts(hosts: &[&str], caller: DefaultCaller) -> Self {
        Self::spawn_inner(|_| {}, None, hosts, Config::default(), caller).await
    }

    /// A test server with `config` in place of the default one, called as [`TestServer::spawn`].
    async fn spawn_with_config(config: Config) -> Self {
        Self::spawn_inner(|_| {}, None, &[], config, DefaultCaller::Person).await
    }

    async fn spawn_inner(
        setup: impl Fn(&Connection),
        token: Option<String>,
        hosts: &[&str],
        config: Config,
        caller: DefaultCaller,
    ) -> Self {
        let tmp = TestDb::new();
        let db_path = tmp.path().to_path_buf();
        let conn = conductor_core::db::open_database(&db_path).expect("open temp db");
        setup(&conn);

        // A ticket sync never runs `gh` here, and neither do the GitHub routes.
        let state = AppState::new(conn, config, db_path.clone(), 64)
            .with_ticket_fetch(std::sync::Arc::new(
                conductor_core::test_helpers::StubTicketFetch::default(),
            ))
            .with_github(std::sync::Arc::new(
                conductor_core::test_helpers::StubGithub::default(),
            ));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        // Wired as in `main.rs`: CORS, then the Host and Origin checks, then the key check.
        let hosts: Vec<String> = hosts.iter().map(|host| host.to_string()).collect();
        let config = http_config(addr.port(), &hosts);
        let keys = key_check(&db_path, token.as_deref());
        let runkon_routes = runkon_routes(&db_path, &config, &keys);
        let app = with_checks(
            app_router().merge(runkon_routes),
            &config,
            keys,
            addr.port(),
            state.timings.clone(),
        )
        .with_state(state);
        let app = match caller {
            DefaultCaller::Person => {
                let secret =
                    conductor_core::test_helpers::make_person_key(&db_path, TEST_PERSON_KEY);
                let auth = axum::http::HeaderValue::from_str(&format!("Bearer {secret}")).unwrap();
                app.layer(axum::middleware::from_fn_with_state(auth, send_key))
            }
            DefaultCaller::AsSent => app,
        };

        tokio::spawn(async move {
            // Keep `tmp` alive for the lifetime of the server so its folder is not
            // deleted while the server is running.
            let _tmp = tmp;
            // Connect info as in `main.rs`: the localhost-only routes read the peer address.
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });

        Self {
            base: format!("http://{addr}"),
            db_path,
        }
    }

    /// A separate connection to the server's database.
    fn conn(&self) -> Connection {
        conductor_core::db::open_database(&self.db_path).unwrap()
    }
}

/// Middleware in front of a [`TestServer`] with [`DefaultCaller::Person`]: a request without an
/// `Authorization` brings `auth`, as if the client had sent it.
async fn send_key(
    axum::extract::State(auth): axum::extract::State<axum::http::HeaderValue>,
    mut request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let headers = request.headers_mut();
    if !headers.contains_key(axum::http::header::AUTHORIZATION) {
        headers.insert(axum::http::header::AUTHORIZATION, auth);
    }
    next.run(request).await
}

#[tokio::test]
async fn test_list_repos_empty() {
    let base = spawn_test_server().await;
    let resp = reqwest::get(format!("{base}/api/repos")).await.unwrap();
    assert_eq!(resp.status(), 200);
    let body: Vec<serde_json::Value> = resp.json().await.unwrap();
    assert!(body.is_empty());
}

#[tokio::test]
async fn test_unknown_api_route_returns_json_404() {
    let base = spawn_test_server().await;
    let client = reqwest::Client::new();

    let resp = client
        .get(format!("{base}/api/notifications"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 404);
    let ct = resp.headers()["content-type"].to_str().unwrap().to_string();
    assert!(ct.starts_with("application/json"), "content-type: {ct}");
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(
        body,
        error_body("no_such_route", "no such API route: GET /api/notifications")
    );
}

#[tokio::test]
async fn test_api_docs_serves_swagger_ui() {
    let base = spawn_test_server().await;

    // Redirects to `/api/docs/`, which reqwest follows.
    let resp = reqwest::get(format!("{base}/api/docs")).await.unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.url().path(), "/api/docs/");
    let page = resp.text().await.unwrap();
    assert!(page.contains("swagger-ui-bundle.js"), "page: {page}");

    // The assets are built in too, not only the page.
    let resp = reqwest::get(format!("{base}/api/docs/swagger-ui-bundle.js"))
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert!(!resp.bytes().await.unwrap().is_empty());
}

#[tokio::test]
async fn test_root_returns_plain_404() {
    let base = spawn_test_server().await;

    let resp = reqwest::get(format!("{base}/")).await.unwrap();
    assert_eq!(resp.status(), 404);
    assert_eq!(resp.text().await.unwrap(), "");
}

#[tokio::test]
async fn test_list_worktrees_empty() {
    let base = spawn_test_server_with_setup(|conn| {
        conductor_core::test_helpers::insert_test_repo(conn, "r1", "wt", "/tmp/wt");
    })
    .await;
    let client = reqwest::Client::new();

    // List worktrees
    let resp = client
        .get(format!("{base}/api/repos/r1/worktrees"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: Vec<serde_json::Value> = resp.json().await.unwrap();
    assert!(body.is_empty());
}

#[tokio::test]
async fn test_list_worktrees_nonexistent_repo_404() {
    let base = spawn_test_server().await;
    let client = reqwest::Client::new();

    let resp = client
        .get(format!("{base}/api/repos/nonexistent-id/worktrees"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 404);
}

fn seed_worktrees_with_completed(conn: &Connection) {
    conn.execute(
        "INSERT INTO repos (id, slug, local_path, remote_url, workspace_dir, created_at) \
         VALUES ('r1', 'test-repo', '/tmp/repo', 'https://github.com/test/repo.git', '/tmp/ws', '2024-01-01T00:00:00Z')",
        [],
    ).unwrap();
    conn.execute(
        "INSERT INTO worktrees (id, repo_id, slug, branch, path, status, created_at) \
         VALUES ('w1', 'r1', 'feat-active', 'feat/active', '/tmp/ws/feat-active', 'active', '2024-01-01T00:00:00Z')",
        [],
    ).unwrap();
    conn.execute(
        "INSERT INTO worktrees (id, repo_id, slug, branch, path, status, created_at, completed_at) \
         VALUES ('w2', 'r1', 'feat-merged', 'feat/merged', '/tmp/ws/feat-merged', 'merged', '2024-01-01T00:00:00Z', '2024-02-01T00:00:00Z')",
        [],
    ).unwrap();
    conn.execute(
        "INSERT INTO worktrees (id, repo_id, slug, branch, path, status, created_at, completed_at) \
         VALUES ('w3', 'r1', 'feat-abandoned', 'feat/abandoned', '/tmp/ws/feat-abandoned', 'abandoned', '2024-01-01T00:00:00Z', '2024-02-01T00:00:00Z')",
        [],
    ).unwrap();
}

#[tokio::test]
async fn test_list_worktrees_default_hides_completed() {
    let base = spawn_test_server_with_setup(seed_worktrees_with_completed).await;
    let client = reqwest::Client::new();

    let resp = client
        .get(format!("{base}/api/repos/r1/worktrees"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: Vec<serde_json::Value> = resp.json().await.unwrap();
    assert_eq!(body.len(), 1);
    assert_eq!(body[0]["slug"], "feat-active");
}

#[tokio::test]
async fn test_list_worktrees_show_completed_true_includes_all() {
    let base = spawn_test_server_with_setup(seed_worktrees_with_completed).await;
    let client = reqwest::Client::new();

    let resp = client
        .get(format!("{base}/api/repos/r1/worktrees?show_completed=true"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: Vec<serde_json::Value> = resp.json().await.unwrap();
    assert_eq!(body.len(), 3);
}

#[tokio::test]
async fn test_list_worktrees_show_completed_false_explicit_hides_completed() {
    let base = spawn_test_server_with_setup(seed_worktrees_with_completed).await;
    let client = reqwest::Client::new();

    let resp = client
        .get(format!(
            "{base}/api/repos/r1/worktrees?show_completed=false"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: Vec<serde_json::Value> = resp.json().await.unwrap();
    assert_eq!(body.len(), 1);
    assert_eq!(body[0]["slug"], "feat-active");
}

#[tokio::test]
async fn test_sse_endpoint_returns_event_stream() {
    let base = spawn_test_server().await;
    let client = reqwest::Client::new();

    let resp = client
        .get(format!("{base}/api/events"))
        .header("Accept", "text/event-stream")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert!(resp
        .headers()
        .get("content-type")
        .unwrap()
        .to_str()
        .unwrap()
        .contains("text/event-stream"));
}

// ── Seed helpers ──────────────────────────────────────────────────────

fn seed_repo_and_worktree(conn: &Connection) {
    conn.execute(
        "INSERT INTO repos (id, slug, local_path, remote_url, workspace_dir, created_at) \
         VALUES ('r1', 'test-repo', '/tmp/repo', 'https://github.com/test/repo.git', '/tmp/ws', '2024-01-01T00:00:00Z')",
        [],
    ).unwrap();
    conn.execute(
        "INSERT INTO worktrees (id, repo_id, slug, branch, path, status, created_at) \
         VALUES ('w1', 'r1', 'feat-test', 'feat/test', '/tmp/ws/feat-test', 'active', '2024-01-01T00:00:00Z')",
        [],
    ).unwrap();
}

fn seed_agent_run(conn: &Connection) {
    seed_repo_and_worktree(conn);
    let mgr = AgentManager::new(conn);
    mgr.create_run(Some("w1"), "test prompt", None).unwrap();
}

// ── Agent feedback route tests ───────────────────────────────────────

#[tokio::test]
async fn test_submit_feedback_nonexistent() {
    let base = spawn_test_server_with_setup(seed_repo_and_worktree).await;
    let client = reqwest::Client::new();
    let resp = client
        .post(format!(
            "{base}/api/worktrees/w1/agent/feedback/bad-id/respond"
        ))
        .json(&serde_json::json!({ "response": "test" }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 404);
}

/// Early in a run only its first steps have rows. The remaining time still covers the steps
/// that haven't started (#3765).
#[tokio::test]
async fn test_list_runs_remaining_estimate_covers_unstarted_steps() {
    const MIN: i64 = 60_000;

    let base = spawn_test_server_with_setup(|conn| {
        seed_repo_and_worktree(conn);
        let parent = AgentManager::new(conn)
            .create_run(Some("w1"), "workflow", None)
            .unwrap()
            .id;
        // The real clock (#4448): the route works out the run's elapsed time from its own
        // `Utc::now()`, which this test can't set.
        let now = chrono::Utc::now();
        let ago = |min: i64| (now - chrono::Duration::minutes(min)).to_rfc3339();
        // `start` is minutes ago; steps are `(name, start, end)` in minutes since the run's start.
        let seed_run = |start: i64, end: Option<i64>, steps: &[(&str, i64, Option<i64>)]| {
            let status = |end: Option<i64>| if end.is_some() { "completed" } else { "running" };
            let run = conductor_core::workflow::create_workflow_run(
                conn,
                "est-wf",
                Some("w1"),
                &parent,
                false,
                "manual",
                None,
            )
            .unwrap();
            conn.execute(
                "UPDATE workflow_runs SET status = ?1, started_at = ?2, ended_at = ?3 WHERE id = ?4",
                rusqlite::params![status(end), ago(start), end.map(|e| ago(start - e)), run.id],
            )
            .unwrap();
            for (pos, (name, s, e)) in steps.iter().enumerate() {
                conn.execute(
                    "INSERT INTO workflow_run_steps \
                     (id, workflow_run_id, step_name, role, status, position, started_at, ended_at, iteration) \
                     VALUES (?1, ?2, ?3, 'actor', ?4, ?5, ?6, ?7, 0)",
                    rusqlite::params![
                        format!("{}-{pos}", run.id),
                        run.id,
                        name,
                        status(*e),
                        pos as i64,
                        ago(start - s),
                        e.map(|e| ago(start - e)),
                    ],
                )
                .unwrap();
            }
        };

        // Past runs: plan 5, implement 6, then a review of 20, 30 or 40 minutes.
        for (i, review) in [20, 30, 40].into_iter().enumerate() {
            seed_run(
                1_000 * (i as i64 + 1),
                Some(11 + review),
                &[
                    ("plan", 0, Some(5)),
                    ("implement", 5, Some(11)),
                    ("review", 11, Some(11 + review)),
                ],
            );
        }
        // The live run is 2 minutes into `implement`.
        seed_run(7, None, &[("plan", 0, Some(5)), ("implement", 5, None)]);
    })
    .await;

    let runs: Vec<serde_json::Value> =
        reqwest::get(format!("{base}/api/workflows/runs?status=running"))
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
    assert_eq!(runs.len(), 1);
    let run = &runs[0];
    let ms = |field: &str| {
        run[field]
            .as_i64()
            .unwrap_or_else(|| panic!("{field} missing: {run}"))
    };

    // 4 minutes left in `implement` plus a median review of 30, less the test's own run time.
    let (low, point, high) = (
        ms("estimated_remaining_low_ms"),
        ms("estimated_remaining_ms"),
        ms("estimated_remaining_high_ms"),
    );
    assert!(point > 33 * MIN && point <= 34 * MIN + 10, "got {point}");
    assert!(low > 20 * MIN, "low bound covers the review: {low}");
    assert!(low <= point && point <= high, "{low} <= {point} <= {high}");

    // The current step's own estimate stays available.
    let implement = run["step_estimates"]["implement"]["point_ms"]
        .as_i64()
        .expect("step_estimates set");
    assert!((implement - 6 * MIN).abs() <= 10, "got {implement}");
    assert!((ms("estimated_duration_ms") - 41 * MIN).abs() <= 10);
}

/// The step estimates of a run come from its workflow's completed runs in its own repo (#4795):
/// a `release` that takes 3 seconds in one repo says nothing about one that takes 10 minutes in
/// another, and a repo without completed runs has none.
#[tokio::test]
async fn test_list_runs_step_estimates_are_of_the_runs_own_repo() {
    let base = spawn_test_server_with_setup(|conn| {
        seed_repo_and_worktree(conn);
        for repo in ["r2", "r3"] {
            conn.execute(
                "INSERT INTO repos (id, slug, local_path, remote_url, workspace_dir, created_at) \
                 VALUES (?1, ?1, '/tmp/' || ?1, '', '/tmp/ws', '2024-01-01T00:00:00Z')",
                [repo],
            )
            .unwrap();
        }
        let parent = AgentManager::new(conn)
            .create_run(Some("w1"), "workflow", None)
            .unwrap()
            .id;
        let seed_run = |repo: &str, secs: Option<i64>| {
            let run = conductor_core::workflow::create_workflow_run_with_targets(
                conn,
                "release",
                None,
                None,
                Some(repo),
                &parent,
                false,
                "manual",
                None,
                None,
                None,
            )
            .unwrap();
            let start = "2024-01-01T00:00:00Z";
            let end = secs.map(|s| format!("2024-01-01T00:{:02}:{:02}Z", s / 60, s % 60));
            let status = if end.is_some() { "completed" } else { "running" };
            conn.execute(
                "UPDATE workflow_runs SET status = ?1, started_at = ?2, ended_at = ?3 WHERE id = ?4",
                rusqlite::params![status, start, end, run.id],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO workflow_run_steps \
                 (id, workflow_run_id, step_name, role, status, position, started_at, ended_at, iteration) \
                 VALUES (?1, ?2, 'wait-for-checks', 'actor', ?3, 0, ?4, ?5, 0)",
                rusqlite::params![format!("{}-0", run.id), run.id, status, start, end],
            )
            .unwrap();
        };
        for _ in 0..3 {
            seed_run("r1", Some(3));
            seed_run("r2", Some(600));
        }
        for repo in ["r1", "r2", "r3"] {
            seed_run(repo, None);
        }
    })
    .await;

    let runs: Vec<serde_json::Value> =
        reqwest::get(format!("{base}/api/workflows/runs?status=running"))
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
    assert_eq!(runs.len(), 3, "{runs:?}");
    let of = |repo: &str| {
        runs.iter()
            .find(|run| run["repo_id"] == repo)
            .unwrap_or_else(|| panic!("no run of {repo}: {runs:?}"))
    };
    let usual = |repo: &str| of(repo)["step_estimates"]["wait-for-checks"]["point_ms"].as_i64();
    assert_eq!(usual("r1"), Some(3_000));
    assert_eq!(usual("r2"), Some(600_000));
    assert!(
        of("r3").get("step_estimates").is_none(),
        "no other repo's times: {}",
        of("r3")
    );
}

// ── JSON contract of the routes the iPhone app calls (#3805) ─────────
//
// Each test pins the status, the seeded values and the exact set of top-level keys. The app
// decodes these responses, so a changed expectation here means a changed API.

const REPO_KEYS: &[&str] = &[
    "id",
    "slug",
    "local_path",
    "remote_url",
    "default_branch",
    "workspace_dir",
    "created_at",
    "model",
    "allow_agent_issue_creation",
    "has_workflows",
    "unfinished_queue_items",
];

const WORKTREE_KEYS: &[&str] = &[
    "id",
    "repo_id",
    "slug",
    "branch",
    "path",
    "ticket_id",
    "status",
    "created_at",
    "completed_at",
    "model",
    "base_branch",
    "agent_status",
    "ticket_title",
    "ticket_number",
    "ticket_url",
];

const AGENT_RUN_KEYS: &[&str] = &[
    "id",
    "worktree_id",
    "repo_id",
    "session_id",
    "prompt",
    "status",
    "result_text",
    "cost_usd",
    "num_turns",
    "duration_ms",
    "started_at",
    "ended_at",
    "log_file",
    "model",
    "parent_run_id",
    "input_tokens",
    "output_tokens",
    "cache_read_input_tokens",
    "cache_creation_input_tokens",
    "bot_name",
    "subprocess_pid",
    "subprocess_started_at",
    "runtime",
    "idle_since",
    "usage_estimated",
];

const FEEDBACK_KEYS: &[&str] = &[
    "id",
    "run_id",
    "prompt",
    "response",
    "status",
    "created_at",
    "responded_at",
    "feedback_type",
];

const WORKFLOW_RUN_KEYS: &[&str] = &[
    "id",
    "workflow_name",
    "parent_run_id",
    "status",
    "dry_run",
    "trigger",
    "started_at",
    "ended_at",
    "result_summary",
    "error",
    "definition_snapshot",
    "inputs",
    "parent_workflow_run_id",
    "iteration",
    "blocked_on",
    "workflow_title",
    "total_duration_ms",
    "dismissed",
    "worktree_id",
    "ticket_id",
    "repo_id",
    "target_label",
    "default_bot_name",
    "total_cost_usd",
    "active_duration_ms",
    "cost_percentile",
    "duration_percentile",
    "waited_ms",
    "waiting_since",
    "releases_milestone",
    "pull_request",
    "replaced_by",
];

/// The keys of a run in `GET /api/workflows/runs`: those of [`WORKFLOW_RUN_KEYS`] without
/// `definition_snapshot`, plus `inputs_left_out` (#4496).
fn workflow_run_list_keys() -> Vec<&'static str> {
    WORKFLOW_RUN_KEYS
        .iter()
        .copied()
        .filter(|key| *key != "definition_snapshot")
        .chain(["inputs_left_out"])
        .collect()
}

const STEP_KEYS: &[&str] = &[
    "id",
    "workflow_run_id",
    "step_name",
    "role",
    "can_commit",
    "condition_expr",
    "status",
    "child_run_id",
    "position",
    "started_at",
    "ended_at",
    "result_text",
    "condition_met",
    "iteration",
    "parallel_group_id",
    "context_out",
    "markers_out",
    "retry_count",
    "gate_type",
    "gate_prompt",
    "gate_timeout",
    "gate_approved_by",
    "gate_approved_key",
    "gate_approved_at",
    "gate_feedback",
    "structured_output",
    "output_file",
    "gate_options",
    "gate_selections",
    "fan_out_total",
    "fan_out_completed",
    "fan_out_failed",
    "fan_out_skipped",
    "step_error",
    "progress",
    "last_output_at",
    "script_file",
    "script_layer",
    "failure_cause",
    "script_wait",
    "progress_at",
];

/// Assert that `value` is an object with exactly the keys in `groups`.
#[track_caller]
fn assert_keys(value: &Value, groups: &[&[&str]]) {
    let actual: BTreeSet<&str> = value
        .as_object()
        .unwrap_or_else(|| panic!("not an object: {value}"))
        .keys()
        .map(String::as_str)
        .collect();
    let expected: BTreeSet<&str> = groups.iter().flat_map(|g| g.iter().copied()).collect();
    assert_eq!(actual, expected);
}

/// The fields of every error body of conductor's own routes.
const ERROR_FIELDS: &[&str] = &["code", "message", "ids", "error"];

/// The code of an error that has no code of its own, by its status.
fn code_of_status(status: u16) -> &'static str {
    match status {
        400 | 413 | 415 | 422 => "invalid_request",
        403 => "forbidden",
        404 => "not_found",
        405 => "method_not_allowed",
        409 => "conflict",
        500 => "internal_error",
        501 => "not_configured",
        502 => "upstream_failed",
        _ => panic!("{status} isn't in the table of codes"),
    }
}

/// The whole body of an error of conductor's own routes.
fn error_body(code: &str, message: &str) -> Value {
    json!({"code": code, "message": message, "ids": [], "error": message})
}

async fn get_json(url: String) -> (u16, Value) {
    let resp = reqwest::get(url).await.unwrap();
    (resp.status().as_u16(), resp.json().await.unwrap())
}

async fn post_json(url: String, body: Value) -> (u16, Value) {
    let resp = reqwest::Client::new()
        .post(url)
        .json(&body)
        .send()
        .await
        .unwrap();
    (resp.status().as_u16(), resp.json().await.unwrap())
}

/// A one-step workflow whose `check` script may be retried once.
fn check_workflow_snapshot() -> String {
    let def = conductor_core::workflow::parse_workflow_str(
        "workflow check-wf {\n  meta { trigger = \"manual\" targets = [\"worktree\"] }\n  \
         script check { run = \".conductor/scripts/check.sh\" retries = 1 }\n}\n",
        "<test>",
    )
    .unwrap();
    serde_json::to_string(&def).unwrap()
}

/// Seed `r1`/`w1` with a run of [`check_workflow_snapshot`] in `status`; returns its id.
fn seed_check_run(conn: &Connection, status: &str) -> String {
    seed_repo_and_worktree(conn);
    let parent = AgentManager::new(conn)
        .create_run(Some("w1"), "workflow", None)
        .unwrap();
    let run = conductor_core::workflow::create_workflow_run_with_targets(
        conn,
        "check-wf",
        Some("w1"),
        None,
        Some("r1"),
        &parent.id,
        false,
        "manual",
        Some(&check_workflow_snapshot()),
        None,
        Some("test-repo/feat-test"),
    )
    .unwrap();
    conn.execute(
        "UPDATE workflow_runs SET status = ?1 WHERE id = ?2",
        [status, &run.id],
    )
    .unwrap();
    run.id.clone()
}

/// Add a row for the `check` step of `run_id`, as step `s1`.
fn seed_check_step(conn: &Connection, run_id: &str, status: &str) {
    conn.execute(
        "INSERT INTO workflow_run_steps \
         (id, workflow_run_id, step_name, role, status, position, started_at, iteration) \
         VALUES ('s1', ?1, 'check', 'script', ?2, 0, '2026-01-01T00:00:00Z', 0)",
        [run_id, status],
    )
    .unwrap();
}

/// A waiting run stopped at human gate `g1`; returns the run id.
fn seed_waiting_gate(conn: &Connection) -> String {
    let run_id = seed_check_run(conn, "waiting");
    conn.execute(
        "INSERT INTO workflow_run_steps \
         (id, workflow_run_id, step_name, role, position, status, started_at, gate_type) \
         VALUES ('g1', ?1, 'human_review', 'gate', 1, 'waiting', '2026-01-01T00:00:01Z', 'human_review')",
        [&run_id],
    )
    .unwrap();
    run_id
}

/// The run's stored status.
fn stored_run_status(conn: &Connection, run_id: &str) -> String {
    conn.query_row(
        "SELECT status FROM workflow_runs WHERE id = ?1",
        [run_id],
        |r| r.get(0),
    )
    .unwrap()
}

/// Tests that depend on the release's version: the release runs them after the version bump
/// (docs/development.md, "Tests that depend on the version").
mod release_version {
    use super::*;

    #[tokio::test]
    async fn contract_health() {
        let server = TestServer::spawn(|_| {}).await;
        let (status, body) = get_json(format!("{}/health", server.base)).await;
        assert_eq!(status, 200);
        assert_keys(
            &body,
            &[&["status", "version", "built_at", "release", "api"]],
        );
        assert_eq!(body["status"], "ok");
        assert_eq!(body["release"], env!("CARGO_PKG_VERSION"));
        assert_eq!(body["api"], conductor_server::routes::health::API_LEVEL);
        // `version` stays the git SHA, not the release version.
        assert_eq!(body["version"], conductor_core::build_info::get().git_sha);
        assert_ne!(body["version"], body["release"]);
    }
}

#[tokio::test]
async fn contract_list_repos() {
    let server = TestServer::spawn(seed_repo_and_worktree).await;
    let (status, body) = get_json(format!("{}/api/repos", server.base)).await;
    assert_eq!(status, 200);
    assert_eq!(body.as_array().unwrap().len(), 1);
    let repo = &body[0];
    assert_keys(repo, &[REPO_KEYS]);
    assert_eq!(repo["id"], "r1");
    assert_eq!(repo["slug"], "test-repo");
    assert_eq!(repo["local_path"], "/tmp/repo");
    assert_eq!(repo["remote_url"], "https://github.com/test/repo.git");
    assert_eq!(repo["workspace_dir"], "/tmp/ws");
    assert_eq!(repo["created_at"], "2024-01-01T00:00:00Z");
    assert_eq!(repo["allow_agent_issue_creation"], false);
}

#[tokio::test]
async fn contract_worktree_list_and_detail() {
    let server = TestServer::spawn(|conn| {
        seed_agent_run(conn);
        TicketSyncer::new(conn)
            .upsert_tickets(
                "r1",
                &[conductor_core::test_helpers::make_ticket("42", "Fix it")],
            )
            .unwrap();
        conn.execute(
            "UPDATE worktrees SET ticket_id = (SELECT id FROM tickets WHERE source_id = '42')",
            [],
        )
        .unwrap();
    })
    .await;

    let (status, list) = get_json(format!("{}/api/repos/r1/worktrees", server.base)).await;
    assert_eq!(status, 200);
    assert_eq!(list.as_array().unwrap().len(), 1);
    let (status, detail) = get_json(format!("{}/api/worktrees/w1", server.base)).await;
    assert_eq!(status, 200);
    for wt in [&list[0], &detail] {
        assert_keys(wt, &[WORKTREE_KEYS]);
        assert_eq!(wt["id"], "w1");
        assert_eq!(wt["repo_id"], "r1");
        assert_eq!(wt["slug"], "feat-test");
        assert_eq!(wt["branch"], "feat/test");
        assert_eq!(wt["path"], "/tmp/ws/feat-test");
        assert_eq!(wt["status"], "active");
        assert_eq!(wt["agent_status"], "running");
        assert_eq!(wt["ticket_title"], "Fix it");
        assert_eq!(wt["ticket_number"], "42");
    }

    let (status, _) = get_json(format!("{}/api/worktrees/nope", server.base)).await;
    assert_eq!(status, 404);
}

#[tokio::test]
async fn contract_agent_runs() {
    let server = TestServer::spawn(seed_agent_run).await;
    let url = format!("{}/api/agent/runs", server.base);

    let (status, all) = get_json(url.clone()).await;
    assert_eq!(status, 200);
    assert_eq!(all.as_array().unwrap().len(), 1);
    let run = &all[0];
    assert_keys(run, &[AGENT_RUN_KEYS]);
    assert_eq!(run["worktree_id"], "w1");
    assert_eq!(run["prompt"], "test prompt");
    assert_eq!(run["status"], "running");
    assert_eq!(run["runtime"], "claude");

    let (status, running) = get_json(format!("{url}?status=running")).await;
    assert_eq!((status, &running), (200, &all));
    let (status, completed) = get_json(format!("{url}?status=completed")).await;
    assert_eq!((status, completed), (200, json!([])));
    let (status, _) = get_json(format!("{url}?status=bogus")).await;
    assert_eq!(status, 400);

    let id = run["id"].as_str().unwrap();
    let (status, detail) = get_json(format!("{url}/{id}")).await;
    assert_eq!((status, &detail), (200, run));
    // An unknown id is a 400, not a 404: clients may rely on it.
    let (status, body) = get_json(format!("{url}/nope")).await;
    assert_eq!(status, 400);
    assert_keys(&body, &[ERROR_FIELDS]);
    assert_eq!(body["code"], "invalid_request");
    assert_eq!(body["message"], body["error"]);
}

#[tokio::test]
async fn contract_feedback_list_and_respond() {
    let server = TestServer::spawn(|conn| {
        seed_agent_run(conn);
        let mgr = AgentManager::new(conn);
        let run = mgr.latest_runs_by_worktree().unwrap().remove("w1").unwrap();
        mgr.request_feedback(
            &run.id,
            "Which one?",
            Some(&FeedbackRequestParams {
                feedback_type: FeedbackType::SingleSelect,
                options: Some(vec![FeedbackOption {
                    value: "a".into(),
                    label: "Option A".into(),
                }]),
                timeout_secs: Some(600),
            }),
        )
        .unwrap();
    })
    .await;
    let (_, runs) = get_json(format!("{}/api/agent/runs", server.base)).await;
    assert_eq!(runs[0]["status"], "waiting_for_feedback");
    let run_id = runs[0]["id"].as_str().unwrap();
    let list_url = format!("{}/api/agent/runs/{run_id}/feedback", server.base);

    let (status, list) = get_json(list_url.clone()).await;
    assert_eq!(status, 200);
    assert_eq!(list.as_array().unwrap().len(), 1);
    let pending = &list[0];
    assert_keys(pending, &[FEEDBACK_KEYS, &["options", "timeout_secs"]]);
    assert_eq!(pending["run_id"], run_id);
    assert_eq!(pending["prompt"], "Which one?");
    assert_eq!(pending["status"], "pending");
    assert_eq!(pending["response"], Value::Null);
    assert_eq!(pending["feedback_type"], "single_select");
    assert_eq!(
        pending["options"],
        json!([{"value": "a", "label": "Option A"}])
    );
    assert_eq!(pending["timeout_secs"], 600);

    let id = pending["id"].as_str().unwrap();
    let respond = |wt: &str| {
        format!(
            "{}/api/worktrees/{wt}/agent/feedback/{id}/respond",
            server.base
        )
    };
    let body = json!({ "response": "a" });

    // Another worktree's path must not answer it.
    let (status, _) = post_json(respond("other"), body.clone()).await;
    assert_eq!(status, 400);
    assert_eq!(get_json(list_url.clone()).await.1[0]["status"], "pending");

    let (status, answered) = post_json(respond("w1"), body).await;
    assert_eq!(status, 200);
    assert_keys(&answered, &[FEEDBACK_KEYS, &["options", "timeout_secs"]]);
    assert_eq!(answered["id"], id);
    assert_eq!(answered["status"], "responded");
    assert_eq!(answered["response"], "a");
    assert!(answered["responded_at"].is_string());
    assert_eq!(get_json(list_url).await.1[0], answered);
    let (_, run) = get_json(format!("{}/api/agent/runs/{run_id}", server.base)).await;
    assert_eq!(run["status"], "running", "the agent resumes");
}

/// A Claude session's permission request is listed as a `permission` with no actions, and an
/// answer to it is refused with a 409 `answered_in_session` that changes nothing (#4802).
#[tokio::test]
async fn respond_to_a_session_permission_is_refused() {
    let server = TestServer::spawn(|conn| {
        seed_repo_and_worktree(conn);
        conductor_core::test_helpers::make_session_permission_request(
            conn,
            "s1",
            "/tmp/ws/feat-test",
            "2027-01-01T18:02:11Z",
        );
    })
    .await;
    let conn = conductor_core::db::open_database(&server.db_path).unwrap();
    let (run_id, feedback_id): (String, String) = conn
        .query_row(
            "SELECT run_id, id FROM feedback_requests WHERE status = 'pending'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();

    let (status, body) = get_json(format!("{}/api/needs-you", server.base)).await;
    assert_eq!(status, 200);
    let requests = body["requests"].as_array().unwrap();
    assert_eq!(requests.len(), 1, "{body}");
    assert_eq!(
        requests[0]["request"],
        json!({
            "kind": "permission",
            "asks": "A Claude session waits for a permission: answer it where the session runs.",
            "who": "person",
            "subject": { "type": "agent_run", "id": run_id },
            "asker": { "type": "agent_run", "id": run_id },
            "since": "2027-01-01T18:02:11Z",
            "actions": [],
            "claim": null,
            "gate": null,
        })
    );

    let (status, body) = post_json(
        format!(
            "{}/api/worktrees/w1/agent/feedback/{feedback_id}/respond",
            server.base
        ),
        json!({ "response": "yes" }),
    )
    .await;
    assert_eq!(status, 409);
    assert_eq!(
        body,
        json!({
            "code": "answered_in_session",
            "message": "This is a Claude session's permission request: answer it where the session runs. Dismiss it if the session no longer waits.",
            "ids": [],
            "error": "This is a Claude session's permission request: answer it where the session runs. Dismiss it if the session no longer waits.",
        })
    );

    let (fb_status, response, run_status): (String, Option<String>, String) = conn
        .query_row(
            "SELECT f.status, f.response, a.status FROM feedback_requests f \
             JOIN agent_runs a ON a.id = f.run_id WHERE f.id = ?1",
            [&feedback_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(fb_status, "pending");
    assert_eq!(response, None);
    assert_eq!(run_status, "waiting_for_feedback");
    let (_, body) = get_json(format!("{}/api/needs-you", server.base)).await;
    assert_eq!(
        body["requests"][0]["request"]["kind"], "permission",
        "{body}"
    );
}

/// A plain text request leaves `options` and `timeout_secs` out.
#[tokio::test]
async fn contract_feedback_without_options() {
    let server = TestServer::spawn(|conn| {
        seed_repo_and_worktree(conn);
        conductor_core::test_helpers::insert_test_agent_run(conn, "ar1", "w1");
        AgentManager::new(conn)
            .request_feedback("ar1", "Why?", None)
            .unwrap();
    })
    .await;
    let (status, list) = get_json(format!("{}/api/agent/runs/ar1/feedback", server.base)).await;
    assert_eq!(status, 200);
    assert_keys(&list[0], &[FEEDBACK_KEYS]);
    assert_eq!(list[0]["feedback_type"], "text");
}

/// Give the running script step `id` progress and a last output (#4123), as runkon stores them.
fn report_progress(conn: &Connection, id: &str) {
    conn.execute(
        "UPDATE workflow_run_steps SET last_output_at = '2026-12-23T12:00:00Z', \
         progress = '{\"doing\":\"UI tests\",\"done\":43,\"total\":74}' WHERE id = ?1",
        [id],
    )
    .unwrap();
}

/// Assert that `step` shows what [`report_progress`] stored.
#[track_caller]
fn assert_progress(step: &Value) {
    let progress = json!({"doing": "UI tests", "done": 43, "total": 74});
    assert_eq!(step["progress"], progress, "{step}");
    assert_eq!(step["last_output_at"], "2026-12-23T12:00:00Z", "{step}");
}

#[tokio::test]
async fn contract_workflow_run_list() {
    let server = TestServer::spawn(|conn| {
        let run_id = seed_check_run(conn, "running");
        seed_check_step(conn, &run_id, "running");
        report_progress(conn, "s1");
    })
    .await;
    let url = format!("{}/api/workflows/runs", server.base);

    let (status, body) = get_json(url.clone()).await;
    assert_eq!(status, 200);
    assert_eq!(body.as_array().unwrap().len(), 1);
    let run = &body[0];
    // No past runs, so there are no estimates to show.
    assert_keys(
        run,
        &[
            workflow_run_list_keys().as_slice(),
            &[
                "active_steps",
                "repo_slug",
                "worktree_slug",
                "total_steps",
                "current_step",
                "current_step_name",
                "current_iteration",
                "person_request",
                "wait",
            ],
        ],
    );
    // Always there, `null` with nothing to answer.
    assert!(run["person_request"].is_null(), "{run}");
    assert_eq!(run["workflow_name"], "check-wf");
    assert_eq!(run["status"], "running");
    assert_eq!(run["target_label"], "test-repo/feat-test");
    assert_eq!(run["repo_slug"], "test-repo");
    assert_eq!(run["worktree_slug"], "feat-test");
    assert_eq!(run["total_steps"], 1);
    assert_eq!(run["current_step"], 1);
    assert_eq!(run["current_step_name"], "check");
    assert_eq!(run["current_iteration"], 0);
    assert_eq!(run["active_steps"].as_array().unwrap().len(), 1);
    // Each active step says its pool (#4189); this one is in none.
    assert_keys(&run["active_steps"][0], &[STEP_KEYS, &["pool"]]);
    assert!(run["active_steps"][0]["pool"].is_null(), "{run}");
    assert_progress(&run["active_steps"][0]);

    let (status, completed) = get_json(format!("{url}?status=completed")).await;
    assert_eq!((status, completed), (200, json!([])));
}

// ── What a run list leaves out (#4496) ─────────────────────────────────

/// Give run `run_id` the inputs `inputs`.
fn set_inputs(conn: &Connection, run_id: &str, inputs: &Value) {
    conn.execute(
        "UPDATE workflow_runs SET inputs = ?1 WHERE id = ?2",
        [inputs.to_string().as_str(), run_id],
    )
    .unwrap();
}

/// A run in the list has no `definition_snapshot`, and the detail has it.
#[tokio::test]
async fn a_listed_run_has_no_definition_and_its_detail_has_it() {
    let server = TestServer::spawn(|conn| {
        seed_check_run(conn, "running");
    })
    .await;
    let runs = format!("{}/api/workflows/runs", server.base);
    let (status, list) = get_json(runs.clone()).await;
    assert_eq!(status, 200);
    let listed = &list[0];
    assert!(listed.get("definition_snapshot").is_none(), "{listed}");

    let (status, run) = get_json(format!("{runs}/{}", listed["id"].as_str().unwrap())).await;
    assert_eq!(status, 200);
    assert_eq!(
        run["definition_snapshot"].as_str(),
        Some(check_workflow_snapshot().as_str()),
        "{run}"
    );
}

/// A value of 1,000 characters stays in `inputs`, one of 1,001 is left out and named in
/// `inputs_left_out`, counting characters, not bytes. The detail has every input.
#[tokio::test]
async fn a_listed_run_leaves_out_the_inputs_over_1000_characters() {
    let inputs = json!({
        "a": "x".repeat(1000),
        "b": "x".repeat(1001),
        // 1,001 characters, 2,002 bytes.
        "c": "é".repeat(1001),
        // 1,000 characters, 2,000 bytes: more than 1,000 bytes, and it stays.
        "d": "é".repeat(1000),
        "short": "41",
    });
    let seeded = inputs.clone();
    let server = TestServer::spawn(move |conn| {
        let run_id = seed_check_run(conn, "running");
        set_inputs(conn, &run_id, &seeded);
    })
    .await;
    let runs = format!("{}/api/workflows/runs", server.base);
    let (_, list) = get_json(runs.clone()).await;
    let listed = &list[0];
    assert_eq!(
        listed["inputs"],
        json!({"a": "x".repeat(1000), "d": "é".repeat(1000), "short": "41"}),
        "{listed}"
    );
    assert_eq!(listed["inputs_left_out"], json!(["b", "c"]), "{listed}");

    let (_, run) = get_json(format!("{runs}/{}", listed["id"].as_str().unwrap())).await;
    assert_eq!(run["inputs"], inputs);
    assert!(run.get("inputs_left_out").is_none(), "{run}");
}

/// Without a long value, `inputs_left_out` is there and empty.
#[tokio::test]
async fn a_listed_run_without_a_long_input_leaves_out_nothing() {
    let server = TestServer::spawn(|conn| {
        let run_id = seed_check_run(conn, "running");
        set_inputs(conn, &run_id, &json!({"ticket_title": "Fix the login"}));
    })
    .await;
    let (_, list) = get_json(format!("{}/api/workflows/runs", server.base)).await;
    assert_eq!(list[0]["inputs"], json!({"ticket_title": "Fix the login"}));
    assert_eq!(list[0]["inputs_left_out"], json!([]));
}

/// The list still computes `total_steps`, `current_step`, `current_step_name` and
/// `max_iterations` from the run's definition, which it no longer sends.
#[tokio::test]
async fn a_listed_run_keeps_the_figures_of_its_definition() {
    let def = conductor_core::workflow::parse_workflow_str(
        "workflow check-wf {\n  meta { trigger = \"manual\" targets = [\"worktree\"] }\n  \
         do {\n    max_iterations = 4\n    script check { run = \"check.sh\" }\n  \
         } while check.has_errors\n}\n",
        "<test>",
    )
    .unwrap();
    let snapshot = serde_json::to_string(&def).unwrap();
    let server = TestServer::spawn(move |conn| {
        let run_id = seed_check_run(conn, "running");
        conn.execute(
            "UPDATE workflow_runs SET definition_snapshot = ?1 WHERE id = ?2",
            [snapshot.as_str(), run_id.as_str()],
        )
        .unwrap();
        seed_check_step(conn, &run_id, "running");
    })
    .await;
    let (_, list) = get_json(format!("{}/api/workflows/runs", server.base)).await;
    let run = &list[0];
    assert!(run.get("definition_snapshot").is_none(), "{run}");
    assert_eq!(run["total_steps"], def.total_nodes(), "{run}");
    assert_eq!(run["current_step"], 1, "{run}");
    assert_eq!(run["current_step_name"], "check", "{run}");
    assert_eq!(run["max_iterations"], 4, "{run}");
}

#[tokio::test]
async fn contract_workflow_run_detail_and_steps() {
    let server = TestServer::spawn(|conn| {
        let run_id = seed_check_run(conn, "running");
        seed_check_step(conn, &run_id, "running");
        report_progress(conn, "s1");
        // Not in the definition, so it gets no attempt label.
        conn.execute(
            "INSERT INTO workflow_run_steps \
             (id, workflow_run_id, step_name, role, status, position, iteration) \
             VALUES ('s2', ?1, 'other', 'actor', 'pending', 1, 0)",
            [&run_id],
        )
        .unwrap();
    })
    .await;
    let runs = format!("{}/api/workflows/runs", server.base);
    let (_, list) = get_json(runs.clone()).await;
    let run_id = list[0]["id"].as_str().unwrap();

    let (status, run) = get_json(format!("{runs}/{run_id}")).await;
    assert_eq!(status, 200);
    assert_keys(
        &run,
        &[
            WORKFLOW_RUN_KEYS,
            &["active_steps", "person_request", "wait"],
        ],
    );
    assert!(run["person_request"].is_null(), "{run}");
    assert_eq!(run["active_steps"].as_array().unwrap().len(), 1, "{run}");
    assert_keys(&run["active_steps"][0], &[STEP_KEYS, &["pool"]]);
    assert_progress(&run["active_steps"][0]);
    assert_eq!(run["id"], run_id);
    assert_eq!(run["workflow_name"], "check-wf");
    assert_eq!(run["worktree_id"], "w1");
    assert_eq!(run["repo_id"], "r1");
    assert_eq!(run["status"], "running");
    let (status, _) = get_json(format!("{runs}/nope")).await;
    assert_eq!(status, 404);

    let (status, steps) = get_json(format!("{runs}/{run_id}/steps")).await;
    assert_eq!(status, 200);
    assert_eq!(steps.as_array().unwrap().len(), 2);
    assert_keys(&steps[0], &[STEP_KEYS, &["attempt", "max_attempts"]]);
    assert_eq!(steps[0]["id"], "s1");
    assert_eq!(steps[0]["step_name"], "check");
    assert_eq!(steps[0]["status"], "running");
    assert_eq!(steps[0]["attempt"], 1);
    assert_eq!(steps[0]["max_attempts"], 2);
    assert_progress(&steps[0]);
    assert_keys(&steps[1], &[STEP_KEYS]);
    // One that reports nothing has both, as `null`.
    assert!(steps[1]["progress"].is_null(), "{steps}");
    assert!(steps[1]["last_output_at"].is_null(), "{steps}");
}

/// A running script step that says it waits for a person has it in `script_wait` of its step,
/// and `GET /api/needs-you` lists it as the run's `script_wait` request, with the script's
/// message (#4616).
#[tokio::test]
async fn contract_a_script_that_waits_for_a_person() {
    let message = "Allow access in the dialog on this Mac";
    let server =
        TestServer::spawn(|conn| {
            let run_id = seed_check_run(conn, "running");
            seed_check_step(conn, &run_id, "running");
            conn.execute(
            "UPDATE workflow_run_steps SET script_wait = ?1 WHERE id = 's1'",
            [json!({"kind": "person", "message": message, "since_at": "2026-01-01T00:03:00Z"})
                .to_string()],
        )
        .unwrap();
        })
        .await;
    let runs = format!("{}/api/workflows/runs", server.base);
    let (_, list) = get_json(runs.clone()).await;
    let run_id = list[0]["id"].as_str().unwrap();

    let (status, steps) = get_json(format!("{runs}/{run_id}/steps")).await;
    assert_eq!(status, 200);
    assert_eq!(
        steps[0]["script_wait"],
        json!({"kind": "person", "message": message, "since_at": "2026-01-01T00:03:00Z"}),
        "{steps}"
    );

    let (status, body) = get_json(format!("{}/api/needs-you", server.base)).await;
    assert_eq!(status, 200);
    let requests: Vec<&Value> = body["requests"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["request"]["kind"] == "script_wait")
        .collect();
    assert_eq!(requests.len(), 1, "{body}");
    let request = &requests[0]["request"];
    assert_eq!(request["asks"], message);
    assert_eq!(request["subject"], json!({"type": "run", "id": run_id}));
    assert_eq!(request["since"], "2026-01-01T00:03:00Z");
    assert_eq!(request["actions"], json!([]));
}

/// Cancelling answers, stores the status and announces it on the event stream.
#[tokio::test]
async fn contract_cancel_and_live_event() {
    let server = TestServer::spawn(|conn| {
        seed_check_run(conn, "running");
    })
    .await;
    let runs = format!("{}/api/workflows/runs", server.base);
    let (_, list) = get_json(runs.clone()).await;
    let run_id = list[0]["id"].as_str().unwrap();

    let mut stream = reqwest::get(format!("{}/api/events", server.base))
        .await
        .unwrap();
    let (status, body) = post_json(format!("{runs}/{run_id}/cancel"), json!({})).await;
    assert_eq!(status, 200);
    assert_eq!(body, json!({"status": "cancelled", "run_id": run_id}));
    assert_eq!(stored_run_status(&server.conn(), run_id), "cancelled");

    let chunk = tokio::time::timeout(std::time::Duration::from_secs(10), stream.chunk())
        .await
        .expect("an event arrives")
        .unwrap()
        .unwrap();
    let text = String::from_utf8(chunk.to_vec()).unwrap();
    assert!(
        text.contains("event: workflow_run_status_changed"),
        "{text}"
    );
    let data = text
        .lines()
        .find_map(|l| l.strip_prefix("data: "))
        .expect("a data line");
    assert_eq!(
        serde_json::from_str::<Value>(data).unwrap(),
        json!({
            "event": "workflow_run_status_changed",
            "data": {"run_id": run_id, "worktree_id": "w1", "status": "cancelled", "releases_milestone": null},
        })
    );

    let (status, _) = post_json(format!("{runs}/nope/cancel"), json!({})).await;
    assert_eq!(status, 404);
}

/// The run shows the stuck signs seen on its agent steps and on a child run's, as a field (#4090);
/// a run without one has no such field.
#[tokio::test]
async fn contract_workflow_run_detail_shows_its_stuck_signs() {
    let server = TestServer::spawn(|conn| {
        let run_id = seed_check_run(conn, "running");
        conn.execute(
            "INSERT INTO workflow_runs \
             (id, workflow_name, parent_run_id, parent_workflow_run_id, status, dry_run, \
              trigger, started_at) \
             SELECT 'child', 'child-wf', parent_run_id, id, 'running', 0, 'manual', started_at \
             FROM workflow_runs WHERE id = ?1",
            [&run_id],
        )
        .unwrap();
        let seen = conductor_core::workflow::stuck_signs::StuckSignSeen {
            sign: conductor_core::workflow::stuck_signs::StuckSign::NoChange,
            run_id: "child".to_string(),
            step_name: "implement".to_string(),
            iteration: 0,
            step_id: "s1".to_string(),
            agent_run_id: Some("a1".to_string()),
            detail: "no change to the worktree in 20 turns (turns 1\u{2013}20)".to_string(),
            turn: 20,
            seen_at: "2026-01-01T00:10:00+00:00".to_string(),
        };
        assert!(conductor_core::workflow::stuck_signs::record(conn, &seen).unwrap());
    })
    .await;
    let runs = format!("{}/api/workflows/runs", server.base);
    let (_, list) = get_json(format!("{runs}?top_level_only=true")).await;
    let run_id = list[0]["id"].as_str().unwrap();

    let (status, run) = get_json(format!("{runs}/{run_id}")).await;
    assert_eq!(status, 200, "{run}");
    assert_eq!(
        run["stuck_signs"],
        json!([{
            "sign": "no_change",
            "run_id": "child",
            "step_name": "implement",
            "iteration": 0,
            "step_id": "s1",
            "agent_run_id": "a1",
            "detail": "no change to the worktree in 20 turns (turns 1\u{2013}20)",
            "turn": 20,
            "seen_at": "2026-01-01T00:10:00+00:00",
        }]),
        "{run}"
    );
    let (status, child) = get_json(format!("{runs}/child")).await;
    assert_eq!(status, 200, "{child}");
    assert_eq!(child["stuck_signs"][0]["sign"], "no_change", "{child}");
    server
        .conn()
        .execute("DELETE FROM agent_stuck_signs", [])
        .unwrap();
    let (_, run) = get_json(format!("{runs}/{run_id}")).await;
    assert!(run.get("stuck_signs").is_none(), "{run}");
}

/// The run names its waiting gates with the step ID an answer needs, a child run's too, and an
/// ended run names none (#3822).
#[tokio::test]
async fn contract_workflow_run_detail_names_its_waiting_gates() {
    let server = TestServer::spawn(|conn| {
        let run_id = seed_waiting_gate(conn);
        conn.execute(
            "INSERT INTO workflow_runs \
             (id, workflow_name, parent_run_id, parent_workflow_run_id, status, dry_run, \
              trigger, started_at) \
             SELECT 'child', 'child-wf', parent_run_id, id, 'waiting', 0, 'manual', started_at \
             FROM workflow_runs WHERE id = ?1",
            [&run_id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO workflow_run_steps \
             (id, workflow_run_id, step_name, role, position, status, started_at, gate_type) \
             VALUES ('g2', 'child', 'merge', 'gate', 1, 'waiting', '2026-01-03T00:00:00Z', \
             'human_approval')",
            [],
        )
        .unwrap();
    })
    .await;
    let runs = format!("{}/api/workflows/runs", server.base);
    let (_, list) = get_json(format!("{runs}?status=waiting&top_level_only=true")).await;
    let run_id = list[0]["id"].as_str().unwrap();

    let (status, run) = get_json(format!("{runs}/{run_id}")).await;
    assert_eq!(status, 200, "{run}");
    assert_keys(
        &run,
        &[
            WORKFLOW_RUN_KEYS,
            &["waiting_gates", "active_steps", "person_request", "wait"],
        ],
    );
    // The oldest gate is the one a person is asked about; `blocked_on` and `waiting_gates`
    // stay.
    let request = &run["person_request"];
    assert_eq!(request["kind"], "gate", "{run}");
    assert_eq!(request["who"], "person", "{request}");
    assert_eq!(request["subject"], json!({"type": "run", "id": run_id}));
    assert!(request["asker"].is_null(), "{request}");
    assert_eq!(request["since"], "2026-01-01T00:00:01Z");
    assert!(run.get("blocked_on").is_some(), "{run}");
    // The list entry carries the same request.
    assert_eq!(&list[0]["person_request"], request, "{list}");
    assert_eq!(
        run["waiting_gates"],
        json!([
            {"run_id": run_id, "step_id": "g1", "step_name": "human_review", "gate_type": "human_review"},
            {"run_id": "child", "step_id": "g2", "step_name": "merge", "gate_type": "human_approval"},
        ])
    );

    server
        .conn()
        .execute(
            "UPDATE workflow_runs SET status = 'cancelled' WHERE id = ?1 OR id = 'child'",
            [run_id],
        )
        .unwrap();
    let (_, run) = get_json(format!("{runs}/{run_id}")).await;
    assert_keys(&run, &[WORKFLOW_RUN_KEYS, &["person_request", "wait"]]);
    assert!(run["person_request"].is_null(), "{run}");
}

/// Resuming answers at once and runs the workflow on the server's own database.
#[tokio::test]
async fn contract_resume_failed_run() {
    use std::os::unix::fs::PermissionsExt;

    let checkout = tempfile::tempdir().unwrap();
    let script = checkout.path().join(".conductor/scripts/check.sh");
    std::fs::create_dir_all(script.parent().unwrap()).unwrap();
    std::fs::write(&script, "#!/bin/sh\nexit 0\n").unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = checkout.path().to_str().unwrap().to_string();

    let server = TestServer::spawn(|conn| {
        seed_check_run(conn, "failed");
        conn.execute("UPDATE repos SET local_path = ?1", [&path])
            .unwrap();
        conn.execute("UPDATE worktrees SET path = ?1", [&path])
            .unwrap();
    })
    .await;
    let runs = format!("{}/api/workflows/runs", server.base);
    let (_, list) = get_json(format!("{runs}?status=failed")).await;
    let run_id = list[0]["id"].as_str().unwrap();

    let (status, body) = post_json(format!("{runs}/{run_id}/resume"), json!({})).await;
    assert_eq!(status, 202, "{body}");
    assert_eq!(body, json!({"status": "resuming", "run_id": run_id}));

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        let stored = stored_run_status(&server.conn(), run_id);
        if stored == "completed" {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the resumed run is still {stored}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }

    // A completed run is final: resuming or restarting it is refused with 409 (#3993).
    for req in [json!({}), json!({"restart": true})] {
        let (status, body) = post_json(format!("{runs}/{run_id}/resume"), req.clone()).await;
        assert_eq!(status, 409, "{req}: {body}");
        assert_eq!(body["code"], "run_not_resumable", "{body}");
        let error = body["error"].as_str().unwrap();
        assert!(error.contains("completed"), "{body}");
        assert!(error.contains("Start a new run"), "{body}");
    }
    let (status, _) = post_json(format!("{runs}/nope/resume"), json!({})).await;
    assert_eq!(status, 404);
}

/// A resume's `max_turns` (#4089) is refused with a 400 and a clear message when it is 0, has no
/// `from_step`, or names a step that isn't an agent step; the run is left as it was.
#[tokio::test]
async fn contract_resume_refuses_a_max_turns_that_cannot_hold() {
    let server = TestServer::spawn(|conn| {
        seed_check_run(conn, "failed");
    })
    .await;
    let runs = format!("{}/api/workflows/runs", server.base);
    let (_, list) = get_json(format!("{runs}?status=failed")).await;
    let run_id = list[0]["id"].as_str().unwrap();
    for (req, says) in [
        (json!({"from_step": "check", "max_turns": 0}), "at least 1"),
        (json!({"max_turns": 500}), "needs --from-step"),
    ] {
        let (status, body) = post_json(format!("{runs}/{run_id}/resume"), req.clone()).await;
        assert_eq!(status, 400, "{req}: {body}");
        let error = body["error"].as_str().unwrap();
        assert!(error.contains(says), "{req}: {body}");
        assert_eq!(stored_run_status(&server.conn(), run_id), "failed", "{req}");
    }
    assert_eq!(
        conductor_core::workflow::turn_limit::step_turn_limit(&server.conn(), run_id, "check")
            .unwrap(),
        None
    );
}

/// A cancelled run is final too: resuming it is refused with 409 and leaves it cancelled.
#[tokio::test]
async fn contract_resume_cancelled_run_is_refused() {
    let server = TestServer::spawn(|conn| {
        seed_check_run(conn, "cancelled");
    })
    .await;
    let runs = format!("{}/api/workflows/runs", server.base);
    let (_, list) = get_json(format!("{runs}?status=cancelled")).await;
    let run_id = list[0]["id"].as_str().unwrap();

    let (status, body) = post_json(format!("{runs}/{run_id}/resume"), json!({})).await;
    assert_eq!(status, 409, "{body}");
    assert_eq!(
        body,
        error_body(
            "run_not_resumable",
            "Cannot resume a cancelled workflow run."
        )
    );
    assert_eq!(stored_run_status(&server.conn(), run_id), "cancelled");
}

/// A running run is not final, so its refusal keeps its 500.
#[tokio::test]
async fn contract_resume_running_run_keeps_500() {
    let server = TestServer::spawn(|conn| {
        seed_check_run(conn, "running");
    })
    .await;
    let runs = format!("{}/api/workflows/runs", server.base);
    let (_, list) = get_json(format!("{runs}?status=running")).await;
    let run_id = list[0]["id"].as_str().unwrap();

    let (status, body) = post_json(format!("{runs}/{run_id}/resume"), json!({})).await;
    assert_eq!(status, 500, "{body}");
    // Not a refusal with a code of its own: the code of its status.
    assert_eq!(body["code"], "internal_error", "{body}");
    assert!(
        body["error"].as_str().unwrap().contains("already running"),
        "{body}"
    );
}

/// A run that waits at a gate whose process is alive continues by itself once it is answered.
#[tokio::test]
async fn contract_resume_waiting_run_with_a_live_engine_is_refused() {
    let server = TestServer::spawn(|conn| {
        let run_id = seed_waiting_gate(conn);
        conn.execute(
            "UPDATE workflow_runs SET owner_token = 'engine', \
                 lease_until = datetime('now', '+1 hour') WHERE id = ?1",
            [&run_id],
        )
        .unwrap();
    })
    .await;
    let runs = format!("{}/api/workflows/runs", server.base);
    let (_, list) = get_json(format!("{runs}?status=waiting")).await;
    let run_id = list[0]["id"].as_str().unwrap();

    let (status, body) = post_json(format!("{runs}/{run_id}/resume"), json!({})).await;
    assert_eq!(status, 500, "{body}");
    // Not a refusal with a code of its own: the code of its status.
    assert_eq!(body["code"], "internal_error", "{body}");
    assert!(
        body["error"].as_str().unwrap().contains("still alive"),
        "{body}"
    );
    assert_eq!(stored_run_status(&server.conn(), run_id), "waiting");
}

/// A queue item's run is resumed by the queue's rules: while the item runs, not at all.
#[tokio::test]
async fn contract_resume_queued_run_follows_the_queue() {
    let server = TestServer::spawn(|conn| {
        let run_id = seed_check_run(conn, "failed");
        seed_check_step(conn, &run_id, "failed");
        let items = queue_tickets(conn, &["1"]);
        queue::edit_item(conn, &items[0], |item| {
            item.state = queue::QueueState::Running;
            item.workflow_run_id = Some(run_id.clone());
            item.worktree_id = Some("w1".into());
        })
        .unwrap();
    })
    .await;
    let runs = format!("{}/api/workflows/runs", server.base);
    let (_, list) = get_json(format!("{runs}?status=failed")).await;
    let run_id = list[0]["id"].as_str().unwrap();
    let url = format!("{runs}/{run_id}/resume");

    let (status, body) = post_json(url.clone(), json!({})).await;
    assert_eq!(status, 409, "{body}");
    assert_eq!(body["code"], "run_not_resumable", "{body}");
    let error = body["error"].as_str().unwrap();
    assert!(error.contains("queue item test-repo#1"), "{body}");
    assert!(error.contains("conductor queue retry"), "{body}");

    // Once it failed, the queue runner resumes it.
    let item = queue::list_items(&server.conn()).unwrap().remove(0);
    let from = queue::ParkedFrom::Run;
    queue::park_item(&server.conn(), &item.id, "failed", from, None, None, None).unwrap();
    let (status, body) = post_json(url, json!({"from_step": "check"})).await;
    assert_eq!(status, 202, "{body}");
    assert_eq!(body, json!({"status": "resuming", "run_id": run_id}));
    let item = queue::get_item(&server.conn(), &item.id).unwrap();
    assert_eq!(item.resume_from_step.as_deref(), Some("check"));
    assert_eq!(stored_run_status(&server.conn(), run_id), "failed");
}

/// The answer names the run and the step, and both have to match.
#[tokio::test]
async fn contract_gate_answer_for_another_runs_step_is_refused() {
    let server = TestServer::spawn(|conn| {
        seed_waiting_gate(conn);
        conductor_core::test_helpers::insert_test_wf_run(conn, "other", "wf", "waiting", None);
    })
    .await;
    for action in ["approve", "reject"] {
        let url = format!("{}/api/workflows/runs/other/gate/{action}", server.base);
        let (status, body) = post_json(url, json!({"step_id": "g1"})).await;
        assert_eq!(status, 409, "{body}");
        assert_eq!(body["code"], "gate_not_waiting", "{body}");
        let error = body["error"].as_str().unwrap();
        assert!(error.contains("it belongs to run"), "{body}");
    }
    let g1: String = server
        .conn()
        .query_row(
            "SELECT status FROM workflow_run_steps WHERE id = 'g1'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(g1, "waiting");
}

#[tokio::test]
async fn contract_gate_approve_and_reject() {
    for (action, answer, stored) in [
        ("approve", "approved", "completed"),
        ("reject", "rejected", "failed"),
    ] {
        let server = TestServer::spawn(|conn| {
            seed_waiting_gate(conn);
        })
        .await;
        let runs = format!("{}/api/workflows/runs", server.base);
        let (_, list) = get_json(format!("{runs}?status=waiting")).await;
        let run_id = list[0]["id"].as_str().unwrap();

        let url = format!("{runs}/{run_id}/gate/{action}");
        let (status, body) = post_json(url, json!({"step_id": "g1", "feedback": "a note"})).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(
            body,
            json!({
                "status": answer,
                "step_id": "g1",
                "waiting_for_slot": false,
                "waiting_for_merge": false,
            })
        );
        let row: (String, Option<String>) = server
            .conn()
            .query_row(
                "SELECT status, gate_feedback FROM workflow_run_steps WHERE id = 'g1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(row, (stored.to_string(), Some("a note".to_string())));
        // A web route's answer is a person's (#4004).
        let recorded: (String, String, Option<String>, Option<String>) = server
            .conn()
            .query_row(
                "SELECT actor, kind, step_id, note FROM queue_actions",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        let kind = format!("gate_{action}");
        let expected = (
            "person".into(),
            kind,
            Some("g1".into()),
            Some("a note".into()),
        );
        assert_eq!(recorded, expected);
    }
}

/// The run of a queue item with no free slot waits for one, and the response says so (#3801).
#[tokio::test]
async fn contract_gate_answer_says_when_the_run_waits_for_a_queue_slot() {
    for (action, answer) in [("approve", "approved"), ("reject", "rejected")] {
        let server = TestServer::spawn(|conn| {
            let run_id = seed_waiting_gate(conn);
            conductor_core::test_helpers::seed_full_queue(conn, "r1", &run_id);
        })
        .await;
        let runs = format!("{}/api/workflows/runs", server.base);
        let (_, list) = get_json(format!("{runs}?status=waiting")).await;
        let run_id = list[0]["id"].as_str().unwrap();

        let url = format!("{runs}/{run_id}/gate/{action}");
        let (status, body) = post_json(url, json!({"step_id": "g1", "feedback": "a note"})).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["status"], answer);
        assert_eq!(body["waiting_for_slot"], true);
        assert_eq!(body["waiting_for_merge"], false);
        let message = body["message"].as_str().unwrap();
        assert!(message.contains("free queue slot"), "{message}");
    }
}

/// A merge run that has to let another merge finish first says so.
#[tokio::test]
async fn contract_gate_answer_says_when_the_run_waits_for_a_merge() {
    for (action, answer) in [("approve", "approved"), ("reject", "rejected")] {
        let server = TestServer::spawn(|conn| {
            let run_id = seed_waiting_gate(conn);
            conductor_core::test_helpers::seed_busy_merge_lane(conn, "r1", &run_id);
        })
        .await;
        let runs = format!("{}/api/workflows/runs", server.base);
        let (_, list) = get_json(format!("{runs}?status=waiting")).await;
        let run_id = list[0]["id"].as_str().unwrap();

        let url = format!("{runs}/{run_id}/gate/{action}");
        let (status, body) = post_json(url, json!({"step_id": "g1", "feedback": "a note"})).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["status"], answer);
        assert_eq!(body["waiting_for_slot"], false);
        assert_eq!(body["waiting_for_merge"], true);
        let message = body["message"].as_str().unwrap();
        assert!(message.contains("merge"), "{message}");
    }
}

/// A late answer gets the 409 the iPhone app is built against, and the next gate keeps waiting
/// (#3822).
#[tokio::test]
async fn contract_gate_answer_is_refused_when_it_is_late_or_names_no_gate() {
    for action in ["approve", "reject"] {
        let server = TestServer::spawn(|conn| {
            let run_id = seed_waiting_gate(conn);
            // Answered on another day, so the time has a date.
            conn.execute(
                "UPDATE workflow_run_steps SET status = 'completed', gate_approved_by = 'devin', \
                 gate_approved_at = '2026-01-02T12:00:00+00:00' WHERE id = 'g1'",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO workflow_run_steps \
                 (id, workflow_run_id, step_name, role, position, status, started_at, gate_type) \
                 VALUES ('g2', ?1, 'merge', 'gate', 2, 'waiting', '2026-01-03T00:00:00Z', \
                 'human_approval')",
                [&run_id],
            )
            .unwrap();
        })
        .await;
        let runs = format!("{}/api/workflows/runs", server.base);
        let (_, list) = get_json(format!("{runs}?status=waiting")).await;
        let run_id = list[0]["id"].as_str().unwrap();
        let url = format!("{runs}/{run_id}/gate/{action}");
        let waiting = json!([{
            "run_id": run_id,
            "step_id": "g2",
            "step_name": "merge",
            "gate_type": "human_approval",
        }]);

        let (status, body) = post_json(url.clone(), json!({"step_id": "g1"})).await;
        assert_eq!(status, 409, "{body}");
        let at = chrono::DateTime::parse_from_rfc3339("2026-01-02T12:00:00+00:00")
            .unwrap()
            .with_timezone(&chrono::Local)
            .format("%Y-%m-%d %H:%M");
        assert_eq!(
            body,
            json!({
                "code": "gate_already_answered",
                "message": format!("already approved by devin at {at}"),
                "ids": [],
                "error": format!("already approved by devin at {at}"),
                "waiting_gates": waiting,
            })
        );

        for (sent, expected, code) in [
            (json!({}), 422, "gate_step_id_required"),
            (json!({"step_id": "nope"}), 409, "gate_not_waiting"),
        ] {
            let (status, body) = post_json(url.clone(), sent).await;
            assert_eq!(status, expected, "{body}");
            assert_eq!(body["code"], code);
            assert_eq!(body["waiting_gates"], waiting);
            let error = body["error"].as_str().unwrap();
            assert!(error.contains("step ID g2"), "{error}");
        }

        let g2: (String, Option<String>) = server
            .conn()
            .query_row(
                "SELECT status, gate_approved_by FROM workflow_run_steps WHERE id = 'g2'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(g2, ("waiting".to_string(), None));
    }
}

// ── The milestone queue ──────────────────────────────────────────────

fn utc(time: &str) -> chrono::DateTime<chrono::Utc> {
    time.parse().unwrap()
}

/// Conductor's fields of each item in the `GET /api/queue` body `queue`.
fn details(queue: &Value) -> Vec<&Value> {
    let items = queue["items"].as_array().unwrap();
    items.iter().map(|item| &item["detail"]).collect()
}

/// Queue new tickets `numbers` of `r1` against `main`, in that order; returns the item ids.
fn queue_tickets(conn: &Connection, numbers: &[&str]) -> Vec<String> {
    let repo = queue::find_repo(conn, &Config::default(), "test-repo").unwrap();
    let syncer = TicketSyncer::new(conn);
    let tickets: Vec<_> = numbers
        .iter()
        .map(|n| {
            let input = conductor_core::test_helpers::make_ticket(n, &format!("ticket {n}"));
            syncer.upsert_tickets(&repo.id, &[input]).unwrap();
            syncer.get_by_source_id(&repo.id, n).unwrap()
        })
        .collect();
    let report = queue::add_items(conn, &repo, &tickets, "main", "ticket-to-pr").unwrap();
    report.added.into_iter().map(|i| i.id).collect()
}

#[tokio::test]
async fn contract_queue_empty_without_a_runner() {
    let server = TestServer::spawn(|_| {}).await;
    let (status, body) = get_json(format!("{}/api/queue", server.base)).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["items"], json!([]));
    assert!(body["runner"].is_null(), "no runner ever started: {body}");
    assert_eq!(body["busy"], false);
    assert!(body["pause"].is_null());
    assert_eq!(body["runner_status"]["running"], false);
    assert!(body["runner_status"]["pid"].is_null());
    assert!(body["runner_status"]["pause"].is_null());
    assert_eq!(body["in_flight"], false);
}

#[tokio::test]
async fn contract_queue_report_is_cores() {
    let server = TestServer::spawn(|conn| {
        conductor_core::test_helpers::insert_test_repo(conn, "r1", "alpha", "/tmp/queue-report");
        let queued = utc("2026-01-10T10:00:00Z");
        queue::insert_merged_ticket(conn, "r1", "7", "release/1.2.0", queued);
    })
    .await;
    let url = |query: &str| format!("{}/api/queue/milestone-report?{query}", server.base);

    let (status, body) = get_json(url("milestone=1.2.0&repo=alpha")).await;
    assert_eq!(status, 200, "{body}");
    // The old path gives the same answer (#4004).
    let old = format!(
        "{}/api/queue/report?milestone=1.2.0&repo=alpha",
        server.base
    );
    assert_eq!(get_json(old).await, (200, body.clone()));
    // It is merged, so the time of the call changes nothing: the route reads the real clock, and
    // core's answer at a fixed time is the same.
    let (config, now) = (Config::default(), conductor_core::test_helpers::t0());
    let core = queue::milestone_report(&server.conn(), &config, "alpha", "1.2.0", now).unwrap();
    assert_eq!(body, serde_json::to_value(core.unwrap()).unwrap());
    assert_eq!(body["chain"], json!(["7"]));

    for (query, names) in [
        ("milestone=9.9.9&repo=alpha", "release/9.9.9"),
        ("milestone=1.2.0&repo=nope", "nope"),
    ] {
        let (status, body) = get_json(url(query)).await;
        assert_eq!(status, 404, "{query}: {body}");
        assert!(body["error"].as_str().unwrap().contains(names), "{body}");
    }
    let missing = reqwest::get(url("repo=alpha")).await.unwrap();
    assert_eq!(missing.status(), 400);
}

#[tokio::test]
async fn contract_queue_trends_is_cores() {
    let server = TestServer::spawn(|conn| {
        conductor_core::test_helpers::insert_test_repo(conn, "r1", "alpha", "/tmp/queue-trends");
        conductor_core::test_helpers::insert_test_repo(conn, "r2", "beta", "/tmp/queue-trends-b");
        let queued = utc("2026-01-10T10:00:00Z");
        queue::insert_merged_ticket(conn, "r1", "7", "release/1.2.0", queued);
        queue::insert_merged_ticket(
            conn,
            "r1",
            "8",
            "release/1.3.0",
            utc("2026-01-11T10:00:00Z"),
        );
        queue::insert_merged_ticket(conn, "r2", "9", "release/2.0.0", queued);
    })
    .await;
    let url = |query: &str| format!("{}/api/queue/trends?{query}", server.base);

    let (status, body) = get_json(url("repo=alpha")).await;
    assert_eq!(status, 200, "{body}");
    // Its milestones are merged, so the time of the call changes nothing.
    let (config, now) = (Config::default(), conductor_core::test_helpers::t0());
    let core = queue::queue_trends(&server.conn(), &config, Some("alpha"), 6, now).unwrap();
    assert_eq!(body, serde_json::to_value(core).unwrap());
    let milestones: Vec<&str> = body["repos"][0]["milestones"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["milestone"].as_str().unwrap())
        .collect();
    assert_eq!(milestones, ["1.3.0", "1.2.0"], "newest last merge first");
    assert_eq!(body["repos"][0]["milestones"][0]["chain"], json!(["8"]));

    let (status, body) = get_json(url("repo=alpha&limit=1")).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["repos"][0]["milestones"].as_array().unwrap().len(), 1);

    let (status, body) = get_json(format!("{}/api/queue/trends", server.base)).await;
    assert_eq!(status, 200, "{body}");
    let repos: Vec<&str> = body["repos"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["repo"].as_str().unwrap())
        .collect();
    assert_eq!(repos, ["alpha", "beta"]);

    let (status, body) = get_json(url("repo=nope")).await;
    assert_eq!(status, 404, "{body}");
    assert!(body["error"].as_str().unwrap().contains("nope"), "{body}");
    for query in ["limit=51", "limit=0"] {
        let (status, body) = get_json(url(query)).await;
        assert_eq!(status, 400, "{query}: {body}");
        assert!(body["error"].as_str().unwrap().contains("limit"), "{body}");
    }
    for query in ["limit=many", "other=1"] {
        let response = reqwest::get(url(query)).await.unwrap();
        assert_eq!(response.status(), 400, "{query}");
    }
}

// ── Tickets filed and closed per week (#4632) ───────────────────────

/// `days` days before now, as the sync stores a GitHub date.
fn days_ago(days: i64) -> String {
    (chrono::Utc::now() - chrono::Duration::days(days))
        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

/// The closed issues of `repo_id` were read: counting starts 26 weeks ago, and the last read was
/// an hour ago.
fn seed_closed_read(conn: &Connection, repo_id: &str) {
    let now = chrono::Utc::now();
    let at =
        |t: chrono::DateTime<chrono::Utc>| t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    conn.execute(
        "INSERT INTO ticket_closed_reads (repo_id, counting_from, read_at) VALUES (?1, ?2, ?3)",
        rusqlite::params![
            repo_id,
            at(now - chrono::Duration::weeks(26)),
            at(now - chrono::Duration::hours(1))
        ],
    )
    .unwrap();
}

/// A GitHub ticket `number` of `repo_id` as the sync stores it.
fn seed_flow_ticket(
    conn: &Connection,
    repo_id: &str,
    number: &str,
    labels: &str,
    filed_at: Option<&str>,
    closed: Option<(&str, &str)>,
) {
    conn.execute(
        "INSERT INTO tickets (id, repo_id, source_type, source_id, title, state, labels, synced_at,
                              filed_at, closed_at, closed_as)
         VALUES (?1, ?2, 'github', ?3, 'title', ?4, ?5, ?6, ?7, ?8, ?9)",
        rusqlite::params![
            conductor_core::new_id(),
            repo_id,
            number,
            if closed.is_some() { "closed" } else { "open" },
            labels,
            days_ago(0),
            filed_at,
            closed.map(|(at, _)| at),
            closed.map(|(_, how)| how),
        ],
    )
    .unwrap();
}

fn flow_sum(weeks: &Value, field: &str) -> u64 {
    weeks
        .as_array()
        .unwrap()
        .iter()
        .map(|w| {
            ["bug", "feature", "upkeep", "none"]
                .iter()
                .map(|k| w[field][k].as_u64().unwrap())
                .sum::<u64>()
        })
        .sum()
}

#[tokio::test]
async fn route_ticket_flow_gives_each_repos_open_pace_and_weeks() {
    let server = TestServer::spawn(|conn| {
        conductor_core::test_helpers::insert_test_repo(conn, "r1", "alpha", "/tmp/flow-a");
        seed_closed_read(conn, "r1");
        let filed = days_ago(4);
        seed_flow_ticket(conn, "r1", "1", r#"["bug"]"#, Some(filed.as_str()), None);
        seed_flow_ticket(
            conn,
            "r1",
            "2",
            r#"["enhancement"]"#,
            Some(filed.as_str()),
            None,
        );
        seed_flow_ticket(conn, "r1", "3", "[]", None, None);
        let done = days_ago(3);
        seed_flow_ticket(
            conn,
            "r1",
            "4",
            r#"["enhancement"]"#,
            None,
            Some((done.as_str(), "done")),
        );
        let dropped = days_ago(5);
        seed_flow_ticket(
            conn,
            "r1",
            "5",
            r#"["bug"]"#,
            None,
            Some((dropped.as_str(), "not_planned")),
        );
    })
    .await;
    let url = |query: &str| format!("{}/api/tickets/flow?{query}", server.base);

    let (status, body) = get_json(url("repo=alpha")).await;
    assert_eq!(status, 200, "{body}");
    let repo = &body["repos"][0];
    assert_eq!(body["repos"].as_array().unwrap().len(), 1);
    assert_eq!(repo["repo"], "alpha");
    let synced_at = repo["synced_at"].as_str().expect("synced_at is a time");
    assert!(
        chrono::DateTime::parse_from_rfc3339(synced_at).is_ok(),
        "{synced_at}"
    );
    assert_eq!(
        repo["open"],
        json!({ "bug": 1, "feature": 1, "upkeep": 0, "none": 1 })
    );
    // 2 filed and 2 closed in the last 14 whole days; 3 open / (2 / 14) = 21 days.
    assert_eq!(
        repo["pace"],
        json!({ "days": 14, "filed_per_day": 0.1, "closed_per_day": 0.1, "days_left": 21.0 })
    );
    let weeks = &repo["weeks"];
    assert_eq!(
        weeks.as_array().unwrap().len(),
        9,
        "the week still going and 8 more"
    );
    for w in weeks.as_array().unwrap() {
        for field in ["starts_at", "ends_at"] {
            let at = w[field].as_str().unwrap();
            assert!(chrono::DateTime::parse_from_rfc3339(at).is_ok(), "{at}");
        }
    }
    let ends = chrono::DateTime::parse_from_rfc3339(weeks[0]["ends_at"].as_str().unwrap()).unwrap();
    assert!(ends > chrono::Utc::now(), "the first week is still going");
    assert_eq!(weeks[1]["ends_at"], weeks[0]["starts_at"]);
    assert_eq!(flow_sum(weeks, "filed"), 2);
    assert_eq!(flow_sum(weeks, "done"), 1);
    assert_eq!(flow_sum(weeks, "not_planned"), 1);

    let (status, body) = get_json(url("repo=alpha&weeks=1")).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["repos"][0]["weeks"].as_array().unwrap().len(), 2);
    let (status, body) = get_json(url("repo=alpha&weeks=52")).await;
    assert_eq!(status, 200, "{body}");
    // Counting started 26 weeks ago, so the weeks before it are left out.
    let n = body["repos"][0]["weeks"].as_array().unwrap().len();
    assert!((26..=27).contains(&n), "{n}");
}

#[tokio::test]
async fn route_ticket_flow_days_left_is_null_when_nothing_was_closed() {
    let server = TestServer::spawn(|conn| {
        conductor_core::test_helpers::insert_test_repo(conn, "r1", "alpha", "/tmp/flow-b");
        seed_closed_read(conn, "r1");
        let filed = days_ago(2);
        seed_flow_ticket(conn, "r1", "1", "[]", Some(filed.as_str()), None);
    })
    .await;
    let (status, body) = get_json(format!("{}/api/tickets/flow?repo=alpha", server.base)).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        body["repos"][0]["pace"],
        json!({ "days": 14, "filed_per_day": 0.1, "closed_per_day": 0.0, "days_left": null })
    );
}

#[tokio::test]
async fn route_ticket_flow_of_a_repo_never_read_is_null_and_has_no_weeks() {
    let server = TestServer::spawn(|conn| {
        conductor_core::test_helpers::insert_test_repo(conn, "r1", "alpha", "/tmp/flow-c");
        conductor_core::test_helpers::insert_test_repo(conn, "r2", "beta", "/tmp/flow-d");
        seed_closed_read(conn, "r2");
        // Only Jira tickets: never read.
        conn.execute(
            "INSERT INTO tickets (id, repo_id, source_type, source_id, title, state, synced_at)
             VALUES ('j1', 'r1', 'jira', 'PROJ-1', 'title', 'open', '2026-01-01T00:00:00Z')",
            [],
        )
        .unwrap();
    })
    .await;
    let (status, body) = get_json(format!("{}/api/tickets/flow", server.base)).await;
    assert_eq!(status, 200, "{body}");
    let repos = body["repos"].as_array().unwrap();
    assert_eq!(repos.len(), 2, "every repo, by slug");
    assert_eq!(
        repos[0],
        json!({ "repo": "alpha", "synced_at": null, "open": null, "pace": null, "weeks": [] })
    );
    assert_eq!(repos[1]["repo"], "beta");
    assert!(repos[1]["synced_at"].is_string());
}

#[tokio::test]
async fn route_ticket_flow_refuses_an_unknown_repo_and_weeks_out_of_range() {
    let server = TestServer::spawn(|conn| {
        conductor_core::test_helpers::insert_test_repo(conn, "r1", "alpha", "/tmp/flow-e");
    })
    .await;
    let url = |query: &str| format!("{}/api/tickets/flow?{query}", server.base);
    let (status, body) = get_json(url("repo=nope")).await;
    assert_eq!(status, 404, "{body}");
    assert_eq!(
        body,
        json!({ "code": "not_found", "message": "repo not found: nope", "ids": [],
                "error": "repo not found: nope" })
    );
    let (status, body) = get_json(url("weeks=60")).await;
    assert_eq!(status, 400, "{body}");
    assert_eq!(
        body,
        json!({ "code": "invalid_request",
                "message": "invalid input: weeks must be from 1 to 52, not 60", "ids": [],
                "error": "invalid input: weeks must be from 1 to 52, not 60" })
    );
    let (status, body) = get_json(url("weeks=0")).await;
    assert_eq!(status, 400, "{body}");
    for query in ["weeks=many", "other=1"] {
        let response = reqwest::get(url(query)).await.unwrap();
        assert_eq!(response.status(), 400, "{query}");
    }
}

#[tokio::test]
async fn route_queue_trends_gives_each_ticket_its_kind() {
    let server = TestServer::spawn(|conn| {
        conductor_core::test_helpers::insert_test_repo(conn, "r1", "alpha", "/tmp/trends-kind");
        let queued = utc("2026-01-10T10:00:00Z");
        queue::insert_merged_ticket(conn, "r1", "7", "release/1.2.0", queued);
        queue::insert_merged_ticket(conn, "r1", "8", "release/1.2.0", queued);
        conn.execute(
            "UPDATE tickets SET labels = '[\"bug\",\"enhancement\"]' WHERE source_id = '7'",
            [],
        )
        .unwrap();
    })
    .await;
    let (status, body) = get_json(format!("{}/api/queue/trends?repo=alpha", server.base)).await;
    assert_eq!(status, 200, "{body}");
    let tickets = body["repos"][0]["milestones"][0]["tickets"]
        .as_array()
        .unwrap();
    let kinds: Vec<(&str, &Value)> = tickets
        .iter()
        .map(|t| (t["ticket"].as_str().unwrap(), &t["kind"]))
        .collect();
    assert_eq!(kinds, vec![("7", &json!("bug")), ("8", &Value::Null)]);
}

#[tokio::test]
async fn contract_queue_recap_is_cores() {
    let server = TestServer::spawn(|conn| {
        conductor_core::test_helpers::insert_test_repo(conn, "r1", "alpha", "/tmp/queue-recap");
        let queued = utc("2026-01-10T10:00:00Z");
        queue::insert_merged_ticket(conn, "r1", "7", "release/1.2.0", queued);
    })
    .await;
    let url = |query: &str| format!("{}/api/queue/recap?{query}", server.base);

    // A fixed window, so the route's clock and the test's agree on everything but `until`.
    let since = "2026-01-01T00:00:00Z";
    let (status, mut body) = get_json(url(&format!("since={since}&repo=alpha"))).await;
    assert_eq!(status, 200, "{body}");
    let until = body["until"].as_str().unwrap().to_string();
    let now = chrono::DateTime::parse_from_rfc3339(&until)
        .unwrap()
        .to_utc();
    let config = Config::default();
    let core = queue::queue_recap(&server.conn(), &config, utc(since), Some("alpha"), now);
    let mut core = serde_json::to_value(core.unwrap()).unwrap();
    // The runs' time ends at `until`, which is the same in both, so only rounding may differ.
    for value in [&mut body, &mut core] {
        value["totals"]["run_ms"].take();
    }
    assert_eq!(body, core);
    assert_eq!(body["merged"][0]["ticket"], "7", "{body}");

    let (status, body) = get_json(url("since=12h")).await;
    assert_eq!(status, 200, "{body}");
    for (query, status) in [
        ("since=soon", 400),
        ("since=2999-01-01T00:00:00Z", 400),
        ("repo=nope", 404),
        ("other=1", 400),
    ] {
        let response = reqwest::get(url(query)).await.unwrap();
        assert_eq!(response.status(), status, "{query}");
    }
}

#[tokio::test]
async fn contract_queue_shows_a_stopped_runners_hold() {
    let server = TestServer::spawn(|conn| {
        queue::seed_usage_hold(conn, utc("2026-01-01T05:00:00Z"), "the window is full");
    })
    .await;
    let (status, body) = get_json(format!("{}/api/queue", server.base)).await;
    assert_eq!(status, 200, "{body}");
    let runner = &body["runner_status"];
    assert_eq!(runner["running"], false);
    assert_eq!(runner["admission_hold_until"], "2026-01-01T05:00:00+00:00");
    assert_eq!(runner["admission_message"], "the window is full");
}

#[tokio::test]
async fn contract_queue_lists_unfinished_items() {
    let server = TestServer::spawn(|conn| {
        let run_id = seed_check_run(conn, "running");
        // #1 merged, #2 parked, #3 running, #4 waits on #2.
        let ids = queue_tickets(conn, &["1", "2", "3", "4"]);
        let ticket_id = |item: &str| queue::get_item(conn, item).unwrap().ticket_id;
        conductor_core::test_helpers::insert_blocks_edge(
            conn,
            &ticket_id(&ids[1]),
            &ticket_id(&ids[3]),
        );
        queue::set_state(conn, &ids[0], QueueState::Merged, None).unwrap();
        queue::set_state(conn, &ids[1], QueueState::Parked, Some("failed at verify")).unwrap();
        queue::set_state(conn, &ids[2], QueueState::Running, None).unwrap();
        queue::set_run(conn, &ids[2], &run_id).unwrap();
    })
    .await;
    let (status, body) = get_json(format!("{}/api/queue", server.base)).await;
    assert_eq!(status, 200, "{body}");

    let items = details(&body);
    let shown: Vec<Value> = items
        .iter()
        .map(|i| json!([i["ticket"], i["state"], i["position"], i["parked_reason"]]))
        .collect();
    assert_eq!(
        shown,
        [
            json!(["2", "parked", 1, "failed at verify"]),
            json!(["3", "running", 2, null]),
            json!(["4", "pending", 3, null]),
        ]
    );
    assert!(items[0]["workflow_run_id"].is_null());
    assert!(items[1]["workflow_run_id"].is_string());
    assert_eq!(items[0]["waiting_on"], json!([]));
    let waiting_on = items[2]["waiting_on"].as_array().unwrap();
    assert_eq!(waiting_on.len(), 1);
    assert_eq!(waiting_on[0]["ticket"], "2");
    assert_eq!(waiting_on[0]["reason"], "not_merged");
    // Only the failed #2 needs a person; #3 runs and #4 waits behind #2.
    let needs: Vec<&Value> = items.iter().map(|i| &i["needs_person"]).collect();
    assert_eq!(needs, [&json!(true), &json!(false), &json!(false)]);
    // The failed #2's request is there beside `needs_person`; the others have none.
    assert_eq!(items[0]["person_request"]["kind"], "failed", "{}", items[0]);
    assert_eq!(items[0]["person_request"]["who"], "person", "{}", items[0]);
    assert_eq!(
        items[0]["person_request"]["subject"],
        json!({"type": "queue_item", "id": items[0]["id"]})
    );
    assert!(items[1]["person_request"].is_null(), "{}", items[1]);
    assert!(items[2]["person_request"].is_null(), "{}", items[2]);
    // No item waits for another to merge or is being fixed (#3877): both keys are there, null.
    for item in &items {
        assert!(item["waiting_after"].is_null(), "{item}");
        assert!(item["being_fixed"].is_null(), "{item}");
    }

    // The same values as `conductor queue status --json` gives for these entries.
    let (conn, config) = (server.conn(), Config::default());
    let entries = queue::snapshot(&conn, &config).unwrap();
    let runner = queue::runner::runner_status(&conn).unwrap();
    let status = queue::status_json(&entries, &runner);
    assert_eq!(json!(items), status["items"]);
    assert_eq!(body["runner_status"], status["runner"]);
    assert_eq!(body["in_flight"], status["in_flight"]);
}

#[tokio::test]
async fn contract_needs_you_is_empty_with_nothing_to_answer() {
    let server = TestServer::spawn(|_| {}).await;
    let (status, body) = get_json(format!("{}/api/needs-you", server.base)).await;
    assert_eq!((status, body), (200, json!({"requests": []})));
}

/// Advance the idle spell of the server's database at `ago` seconds before now, as the server's
/// db-event loop (or the TUI) does.
fn observe_idle(server: &TestServer, ago: i64) -> conductor_core::idle::SpellChange {
    let at = chrono::Utc::now() - chrono::Duration::seconds(ago);
    conductor_core::idle::observe_with(&server.conn(), &Config::default(), at, &|_| false).unwrap()
}

/// `GET /api/idle` says not idle while a run started by hand runs, though nothing else is queued.
#[tokio::test]
async fn idle_is_not_reported_while_a_run_runs() {
    let server = TestServer::spawn(|conn| {
        conductor_core::test_helpers::insert_test_wf_run(conn, "r", "my-flow", "running", None);
    })
    .await;
    observe_idle(&server, 600);
    observe_idle(&server, 0);
    let (status, body) = get_json(format!("{}/api/idle", server.base)).await;
    assert_eq!((status, body), (200, json!({"idle": false})));
}

/// `GET /api/idle` says not idle before `idle_after_secs` (180 by default) has passed.
#[tokio::test]
async fn idle_is_not_reported_before_idle_after() {
    let server = TestServer::spawn(|_| {}).await;
    observe_idle(&server, 179);
    observe_idle(&server, 0);
    let (status, body) = get_json(format!("{}/api/idle", server.base)).await;
    assert_eq!((status, body), (200, json!({"idle": false})));
}

/// In a spell, `GET /api/idle` gives its `since`, reason and text, the same over later polls and
/// after another process (a restarted server) polls it.
#[tokio::test]
async fn idle_gives_the_spell_with_its_since_and_text() {
    let server = TestServer::spawn(|_| {}).await;
    observe_idle(&server, 200);
    let conductor_core::idle::SpellChange::Opened { since, .. } = observe_idle(&server, 0) else {
        panic!("the spell opens after idle_after");
    };
    let (status, body) = get_json(format!("{}/api/idle", server.base)).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        body,
        json!({
            "idle": true,
            "since": since.clone(),
            "reason": "nothing_to_do",
            "title": "Idle \u{b7} nothing to do",
            "body": "The queue is empty and nothing is running.",
            "url": "",
            "details": {},
        })
    );
    // A restarted server's first poll, on its own connection: the same spell.
    observe_idle(&server, 0);
    let (_, again) = get_json(format!("{}/api/idle", server.base)).await;
    assert_eq!(again["since"], json!(since));

    // Work starts: not idle.
    conductor_core::test_helpers::insert_test_wf_run(
        &server.conn(),
        "r",
        "my-flow",
        "running",
        None,
    );
    let (_, busy) = get_json(format!("{}/api/idle", server.base)).await;
    assert_eq!(busy, json!({"idle": false}));
}

/// A ticket found ready but edited during its check settles until the runner checks it again
/// (#4220): it needs no person, so it has no request and isn't in `GET /api/needs-you`.
#[tokio::test]
async fn a_settling_item_needs_no_person() {
    let until = "2099-01-01T00:00:00+00:00";
    let server = TestServer::spawn(|conn| {
        seed_repo_and_worktree(conn);
        let held = queue_tickets(conn, &["3"]);
        conductor_core::test_helpers::queue_fixture::mark_settling(conn, &held[0], until);
    })
    .await;
    let (status, body) = get_json(format!("{}/api/queue", server.base)).await;
    assert_eq!(status, 200, "{body}");
    let item = &body["items"][0]["detail"];
    assert_eq!(item["state"], "parked", "{item}");
    assert_eq!(item["check"]["state"], "held", "{item}");
    assert_eq!(item["check"]["settling_until"], until, "{item}");
    assert_eq!(item["needs_person"], false, "{item}");
    assert!(item["person_request"].is_null(), "{item}");

    let (status, body) = get_json(format!("{}/api/needs-you", server.base)).await;
    assert_eq!((status, body), (200, json!({"requests": []})));
}

/// `GET /api/needs-you` lists the person requests `collect_waits()` gives, oldest first: a gate
/// on a hand-started run, a failed queue item, a ticket held as not ready and an agent
/// question. The item waiting behind the failed one waits on a resource and isn't listed.
#[tokio::test]
async fn contract_needs_you_lists_what_collect_waits_lists() {
    let server = TestServer::spawn(|conn| {
        seed_failed_item(conn);

        // A hand-started run on w1 (no ticket), waiting at a person gate.
        conn.execute(
            "INSERT INTO workflow_runs \
             (id, workflow_name, parent_run_id, status, dry_run, trigger, started_at, \
              worktree_id, repo_id, inputs) \
             SELECT 'gate-run', 'check-wf', parent_run_id, 'waiting', 0, 'manual', \
                    '2026-01-01T00:00:00Z', 'w1', 'r1', '{\"pr_number\": \"77\"}' \
             FROM workflow_runs LIMIT 1",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO workflow_run_steps \
             (id, workflow_run_id, step_name, role, position, status, started_at, gate_type) \
             VALUES ('g1', 'gate-run', 'human_review', 'gate', 1, 'waiting', \
                     '2026-01-01T00:00:01Z', 'human_review')",
            [],
        )
        .unwrap();

        // Ticket 3, held by its check as not ready.
        let held = queue_tickets(conn, &["3"]);
        queue::edit_item_at(conn, &held[0], utc("2026-01-02T00:00:00Z"), |item| {
            item.state = QueueState::Parked;
            item.parked_from = Some(queue::ParkedFrom::Run);
            item.parked_reason = Some("not ready".to_string());
            item.check = Some(conductor_core::test_helpers::queue_fixture::check(
                queue::CheckState::Held,
            ));
        })
        .unwrap();

        // An agent outside a workflow asks a question.
        let agent = AgentManager::new(conn)
            .create_run(Some("w1"), "ask", None)
            .unwrap();
        let feedback = AgentManager::new(conn)
            .request_feedback(&agent.id, "Which base?", None)
            .unwrap();
        conn.execute(
            "UPDATE feedback_requests SET created_at = '2026-01-03T00:00:00Z' WHERE id = ?1",
            [&feedback.id],
        )
        .unwrap();
    })
    .await;
    let (status, body) = get_json(format!("{}/api/needs-you", server.base)).await;
    assert_eq!(status, 200, "{body}");
    let entries = body["requests"].as_array().unwrap();

    // The same requests, in the same order, as the wait model gives.
    let conn = server.conn();
    let config = Config::default();
    let item_source = queue::QueueItemSource::new(&config);
    let waits = collect_waits(&conn, &[&GateSource, &item_source, &AgentQuestionSource]).unwrap();
    assert!(
        waits.iter().any(|(_, w)| matches!(w, Wait::Resource(_))),
        "{waits:?}"
    );
    let people: Vec<Value> = waits
        .into_iter()
        .filter_map(|(_, w)| match w {
            Wait::Person(r) => Some(serde_json::to_value(r).unwrap()),
            Wait::Resource(_) => None,
        })
        .collect();
    let requests: Vec<Value> = entries.iter().map(|e| e["request"].clone()).collect();
    assert_eq!(requests, people);
    let kinds: Vec<&Value> = requests.iter().map(|r| &r["kind"]).collect();
    assert_eq!(kinds, ["gate", "failed", "not_ready", "question"]);
    // Every request today is a person's.
    assert!(
        requests.iter().all(|r| r["who"] == "person"),
        "{requests:?}"
    );

    for entry in entries {
        assert_keys(entry, &[&["request", "about", "handling"]]);
        // Whether an agent handles it (#4473): with no watch mode, every request is the person's.
        assert_keys(
            &entry["handling"],
            &[&["in_agent_hands", "until", "left_by_agent", "reason"]],
        );
        assert_eq!(entry["handling"]["in_agent_hands"], false, "{entry}");
        assert_keys(
            &entry["about"],
            &[&[
                "repo",
                "ticket",
                "title",
                "url",
                "workflow",
                "run_id",
                "pr_number",
                "run_error",
            ]],
        );
    }
    let failed_run = queue::resolve_item(&conn, "test-repo#1")
        .unwrap()
        .workflow_run_id;
    let abouts: Vec<&Value> = entries.iter().map(|e| &e["about"]).collect();
    assert_eq!(
        abouts,
        [
            &json!({"repo": "test-repo", "ticket": null, "title": null, "url": null,
                    "workflow": "check-wf", "run_id": "gate-run", "pr_number": 77,
                    "run_error": null}),
            &json!({"repo": "test-repo", "ticket": "1", "title": "ticket 1", "url": null,
                    "workflow": "check-wf", "run_id": failed_run, "pr_number": null,
                    "run_error": null}),
            &json!({"repo": "test-repo", "ticket": "3", "title": "ticket 3", "url": null,
                    "workflow": "ticket-to-pr", "run_id": null, "pr_number": null,
                    "run_error": null}),
            &json!({"repo": "test-repo", "ticket": null, "title": null, "url": null,
                    "workflow": null, "run_id": null, "pr_number": null,
                    "run_error": null}),
        ]
    );
}

/// `GET /api/queue` and `GET /api/needs-you` name the child run that holds a gate, and its step
/// (#4002): for a queue item, and for a run outside the queue.
#[tokio::test]
async fn contract_waiting_gates_name_the_run_and_step_to_answer() {
    use conductor_core::test_helpers as th;
    let server = TestServer::spawn(|conn| {
        seed_repo_and_worktree(conn);
        th::seed_item_at_gate(conn, "r1", "1", th::GateIn::ChildRun);
        for id in ["outside", "outside-child"] {
            th::insert_test_wf_run(conn, id, "check-wf", "waiting", None);
        }
        conn.execute(
            "UPDATE workflow_runs SET parent_workflow_run_id = 'outside' \
             WHERE id = 'outside-child'",
            [],
        )
        .unwrap();
        let at = "2026-01-02T00:00:00Z";
        let (step, run) = ("outside-gate", "outside-child");
        th::insert_test_approval_gate(conn, step, run, 1, at, "waiting", None, None, None);
    })
    .await;
    let queued = json!({"run_id": "child-1", "step_id": "gate-1"});

    let (status, body) = get_json(format!("{}/api/queue", server.base)).await;
    assert_eq!(status, 200, "{body}");
    let item = &body["items"][0]["detail"];
    assert_eq!(item["workflow_run_id"], "run-1", "{item}");
    assert_eq!(item["waiting_gate"]["run_id"], "child-1", "{item}");
    assert_eq!(item["waiting_gate"]["step_id"], "gate-1", "{item}");
    assert_eq!(item["person_request"]["gate"], queued, "{item}");

    let (status, body) = get_json(format!("{}/api/needs-you", server.base)).await;
    assert_eq!(status, 200, "{body}");
    let requests = body["requests"].as_array().unwrap();
    let gates: Vec<_> = requests
        .iter()
        .map(|e| (&e["request"]["subject"]["type"], &e["request"]["gate"]))
        .collect();
    let outside = json!({"run_id": "outside-child", "step_id": "outside-gate"});
    assert_eq!(
        gates,
        [(&json!("queue_item"), &queued), (&json!("run"), &outside)]
    );
}

/// Ticket 1 failed at step `check` of its run on 2026-01-01, with ticket 2 waiting behind it;
/// returns the IDs of both items.
fn seed_failed_item(conn: &Connection) -> (String, String) {
    let run_id = seed_check_run(conn, "failed");
    seed_check_step(conn, &run_id, "failed");
    let ids = queue_tickets(conn, &["1", "2"]);
    let ticket_id = |item: &str| queue::get_item(conn, item).unwrap().ticket_id;
    conductor_core::test_helpers::insert_blocks_edge(
        conn,
        &ticket_id(&ids[0]),
        &ticket_id(&ids[1]),
    );
    queue::edit_item_at(conn, &ids[0], utc("2026-01-01T12:00:00Z"), |item| {
        item.state = QueueState::Parked;
        item.parked_reason = Some("failed at check: boom".to_string());
        item.parked_from = Some(queue::ParkedFrom::Run);
        item.workflow_run_id = Some(run_id.clone());
        item.worktree_id = Some("w1".to_string());
    })
    .unwrap();
    queue::parking::reconcile_parked(conn).unwrap();
    (ids[0].clone(), ids[1].clone())
}

/// Move the item of [`seed_failed_item`] to the merge lane.
fn fail_in_the_merge(conn: &Connection, item_id: &str) {
    queue::edit_item(conn, item_id, |item| {
        item.parked_from = Some(queue::ParkedFrom::Merge);
    })
    .unwrap();
}

/// What a retry changes in a row, without the IDs and times that differ between databases.
fn retried_row(conn: &Connection, item_id: &str) -> Value {
    let item = queue::get_item(conn, item_id).unwrap();
    json!([
        item.state,
        item.workflow_run_id.is_some(),
        item.worktree_id,
        item.merge_run_id,
        item.resume_from_step,
        item.parked_reason,
        item.parked_from,
        item.parked_on,
        item.sign_off,
    ])
}

/// The whole row, to prove that a refusal changed nothing.
fn whole_row(conn: &Connection, item_id: &str) -> String {
    format!("{:?}", queue::get_item(conn, item_id).unwrap())
}

/// POST `body` as it is to the retry route of `item_id`.
async fn post_retry(base: &str, item_id: &str, body: &str) -> (u16, Value) {
    let resp = reqwest::Client::new()
        .post(format!("{base}/api/queue/{item_id}/retry"))
        .header("content-type", "application/json")
        .body(body.to_string())
        .send()
        .await
        .unwrap();
    (resp.status().as_u16(), resp.json().await.unwrap())
}

#[tokio::test]
async fn contract_queue_says_what_a_retry_can_do() {
    let server = TestServer::spawn(|conn| {
        seed_failed_item(conn);
    })
    .await;
    let (status, body) = get_json(format!("{}/api/queue", server.base)).await;
    assert_eq!(status, 200, "{body}");
    let items = details(&body);
    let (failed, waiting) = (items[0], items[1]);
    assert_eq!(failed["state"], "parked", "the stored value stays");
    assert_eq!(
        failed["retry"]["options"],
        json!([
            {
                "action": "resume",
                "from_step": "check",
                "description": "Resumes the run from step check. Earlier finished steps are kept.",
                "option": {
                    "option": "resume_from",
                    "run_id": failed["workflow_run_id"],
                    "step": "check",
                },
            },
            {
                "action": "start_over",
                "from_step": null,
                "description": "Starts the ticket over with a new run in the same worktree.",
                "option": {"option": "run_phase_again"},
            },
        ])
    );
    assert_eq!(waiting["parked_from"], "dependency");
    assert_eq!(waiting["parked_reason"], "waiting on test-repo#1");
    assert!(waiting["retry"].is_null());
}

/// The run of the item a retry is asked for, in the bodies below.
const ITS_RUN: &str = "ITS_RUN";

/// Each request leaves the same row as `conductor queue retry` (`queue::retry_item`) does.
#[tokio::test]
async fn contract_queue_retry_does_what_the_cli_does() {
    let again = r#"{"option":{"option":"run_phase_again"}}"#;
    let resume = |step: &str| queue::RetryRequest::Resume(Some(step.to_string()));
    // (the item failed in the merge, body, the CLI's request)
    let cases = [
        (false, again, queue::RetryRequest::StartOver),
        (
            false,
            r#"{"option":{"option":"resume_from","run_id":"ITS_RUN","step":"check"}}"#,
            resume("check"),
        ),
        // The step it failed at.
        (
            false,
            r#"{"option":{"option":"resume_from","run_id":"ITS_RUN","step":null}}"#,
            resume("check"),
        ),
        // The recommended option, the first that the queue shows, is what
        // `conductor queue retry` without options does (#4450).
        (false, "{}", queue::RetryRequest::Default),
        (false, r#"{"option":null}"#, queue::RetryRequest::Default),
        (true, "{}", queue::RetryRequest::Default),
        (true, again, queue::RetryRequest::Default),
    ];
    for (in_merge, body, request) in cases {
        let case = format!("merge: {in_merge}, body: {body:?}");
        let seed = |conn: &Connection| {
            let (item, _) = seed_failed_item(conn);
            if in_merge {
                fail_in_the_merge(conn, &item);
            }
        };
        let server = TestServer::spawn(seed).await;
        let conn = server.conn();
        let items = queue::list_items(&conn).unwrap();
        let body = body.replace(ITS_RUN, items[0].workflow_run_id.as_deref().unwrap());
        let (status, reply) = post_retry(&server.base, &items[0].id, &body).await;
        assert_eq!(status, 200, "{case}: {reply}");
        assert_keys(&reply, &[&["item", "message", "runner_live"]]);
        assert_eq!(reply["runner_live"], false, "{case}");
        let url = format!("{}/api/queue/{}", server.base, items[0].id);
        assert_eq!(reply["item"], get_json(url).await.1, "{case}");

        let twin = TestServer::spawn(seed).await.conn();
        let twin_items = queue::list_items(&twin).unwrap();
        let done = queue::retry_item(
            &twin,
            "test-repo#1",
            &request,
            &queue::GhIssueCloser,
            queue::Actor::Person,
        )
        .unwrap();
        // No runner is running, which the message says as the CLI does.
        let message = done.message(false);
        let runner = "The queue runner isn't running";
        assert!(message.contains(runner), "{message}");
        assert_eq!(reply["message"], message, "{case}");
        for (ours, theirs) in items.iter().zip(&twin_items) {
            assert_eq!(
                retried_row(&conn, &ours.id),
                retried_row(&twin, &theirs.id),
                "{case}: {}",
                ours.label()
            );
        }
    }
}

/// A retry without an option of a failed run that can't be resumed is refused, as
/// `conductor queue retry` refuses it (#4450): with the reason and `--start-over`, and nothing
/// changes. The start over is asked for with its option.
#[tokio::test]
async fn contract_queue_retry_without_an_option_refuses_a_run_that_cannot_be_resumed() {
    let server = TestServer::spawn(|conn| {
        let (item, _) = seed_failed_item(conn);
        queue::edit_item(conn, &item, |item| item.workflow_run_id = None).unwrap();
    })
    .await;
    let conn = server.conn();
    let id = queue::list_items(&conn).unwrap()[0].id.clone();
    let cli = queue::retry_item(
        &conn,
        "test-repo#1",
        &queue::RetryRequest::Default,
        &queue::GhIssueCloser,
        queue::Actor::Person,
    )
    .unwrap_err()
    .to_string();
    for body in ["{}", r#"{"option":null}"#] {
        let before = whole_row(&conn, &id);
        let (status, reply) = post_retry(&server.base, &id, body).await;
        assert_eq!(status, 409, "{body:?}: {reply}");
        assert_eq!(
            reply["code"], "queue_retry_unavailable",
            "{body:?}: {reply}"
        );
        let message = reply["message"].as_str().unwrap();
        let start_over = "`conductor queue retry test-repo#1 --start-over`";
        assert!(message.contains(start_over), "{message}");
        assert!(cli.contains(message), "{cli}");
        assert_eq!(whole_row(&conn, &id), before, "{body:?}");
    }

    let start_over = r#"{"option":{"option":"run_phase_again"}}"#;
    let (status, reply) = post_retry(&server.base, &id, start_over).await;
    assert_eq!(status, 200, "{reply}");
    let item = queue::get_item(&conn, &id).unwrap();
    assert_eq!(item.state, QueueState::Pending);
}

/// `use-finished-run` (#4524) is refused for an item whose run failed, as
/// `conductor queue retry --use-finished-run` refuses it, and nothing changes.
#[tokio::test]
async fn contract_queue_use_finished_run_refuses_an_item_whose_run_failed() {
    let server = TestServer::spawn(|conn| {
        seed_failed_item(conn);
    })
    .await;
    let conn = server.conn();
    let id = queue::list_items(&conn).unwrap()[0].id.clone();
    let before = whole_row(&conn, &id);
    let what = format!("{id}/use-finished-run");
    let (status, reply) = send_to_queue(&server.base, reqwest::Method::POST, &what, "").await;
    assert_eq!(status, 409, "{reply}");
    assert_eq!(reply["code"], "queue_retry_unavailable", "{reply}");
    assert_eq!(whole_row(&conn, &id), before);
    let cli = queue::retry_item(
        &conn,
        "test-repo#1",
        &queue::RetryRequest::UseFinishedRun,
        &queue::GhIssueCloser,
        queue::Actor::Person,
    )
    .unwrap_err()
    .to_string();
    assert!(cli.contains("no finished run to take on"), "{cli}");
}

#[tokio::test]
async fn contract_two_queue_retries_at_once_take_effect_once() {
    let server = TestServer::spawn(|conn| {
        seed_failed_item(conn);
    })
    .await;
    let id = queue::list_items(&server.conn()).unwrap()[0].id.clone();
    let again = r#"{"option":{"option":"run_phase_again"}}"#;
    let (a, b) = tokio::join!(
        post_retry(&server.base, &id, again),
        post_retry(&server.base, &id, again)
    );
    let (done, refused) = if a.0 == 200 { (a, b) } else { (b, a) };
    assert_eq!(done.0, 200, "{}", done.1);
    assert_eq!(refused.0, 409, "{}", refused.1);
    let code = refused.1["code"].as_str().unwrap();
    assert!(
        ["changed_meanwhile", "item_not_parked"].contains(&code),
        "{code}"
    );
    let item = queue::get_item(&server.conn(), &id).unwrap();
    assert_eq!(item.state, QueueState::Pending);
}

#[tokio::test]
async fn contract_refused_queue_retry_has_a_code_and_changes_nothing() {
    let server = TestServer::spawn(|conn| {
        seed_failed_item(conn);
    })
    .await;
    let conn = server.conn();
    let items = queue::list_items(&conn).unwrap();
    let (failed, waiting) = (items[0].id.as_str(), items[1].id.as_str());
    let its_run = items[0].workflow_run_id.as_deref().unwrap();

    let refused = async |id: &str, body: &str, status: u16, code: &str| {
        let before = whole_row(&conn, id);
        let body = body.replace(ITS_RUN, its_run);
        let (got, reply) = post_retry(&server.base, id, &body).await;
        assert_eq!(got, status, "{body}: {reply}");
        assert_eq!(reply["code"], code, "{body}: {reply}");
        assert!(reply["message"].is_string(), "{reply}");
        assert_eq!(whole_row(&conn, id), before, "{body}");
    };

    refused(waiting, "{}", 409, "item_not_parked").await;
    for (body, code) in [
        (
            r#"{"option":{"option":"close_as_done"}}"#,
            "option_not_offered",
        ),
        // runkon's own way to go back to the first phase, which conductor doesn't offer.
        (
            r#"{"option":{"option":"start_over"}}"#,
            "option_not_offered",
        ),
        (
            r#"{"option":{"option":"resume_from","run_id":"another","step":"check"}}"#,
            "option_not_offered",
        ),
        (
            r#"{"option":{"option":"resume_from","run_id":"ITS_RUN","step":"nope"}}"#,
            "not_allowed",
        ),
    ] {
        refused(failed, body, 409, code).await;
    }
    for (body, status, code) in [
        ("", 400, "malformed_body"),
        ("{", 400, "malformed_body"),
        (r#"{"fromstep":"check"}"#, 422, "invalid_body"),
        (r#"{"option":{"option":"again"}}"#, 422, "invalid_body"),
        // The body of the route before #4148.
        (r#"{"action":"start_over"}"#, 422, "invalid_body"),
    ] {
        refused(failed, body, status, code).await;
    }

    queue::set_sign_off(&conn, failed, Some(queue::SignOff::Needed)).unwrap();
    refused(failed, "{}", 409, "option_not_offered").await;
    queue::set_sign_off(&conn, failed, None).unwrap();

    for state in QueueState::ALL {
        // The store has no `cancelled` item.
        if matches!(
            state,
            QueueState::Parked | QueueState::Failed | QueueState::Cancelled
        ) {
            continue;
        }
        queue::set_state(&conn, failed, state, None).unwrap();
        refused(failed, "{}", 409, "item_not_parked").await;
    }

    // The ID must be the item's own: a ticket number could be another repo's.
    let unknown = conductor_core::new_id();
    for (id, expected, code) in [
        ("nope", 422, "invalid_item_id"),
        ("1", 422, "invalid_item_id"),
        (unknown.as_str(), 404, "item_not_found"),
    ] {
        let (status, reply) = post_retry(&server.base, id, "{}").await;
        assert_eq!(status, expected, "{reply}");
        assert_eq!(reply["code"], code);
    }
}

/// The app over the database file `db`, with no token.
fn app_over(db: &Path, conn: Connection) -> axum::Router {
    let state = AppState::new(conn, Config::default(), db.to_path_buf(), 64);
    app_router()
        .merge(runkon_routes(
            db,
            &http_config(3000, &[]),
            &key_check(db, None),
        ))
        .with_state(state)
}

/// The status of `app`'s reply to a request with `body` from another machine.
async fn status_for_another_machine(
    app: &axum::Router,
    method: &str,
    path: &str,
    body: &Value,
) -> u16 {
    use axum::body::Body;
    use axum::extract::ConnectInfo;
    use axum::http::Request;
    use tower::ServiceExt;

    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header("host", "localhost:3000")
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let other_machine: SocketAddr = "192.168.1.100:0".parse().unwrap();
    request.extensions_mut().insert(ConnectInfo(other_machine));
    let response = app.clone().oneshot(request).await.unwrap();
    response.status().as_u16()
}

/// Like a gate answer, a retry from another machine is refused on a server without a key, with
/// the 401 `server_has_no_key`.
#[tokio::test]
async fn contract_queue_retry_from_another_machine_changes_nothing() {
    let tmp = TestDb::new();
    let conn = conductor_core::db::open_database(tmp.path()).unwrap();
    let (item, _) = seed_failed_item(&conn);
    let before = whole_row(&conn, &item);
    let app = checked_app_over(tmp.path(), conn);
    for path in [
        format!("/api/queue/{item}/retry"),
        format!("/api/queue/{item}/fix-from-note"),
        format!("/api/queue/{item}/close-as-fixed"),
        format!("/api/queue/{item}/use-finished-run"),
        format!("/api/queue/{item}/recheck"),
        "/api/workflows/runs/nope/gate/reject".to_string(),
    ] {
        let status = status_for_another_machine(&app, "POST", &path, &json!({})).await;
        assert_eq!(status, 401, "{path}");
    }
    let conn = conductor_core::db::open_database(tmp.path()).unwrap();
    assert_eq!(whole_row(&conn, &item), before);
}

/// Send `body` as it is to `/api/queue/<what>`.
async fn send_to_queue(
    base: &str,
    method: reqwest::Method,
    what: &str,
    body: &str,
) -> (u16, Value) {
    let resp = reqwest::Client::new()
        .request(method, format!("{base}/api/queue/{what}"))
        .header("content-type", "application/json")
        .body(body.to_string())
        .send()
        .await
        .unwrap();
    (resp.status().as_u16(), resp.json().await.unwrap())
}

/// Ask for a move with `body` as it is.
async fn post_move(base: &str, body: &str) -> (u16, Value) {
    send_to_queue(base, reqwest::Method::POST, "move", body).await
}

/// Seed the repo and queue tickets 1, 2 and 3; returns their item ids in that order.
fn seed_three_queued(conn: &Connection) -> Vec<String> {
    seed_repo_and_worktree(conn);
    queue_tickets(conn, &["1", "2", "3"])
}

/// The IDs of the queue's items, in queue order.
fn queued_ids(conn: &Connection) -> Vec<String> {
    let items = queue::list_items(conn).unwrap();
    items.into_iter().map(|i| i.id).collect()
}

/// The ticket numbers of the queue, in queue order.
fn queued_tickets(conn: &Connection) -> Vec<String> {
    queue::list_items(conn)
        .unwrap()
        .into_iter()
        .map(|i| i.ticket_source_id)
        .collect()
}

#[tokio::test]
async fn contract_queue_move_reorders_and_returns_the_order() {
    let server = TestServer::spawn(|conn| {
        seed_three_queued(conn);
    })
    .await;
    let conn = server.conn();
    let ids = queued_ids(&conn);
    let body = json!({"items": [ids[2]], "place": {"after": ids[0]}});
    let (status, body) = post_move(&server.base, &body.to_string()).await;
    assert_eq!(status, 200, "{body}");
    assert_keys(&body, &[&["order", "runner_live"]]);
    assert_eq!(body["order"], json!([ids[0], ids[2], ids[1]]));
    assert_eq!(body["runner_live"], false);
    assert_eq!(queued_tickets(&conn), ["1", "3", "2"]);
    let (_, again) = get_json(format!("{}/api/queue", server.base)).await;
    let again: Vec<&Value> = details(&again).into_iter().map(|i| &i["ticket"]).collect();
    assert_eq!(again, ["1", "3", "2"]);

    // Several go as one block, in the order given.
    let body = json!({"items": [ids[1], ids[2]], "place": {"before": ids[0]}});
    let (status, body) = post_move(&server.base, &body.to_string()).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["order"], json!([ids[1], ids[2], ids[0]]));
    assert_eq!(queued_tickets(&conn), ["2", "3", "1"]);
}

#[tokio::test]
async fn contract_queue_move_unknown_item_is_404() {
    let server = TestServer::spawn(|conn| {
        seed_three_queued(conn);
    })
    .await;
    let conn = server.conn();
    let anchor = &queued_ids(&conn)[0];
    let unknown = conductor_core::new_id();
    for (body, code) in [
        (
            json!({"items": [unknown], "place": {"after": anchor}}),
            "item_not_found",
        ),
        (
            json!({"items": [anchor], "place": {"after": unknown}}),
            "anchor_not_found",
        ),
    ] {
        let (status, reply) = post_move(&server.base, &body.to_string()).await;
        assert_eq!(status, 404, "{reply}");
        assert_eq!(reply["code"], code, "{reply}");
        assert_eq!(queued_tickets(&conn), ["1", "2", "3"]);
    }
}

/// Send each of `bodies` to the move route, which refuses it with the status and code beside it.
async fn assert_moves_refused(bodies: &[(Value, u16, &str)], server: &TestServer) {
    for (body, expected, code) in bodies {
        // A text is sent as it is.
        let text = match body {
            Value::String(text) => text.clone(),
            body => body.to_string(),
        };
        let (status, reply) = post_move(&server.base, &text).await;
        assert_eq!(status, *expected, "{text}: {reply}");
        assert_eq!(reply["code"], *code, "{text}: {reply}");
        assert_eq!(queued_tickets(&server.conn()), ["1", "2", "3"], "{text}");
    }
}

#[tokio::test]
async fn contract_queue_move_bad_body_is_refused() {
    let server = TestServer::spawn(|conn| {
        seed_three_queued(conn);
    })
    .await;
    let ids = queued_ids(&server.conn());
    let items = [&ids[2]];
    let bodies = [
        (json!(""), 400, "malformed_body"),
        (json!("{"), 400, "malformed_body"),
        (json!({}), 422, "invalid_body"),
        (json!({"items": items}), 422, "invalid_body"),
        (
            json!({"items": items, "place": "last", "typo": 1}),
            422,
            "invalid_body",
        ),
        (
            json!({"items": items, "place": {"after": "nope"}}),
            422,
            "invalid_body",
        ),
        (
            json!({"items": ["nope"], "place": "last"}),
            422,
            "invalid_item_id",
        ),
        (
            json!({"items": items, "place": {"after": ids[2]}}),
            422,
            "invalid_placement",
        ),
        (
            json!({"items": [], "place": "last"}),
            422,
            "invalid_placement",
        ),
    ];
    assert_moves_refused(&bodies, &server).await;
}

#[tokio::test]
async fn contract_queue_move_first_and_last() {
    let server = TestServer::spawn(|conn| {
        seed_three_queued(conn);
    })
    .await;
    let conn = server.conn();
    let ids = queued_ids(&conn);
    queue::set_state(&conn, &ids[0], queue::QueueState::Running, None).unwrap();

    // A started item keeps its place under `conductor queue move --first`, not under `first`.
    let first_waiting = json!({"before_unstarted": {"preparatory": ["check"]}});
    for (item, place, order) in [
        (&ids[2], first_waiting, ["1", "3", "2"]),
        (&ids[0], json!("last"), ["3", "2", "1"]),
        (&ids[0], json!("first"), ["1", "3", "2"]),
        (&ids[1], json!("first"), ["2", "1", "3"]),
    ] {
        let body = json!({"items": [item], "place": place});
        let (status, reply) = post_move(&server.base, &body.to_string()).await;
        assert_eq!(status, 200, "{body}: {reply}");
        assert_eq!(queued_tickets(&conn), order, "{body}");
    }
}

#[tokio::test]
async fn contract_queue_move_two_placements_is_refused() {
    let server = TestServer::spawn(|conn| {
        seed_three_queued(conn);
    })
    .await;
    let ids = queued_ids(&server.conn());
    // runkon-http reads a second key or element after a placement that took its value as a syntax error: a 400.
    let bodies = [
        (
            json!({"before": ids[0], "after": ids[1]}),
            400,
            "malformed_body",
        ),
        (json!({"first": true, "last": true}), 422, "invalid_body"),
        (
            json!({"first": true, "after": ids[0]}),
            400,
            "malformed_body",
        ),
        (json!(["first", "last"]), 400, "malformed_body"),
    ]
    .map(|(place, status, code)| {
        let body = json!({"items": [ids[2]], "place": place});
        (body, status, code)
    });
    assert_moves_refused(&bodies, &server).await;
}

/// Like a retry, a move from another machine is refused with the 401 `server_has_no_key`.
#[tokio::test]
async fn contract_queue_move_from_another_machine_changes_nothing() {
    let tmp = TestDb::new();
    let conn = conductor_core::db::open_database(tmp.path()).unwrap();
    let ids = seed_three_queued(&conn);
    let app = checked_app_over(tmp.path(), conn);
    let body = json!({"items": [ids[2]], "place": "first"});
    let status = status_for_another_machine(&app, "POST", "/api/queue/move", &body).await;
    assert_eq!(status, 401);
    let conn = conductor_core::db::open_database(tmp.path()).unwrap();
    assert_eq!(queued_tickets(&conn), ["1", "2", "3"]);
}

/// Pause the queue with `body` as it is.
async fn put_pause(base: &str, body: &str) -> (u16, Value) {
    send_to_queue(base, reqwest::Method::PUT, "pause", body).await
}

/// End the queue's pause.
async fn delete_pause(base: &str) -> (u16, Value) {
    send_to_queue(base, reqwest::Method::DELETE, "pause", "").await
}

#[tokio::test]
async fn contract_queue_shows_a_pause() {
    // The real clock, read once (#4448): the GET reads the pause at runkon-http's own
    // `Utc::now()`, so a fixed past `since` would show it as over. The pause lasts 30 days, and
    // its limit is checked against this same `since`, so no clock step changes the result.
    let since = chrono::Utc::now();
    let request = queue::PauseRequest {
        reason: Some("cutting 0.34.2".into()),
        for_: Some("30d".into()),
        let_merges_finish: true,
        ..Default::default()
    };
    let server = TestServer::spawn(|conn| {
        seed_three_queued(conn);
        queue::pause_queue(conn, &request, since).unwrap();
    })
    .await;
    let (status, body) = get_json(format!("{}/api/queue", server.base)).await;
    assert_eq!(status, 200, "{body}");
    let since = since.trunc_subsecs(6);
    let until = (since + chrono::Duration::days(30)).to_rfc3339();
    assert_eq!(
        body["runner_status"]["pause"],
        json!({
            "reason": "cutting 0.34.2",
            "since": since.to_rfc3339(),
            "until": until,
            "let_merges_finish": true,
            "except": [],
            "paused_runs": [],
        })
    );
    // runkon says it in its own words beside conductor's.
    assert_eq!(body["pause"]["reason"], "cutting 0.34.2");
    assert_eq!(body["items"][0]["wait"]["wait"], "paused", "{body}");
    let wait = &body["items"][0]["detail"]["wait"]["resource"];
    assert_eq!(wait["kind"], "queue_paused", "{body}");
    assert_eq!(wait["reason"], "cutting 0.34.2");
    assert_eq!(wait["until"], until.as_str());

    // A pause whose `until` has passed is over.
    let short = queue::PauseRequest {
        for_: Some("1h".into()),
        ..Default::default()
    };
    queue::pause_queue(&server.conn(), &short, utc("2026-01-01T00:00:00Z")).unwrap();
    let (_, body) = get_json(format!("{}/api/queue", server.base)).await;
    assert!(body["runner_status"]["pause"].is_null(), "{body}");
    assert!(body["pause"].is_null(), "{body}");
}

#[tokio::test]
async fn contract_queue_pause_and_resume_round_trip() {
    let server = TestServer::spawn(|conn| {
        seed_three_queued(conn);
    })
    .await;
    // runkon-http checks `until` against its own `Utc::now()` (#4448): two hours ahead, which no
    // slow test or clock step reaches.
    let until = chrono::Utc::now() + chrono::Duration::hours(2);
    let body = json!({"reason": "release", "until": until, "allow": "started_runs"});
    let (status, body) = put_pause(&server.base, &body.to_string()).await;
    assert_eq!(status, 200, "{body}");
    assert_keys(&body, &[&["pause", "runner_live"]]);
    assert_eq!(body["pause"]["reason"], "release", "{body}");
    assert_eq!(body["pause"]["allow"], "started_runs", "{body}");
    assert_eq!(body["runner_live"], false);
    let (_, shown) = get_json(format!("{}/api/queue", server.base)).await;
    let pause = &shown["runner_status"]["pause"];
    assert_eq!(pause["reason"], "release");
    assert_eq!(pause["let_merges_finish"], false);
    assert!(
        pause["since"].is_string() && pause["until"].is_string(),
        "{pause}"
    );
    assert_eq!(
        shown["items"][0]["detail"]["wait"]["resource"]["kind"],
        "queue_paused"
    );

    // Another one replaces the pause, its end too.
    let (status, body) = put_pause(&server.base, r#"{"reason":"later"}"#).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["pause"]["reason"], "later", "{body}");
    assert!(body["pause"]["until"].is_null(), "{body}");

    let (status, body) = delete_pause(&server.base).await;
    assert_eq!(status, 200, "{body}");
    assert_keys(&body, &[&["cleared", "resumed_runs", "runner_live"]]);
    assert_eq!(body["cleared"]["reason"], "later", "{body}");
    let (_, shown) = get_json(format!("{}/api/queue", server.base)).await;
    assert!(shown["runner_status"]["pause"].is_null(), "{shown}");
    assert_ne!(
        shown["items"][0]["detail"]["wait"]["resource"]["kind"],
        "queue_paused"
    );
    // Resuming a queue that isn't paused changes nothing.
    let (status, body) = delete_pause(&server.base).await;
    assert_eq!(status, 200, "{body}");
    assert!(body["cleared"].is_null(), "{body}");
}

#[tokio::test]
async fn contract_queue_pause_bad_body_is_refused() {
    let server = TestServer::spawn(|conn| {
        seed_three_queued(conn);
    })
    .await;
    // runkon-http checks `until` against its own `Utc::now()` (#4448): a day before it, and a day
    // past the 30-day limit, which no slow test or clock step reaches.
    let after = |days: i64| chrono::Utc::now() + chrono::Duration::days(days);
    let cases = [
        (json!({}), "invalid_body"),
        (json!({"reason": "r", "typo": 1}), "invalid_body"),
        (json!({"reason": "r", "until": "soon"}), "invalid_body"),
        (json!({"reason": "r", "allow": "yes"}), "invalid_body"),
        // The body of the route before #4148.
        (json!({"reason": "r", "for": "2h"}), "invalid_body"),
        (json!({"reason": "r", "until": after(-1)}), "invalid_pause"),
        (json!({"reason": "r", "until": after(31)}), "invalid_pause"),
        (json!({"reason": "x".repeat(201)}), "invalid_pause"),
    ];
    let mut cases: Vec<(String, u16, &str)> = cases
        .into_iter()
        .map(|(body, code)| (body.to_string(), 422, code))
        .collect();
    cases.push(("{".to_string(), 400, "malformed_body"));
    for (body, expected, code) in cases {
        let (status, reply) = put_pause(&server.base, &body).await;
        assert_eq!(status, expected, "{body}: {reply}");
        assert_eq!(reply["code"], code, "{body}: {reply}");
        let pause = queue::read_pause(&server.conn()).unwrap();
        assert!(pause.is_none(), "{body}");
    }
}

/// Like a move, a pause or resume from another machine is refused with the 401
/// `server_has_no_key`.
#[tokio::test]
async fn contract_queue_pause_from_another_machine_changes_nothing() {
    let tmp = TestDb::new();
    let conn = conductor_core::db::open_database(tmp.path()).unwrap();
    seed_three_queued(&conn);
    let held = queue::pause_queue(
        &conn,
        &queue::PauseRequest {
            reason: Some("held".into()),
            ..Default::default()
        },
        // A pause without an end, so the time it starts at changes nothing the routes read.
        conductor_core::test_helpers::t0(),
    )
    .unwrap();
    let app = checked_app_over(tmp.path(), conn);
    let other = json!({"reason": "other"});
    for (method, body) in [("PUT", other), ("DELETE", json!({}))] {
        let status = status_for_another_machine(&app, method, "/api/queue/pause", &body).await;
        assert_eq!(status, 401, "{method}");
    }
    let conn = conductor_core::db::open_database(tmp.path()).unwrap();
    assert_eq!(queue::read_pause(&conn).unwrap(), Some(held));
}

#[tokio::test]
async fn contract_queue_reports_in_flight() {
    let server = TestServer::spawn(|conn| {
        seed_three_queued(conn);
    })
    .await;
    let conn = server.conn();
    let (_, body) = get_json(format!("{}/api/queue", server.base)).await;
    assert_eq!(body["in_flight"], false, "only pending items");

    let first = queue::list_items(&conn).unwrap()[0].id.clone();
    queue::set_state(&conn, &first, QueueState::Running, None).unwrap();
    let (_, body) = get_json(format!("{}/api/queue", server.base)).await;
    assert_eq!(body["in_flight"], true, "a running item");

    // An approved item counts only while its merge can start.
    queue::set_state(&conn, &first, QueueState::Approved, None).unwrap();
    for (allow, in_flight) in [
        ("started_runs", false),
        ("started_runs_and_finish_phases", true),
    ] {
        let body = json!({"reason": "release", "allow": allow});
        let (status, body) = put_pause(&server.base, &body.to_string()).await;
        assert_eq!(status, 200, "{body}");
        let (_, body) = get_json(format!("{}/api/queue", server.base)).await;
        assert_eq!(body["in_flight"], in_flight, "{allow}: {body}");
    }
}

/// `PUT /api/queue/watch-mode` sets the watch mode, as a person, and `GET /api/queue` shows the
/// mode in force with its end (#3999).
#[tokio::test]
async fn contract_queue_watch_mode_is_set_and_shown() {
    let server = TestServer::spawn(|_| {}).await;
    let queue_url = format!("{}/api/queue", server.base);
    let (_, body) = get_json(queue_url.clone()).await;
    assert_eq!(body["watch_mode"]["mode"], "off", "{body}");
    assert!(body["watch_mode"]["until"].is_null(), "{body}");
    let put =
        |body: &'static str| send_to_queue(&server.base, reqwest::Method::PUT, "watch-mode", body);

    let (status, set) = put(r#"{"mode": "night", "for": "10h"}"#).await;
    assert_eq!(status, 200, "{set}");
    assert_eq!(set["mode"], "night");
    assert!(set["until"].is_string(), "{set}");
    assert_eq!(
        set["limits"]["fixes"],
        serde_json::json!({ "attempts": 1, "longest": "1h" })
    );
    assert_eq!(set["limits"]["answer_gates"].as_array().unwrap().len(), 4);
    let (_, body) = get_json(queue_url.clone()).await;
    assert_eq!(body["watch_mode"], set);

    let (status, refused) = put(r#"{"mode": "nap"}"#).await;
    assert_eq!(status, 400, "{refused}");
    assert!(
        refused["error"].as_str().unwrap().contains("`nap`"),
        "{refused}"
    );
    let (status, refused) = put(r#"{"mode": "day", "for": "soon"}"#).await;
    assert_eq!(status, 400, "{refused}");
    let (_, body) = get_json(queue_url.clone()).await;
    assert_eq!(
        body["watch_mode"]["mode"], "night",
        "a refusal changes nothing"
    );

    let (status, off) = put(r#"{"mode": "off"}"#).await;
    assert_eq!(status, 200, "{off}");
    assert_eq!(off["mode"], "off");
    assert!(off["until"].is_null(), "{off}");
}

/// The web routes are a person's (#3999): in `off`, for a repo without `[queue.agent]`, a gate's
/// answer and a retry go through.
#[tokio::test]
async fn contract_web_routes_are_never_refused_by_a_watch_mode() {
    let server = TestServer::spawn(|conn| {
        seed_waiting_gate(conn);
    })
    .await;
    let resp = reqwest::Client::new()
        .post(format!("{}{}", server.base, gate_approve_path(&server)))
        .json(&json!({"step_id": "g1"}))
        .send()
        .await
        .unwrap();
    let status = resp.status().as_u16();
    assert_eq!(status, 200, "{}", resp.text().await.unwrap());
    assert_ne!(gate_row(&server).0, "waiting");

    let server = TestServer::spawn(|conn| {
        seed_failed_item(conn);
    })
    .await;
    let item = queue::list_items(&server.conn()).unwrap()[0].id.clone();
    let (status, reply) = post_retry(&server.base, &item, "{}").await;
    assert_eq!(status, 200, "{reply}");
}

// ── The route list ───────────────────────────────────────────────────

/// Every route the server documents: what the iPhone app needs, and `/health`.
const KEPT_ROUTES: &[(&str, &str)] = &[
    ("get", "/health"),
    ("get", "/api/caller"),
    ("get", "/api/events"),
    ("get", "/api/repos"),
    ("post", "/api/repos"),
    ("get", "/api/repos/adding"),
    ("get", "/api/repos/{id}/removal"),
    ("delete", "/api/repos/{id}"),
    ("get", "/api/github/owners"),
    ("get", "/api/github/repos"),
    ("get", "/api/repos/{id}/worktrees"),
    ("get", "/api/worktrees/{id}"),
    ("delete", "/api/worktrees/{id}"),
    ("get", "/api/worktrees/{id}/removal"),
    ("get", "/api/queue"),
    ("get", "/api/queue/{item_id}"),
    ("get", "/api/queue/milestone-report"),
    ("get", "/api/queue/report"),
    ("get", "/api/queue/trends"),
    ("get", "/api/queue/recap"),
    ("post", "/api/queue"),
    ("post", "/api/queue/move"),
    ("post", "/api/queue/remove"),
    ("post", "/api/queue/{item_id}/retry"),
    ("post", "/api/queue/{item_id}/close-as-fixed"),
    ("post", "/api/queue/{item_id}/fix-from-note"),
    ("post", "/api/queue/{item_id}/use-finished-run"),
    ("post", "/api/queue/{item_id}/recheck"),
    ("put", "/api/queue/watch-mode"),
    ("post", "/api/queue/{item_id}/after"),
    ("delete", "/api/queue/{item_id}/after"),
    ("post", "/api/queue/{item_id}/fixing"),
    ("delete", "/api/queue/{item_id}/fixing"),
    ("put", "/api/queue/pause"),
    ("delete", "/api/queue/pause"),
    ("post", "/api/queue/runner/stop"),
    ("post", "/api/queue/runner/cancel-stop"),
    ("post", "/api/queue/runner/drop-holds"),
    ("get", "/api/pools"),
    ("get", "/api/pools/{pool}"),
    ("put", "/api/pools/{pool}/capacity"),
    ("delete", "/api/pools/{pool}/capacity"),
    ("get", "/api/pool-assignments"),
    ("put", "/api/pool-assignments"),
    ("delete", "/api/pool-assignments"),
    ("get", "/api/milestones"),
    ("get", "/api/milestones/ticket"),
    ("get", "/api/needs-you"),
    ("get", "/api/idle"),
    ("post", "/api/push/devices"),
    ("delete", "/api/push/devices/{token}"),
    ("get", "/api/debug/timings"),
    ("post", "/api/tickets/sync"),
    ("get", "/api/tickets/flow"),
    ("get", "/api/workflows/runs"),
    ("get", "/api/workflows/runs/{id}"),
    ("get", "/api/workflows/runs/{id}/steps"),
    ("get", "/api/workflows/runs/{id}/steps/{step_name}/log"),
    ("post", "/api/workflows/runs/{id}/cancel"),
    ("post", "/api/workflows/runs/{id}/dismiss"),
    ("post", "/api/workflows/runs/{id}/resume"),
    ("get", "/api/workflows/runs/{id}/gate/plan"),
    ("post", "/api/workflows/runs/{id}/gate/approve"),
    ("post", "/api/workflows/runs/{id}/gate/reject"),
    ("post", "/api/workflows/runs/{id}/pause"),
    ("get", "/api/agent/runs"),
    ("get", "/api/agent/runs/{id}"),
    ("get", "/api/agent/runs/{id}/timeline"),
    ("get", "/api/agent/runs/{id}/feedback"),
    (
        "post",
        "/api/worktrees/{id}/agent/feedback/{feedback_id}/respond",
    ),
];

/// The timings report of `base`, read until `done` holds of it (a request is recorded when its
/// answer has been sent, which the client may see a moment earlier), for up to 5 seconds.
async fn timings_when(
    client: &reqwest::Client,
    base: &str,
    done: impl Fn(&Value) -> bool,
) -> Value {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let resp = client
            .get(format!("{base}/api/debug/timings"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let report: Value = resp.json().await.unwrap();
        if done(&report) || std::time::Instant::now() > deadline {
            return report;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

fn route_entry<'a>(report: &'a Value, route: &str, method: &str) -> Option<&'a Value> {
    report["routes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["route"] == route && r["method"] == method)
}

/// Every request through the server's layers is measured by its route template, with its status,
/// time, bytes and statements, and the report splits them by client and page.
#[tokio::test]
async fn timings_report_every_request_by_route_template() {
    let server = TestServer::spawn(|conn| {
        conn.execute(
            "INSERT INTO repos (id, slug, local_path, remote_url, workspace_dir, created_at) \
             VALUES ('r1', 'one', '/tmp/one', 'https://github.com/o/one.git', '/tmp/ws', \
             '2026-01-01T00:00:00Z')",
            [],
        )
        .unwrap();
    })
    .await;
    let base = &server.base;
    let client = reqwest::Client::new();
    for id in ["01AAA", "01BBB"] {
        let resp = client
            .get(format!("{base}/api/workflows/runs/{id}"))
            .header("user-agent", "ConductorMac/1.4 (Macintosh)")
            .header("referer", "conductor://history/run/01AAA?tab=steps")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 404);
        resp.bytes().await.unwrap();
    }
    let repos = client
        .get(format!("{base}/api/repos"))
        .header("referer", "https://example.com/now")
        .send()
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap();
    client
        .get(format!("{base}/api/no-such-route"))
        .send()
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap();
    let events = client
        .get(format!("{base}/api/events"))
        .send()
        .await
        .unwrap();
    assert_eq!(events.status(), 200);

    let report = timings_when(&client, base, |r| {
        route_entry(r, "unmatched", "GET").is_some() && r["live_events"]["open"] == 1
    })
    .await;
    assert_eq!(report["slow_request_ms"], 500);
    assert!(report["since"].is_string());
    assert!(report["uptime_seconds"].is_u64());
    let run = route_entry(&report, "/api/workflows/runs/{id}", "GET")
        .unwrap_or_else(|| panic!("{report}"));
    assert_eq!(run["count"], 2, "two ids, one template: {report}");
    assert_eq!(run["statuses"]["404"], 2);
    for key in [
        "median_ms",
        "p95_ms",
        "max_ms",
        "median_bytes",
        "median_statements",
    ] {
        assert!(run[key].is_number(), "{key}: {run}");
    }
    assert!(run["max_bytes"].as_u64().unwrap() > 0);
    assert!(!report["routes"]
        .as_array()
        .unwrap()
        .iter()
        .any(|r| r["route"].as_str().unwrap().contains("01AAA")));
    let listed = route_entry(&report, "/api/repos", "GET").unwrap();
    assert_eq!(listed["statuses"]["200"], 1);
    assert_eq!(listed["max_bytes"], repos.len() as u64);
    assert!(listed["max_statements"].as_u64().unwrap() >= 1, "{listed}");
    assert_eq!(
        route_entry(&report, "unmatched", "GET").unwrap()["count"],
        1
    );
    assert!(route_entry(&report, "/api/events", "GET").is_none());
    assert_eq!(report["live_events"]["connections_total"], 1);

    let clients = report["clients"].as_array().unwrap();
    let from_app = clients
        .iter()
        .find(|c| c["route"] == "/api/workflows/runs/{id}")
        .unwrap();
    assert_eq!(from_app["client"], "ConductorMac/1.4");
    assert_eq!(from_app["page"], "history");
    assert_eq!(from_app["count"], 2);
    assert!(from_app["per_minute"].is_number());
    let from_web = clients.iter().find(|c| c["route"] == "/api/repos").unwrap();
    assert_eq!(from_web["client"], "unknown");
    assert!(from_web["page"].is_null());
    drop(events);
}

/// The same path asked for again within 5 seconds is a repeat, named in the report.
#[tokio::test]
async fn timings_name_repeats() {
    let server = TestServer::spawn(|_| {}).await;
    let base = &server.base;
    let client = reqwest::Client::new();
    for _ in 0..3 {
        client
            .get(format!("{base}/api/needs-you"))
            .header("user-agent", "conductor-replay/1")
            .send()
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap();
    }
    let report = timings_when(&client, base, |r| {
        !r["repeats"].as_array().unwrap().is_empty()
    })
    .await;
    let repeats = report["repeats"].as_array().unwrap();
    let repeat = repeats
        .iter()
        .find(|r| r["client"] == "conductor-replay/1" && r["route"] == "/api/needs-you")
        .unwrap_or_else(|| panic!("{report}"));
    assert_eq!(repeat["count"], 2);
    assert_eq!(repeat["paths"][0]["path"], "/api/needs-you");
    assert_eq!(repeat["paths"][0]["count"], 2);
}

/// The OpenAPI document, as JSON.
fn api_document() -> Value {
    serde_json::to_value(ApiDoc::openapi()).unwrap()
}

#[tokio::test]
async fn openapi_document_lists_exactly_the_kept_routes() {
    let server = TestServer::spawn(|_| {}).await;
    let (status, doc) = get_json(format!("{}/api/openapi.json", server.base)).await;
    assert_eq!(status, 200);
    let documented: BTreeSet<(&str, &str)> = doc["paths"]
        .as_object()
        .unwrap()
        .iter()
        .flat_map(|(path, ops)| {
            ops.as_object()
                .unwrap()
                .keys()
                .map(move |method| (method.as_str(), path.as_str()))
        })
        .collect();
    let kept: BTreeSet<(&str, &str)> = KEPT_ROUTES.iter().copied().collect();
    assert_eq!(documented, kept);
}

/// Every documented route exists in the router: it never answers the "no such API route" 404
/// or a 405.
#[tokio::test]
async fn kept_routes_are_served() {
    let server = TestServer::spawn(|_| {}).await;
    let client = reqwest::Client::new();
    for (method, path) in KEPT_ROUTES {
        let url = format!("{}{}", server.base, path.replace(['{', '}'], ""));
        let request = match *method {
            "get" => client.get(url),
            "put" => client.put(url).header("content-type", "text/plain"),
            "delete" => client.delete(url),
            // An empty body is refused before a handler can open or change anything.
            _ => client.post(url).header("content-type", "text/plain"),
        };
        let resp = request.send().await.unwrap();
        let status = resp.status().as_u16();
        assert_ne!(status, 405, "{method} {path}");
        // The event stream never ends, so only a 404's body is read.
        if status == 404 {
            let body = resp.text().await.unwrap();
            assert!(!body.contains("no such API route"), "{method} {path}");
        }
    }
}

/// A request to `app` with `body`, from `peer`, under `host`, with the extra `headers`.
async fn send_from(
    app: &axum::Router,
    method: &str,
    uri: &str,
    peer: &str,
    host: &str,
    headers: &[(&str, &str)],
) -> axum::response::Response {
    use axum::body::Body;
    use axum::extract::ConnectInfo;
    use axum::http::Request;
    use tower::ServiceExt;

    let mut request = Request::builder()
        .method(method)
        .uri(uri)
        .header("host", host)
        .header("content-type", "application/json");
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let mut request = request.body(Body::from("{}")).unwrap();
    let peer: SocketAddr = peer.parse().unwrap();
    request.extensions_mut().insert(ConnectInfo(peer));
    app.clone().oneshot(request).await.unwrap()
}

/// Assert that `response` is the 401 of a server without a key, in full. `case` names it.
async fn assert_no_key_refusal(response: axum::response::Response, case: &str) {
    use http_body_util::BodyExt;

    assert_eq!(response.status(), 401, "{case}");
    assert_eq!(response.headers()["www-authenticate"], "Bearer", "{case}");
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let body: Value = serde_json::from_slice(&bytes)
        .unwrap_or_else(|e| panic!("{case}: {e}: {}", String::from_utf8_lossy(&bytes)));
    assert_eq!(
        body,
        error_body(SERVER_HAS_NO_KEY, NO_KEY_MESSAGE),
        "{case}"
    );
}

/// `path` of [`KEPT_ROUTES`] as a request can name it: an ID runkon can read, which no item has.
fn uri_of(path: &str) -> String {
    path.replace("{item_id}", &conductor_core::new_id())
        .replace(['{', '}'], "")
}

/// This machine, another one, and the `Host` a request from this machine names.
const THIS_MACHINE: &str = "127.0.0.1:41000";
const ANOTHER_MACHINE: &str = "192.168.1.100:41000";
const LOCAL_HOST: &str = "localhost:3000";

/// On a server that has never had a key, every route that changes something refuses a call from
/// this machine and from another one, with the 401 `server_has_no_key`, and the database doesn't
/// change.
#[tokio::test]
async fn without_a_key_every_change_is_refused_from_this_machine_and_elsewhere() {
    let tmp = TestDb::new();
    let conn = conductor_core::db::open_database(tmp.path()).unwrap();
    seed_failed_item(&conn);
    let app = checked_app_over(tmp.path(), conn);
    // `data_version` changes on this connection when another one commits.
    let watch = conductor_core::db::open_database(tmp.path()).unwrap();
    let data_version = || -> i64 {
        watch
            .query_row("PRAGMA data_version", [], |r| r.get(0))
            .unwrap()
    };
    let before = data_version();

    let mut checked = 0;
    for (method, path) in KEPT_ROUTES.iter().filter(|(method, _)| *method != "get") {
        let uri = uri_of(path);
        for peer in [THIS_MACHINE, "[::1]:41000", ANOTHER_MACHINE] {
            let case = format!("{method} {path} from {peer}");
            let method = method.to_uppercase();
            let response = send_from(&app, &method, &uri, peer, LOCAL_HOST, &[]).await;
            assert_no_key_refusal(response, &case).await;
        }
        checked += 1;
    }
    assert!(checked > 20, "only {checked} changes");
    assert_eq!(
        data_version(),
        before,
        "a refused change wrote to the database"
    );
    assert!(!conductor_core::server_keys::ever_had_key(&watch).unwrap());
}

/// On a server that has never had a key, a read is answered only to this machine: a loopback
/// peer, a loopback `Host` and no forwarding header. Another peer, a `Host` listed in
/// `[server] hosts`, or any of `Forwarded`, `X-Forwarded-For` and `X-Forwarded-Host` gets the
/// 401 `server_has_no_key`. `/health` answers all of them.
#[tokio::test]
async fn without_a_key_a_read_is_answered_only_to_this_machine() {
    const LISTED: &str = "my-mac.tailnet.ts.net";
    let tmp = TestDb::new();
    let conn = conductor_core::db::open_database(tmp.path()).unwrap();
    let app = checked_app_with_hosts(tmp.path(), conn, &[LISTED]);

    let mut checked = 0;
    for (_, path) in KEPT_ROUTES.iter().filter(|(method, _)| *method == "get") {
        let uri = uri_of(path);
        let health = *path == "/health";
        // From this machine. Only the status is read: the event stream never ends.
        for (peer, host) in [
            (THIS_MACHINE, LOCAL_HOST),
            (THIS_MACHINE, "localhost"),
            ("[::1]:41000", "127.0.0.1:3000"),
            (THIS_MACHINE, "[::1]:3000"),
        ] {
            let response = send_from(&app, "GET", &uri, peer, host, &[]).await;
            let status = response.status().as_u16();
            assert_ne!(status, 401, "GET {path} from {peer} under {host}");
            if health {
                assert_eq!(status, 200, "GET {path} from {peer} under {host}");
            }
        }
        // From elsewhere, or through a proxy on this machine.
        type Caller = (
            &'static str,
            &'static str,
            &'static [(&'static str, &'static str)],
        );
        let elsewhere: [Caller; 5] = [
            (ANOTHER_MACHINE, LOCAL_HOST, &[]),
            (THIS_MACHINE, LISTED, &[]),
            (
                THIS_MACHINE,
                LOCAL_HOST,
                &[("forwarded", "for=192.168.1.100")],
            ),
            (
                THIS_MACHINE,
                LOCAL_HOST,
                &[("x-forwarded-for", "192.168.1.100")],
            ),
            (THIS_MACHINE, LOCAL_HOST, &[("x-forwarded-host", LISTED)]),
        ];
        for (peer, host, headers) in elsewhere {
            let case = format!("GET {path} from {peer} under {host} with {headers:?}");
            let response = send_from(&app, "GET", &uri, peer, host, headers).await;
            if health {
                assert_eq!(response.status(), 200, "{case}");
            } else {
                assert_no_key_refusal(response, &case).await;
            }
        }
        checked += 1;
    }
    assert!(checked > 20, "only {checked} reads");
}

// ── The roles of the keys ────────────────────────────────────────────

/// The `Authorization` values of a person key "iPhone" and a machine key "Build PC".
struct Keys {
    person: String,
    machine: String,
}

/// Make a person key "iPhone", then (a machine key can't be the first) a machine key "Build PC",
/// in the database file `db`.
fn make_keys(db: &Path) -> Keys {
    use conductor_core::test_helpers::{make_machine_key, make_person_key};
    Keys {
        person: format!("Bearer {}", make_person_key(db, "iPhone")),
        machine: format!("Bearer {}", make_machine_key(db, "Build PC")),
    }
}

impl TestServer {
    /// A test server with a person key and a machine key ([`make_keys`]). The key check reads the
    /// keys at each request, so they count although the server started before them.
    async fn spawn_with_keys() -> (Self, Keys) {
        let server = Self::spawn_without_key(|_| {}).await;
        let keys = make_keys(&server.db_path);
        (server, keys)
    }
}

/// What a `machine` key gets on a route that changes something.
const ROLE_REFUSAL: &str = "The key \"Build PC\" can only read. Use a person key for this.";

/// `path` with each parameter replaced by a new ID, which nothing has.
fn with_new_ids(path: &str) -> String {
    path.split('/')
        .map(|part| match part.starts_with('{') {
            true => conductor_core::new_id(),
            false => part.to_string(),
        })
        .collect::<Vec<_>>()
        .join("/")
}

/// The body of a 403 whose code is `role_not_allowed`, else `None`. Only a 403's body is read:
/// the event stream never ends.
async fn role_refusal(resp: reqwest::Response) -> Option<Value> {
    if resp.status() != 403 {
        return None;
    }
    let body: Value = resp.json().await.unwrap_or(Value::Null);
    (body["code"] == "role_not_allowed").then_some(body)
}

/// Every operation of the document, read from it, so that a new route is covered too: with a
/// `machine` key each `GET` passes the key check and every other method gets the 403
/// `role_not_allowed`; a `person` key gets past the check everywhere.
#[tokio::test]
async fn a_machine_key_may_only_read_and_a_person_key_may_do_everything() {
    let (server, keys) = TestServer::spawn_with_keys().await;
    let client = reqwest::Client::new();
    let doc = api_document();
    let mut checked = 0;
    for (path, item) in doc["paths"].as_object().unwrap() {
        for method in item.as_object().unwrap().keys() {
            for (role, auth) in [("machine", &keys.machine), ("person", &keys.person)] {
                let case = format!("{method} {path} with a {role} key");
                let url = format!("{}{}", server.base, with_new_ids(path));
                let request = match method.as_str() {
                    "get" => client.get(url),
                    // An empty body is refused before a handler can change anything.
                    "post" => client.post(url).header("content-type", "text/plain"),
                    "put" => client.put(url).header("content-type", "text/plain"),
                    "delete" => client.delete(url).header("content-type", "text/plain"),
                    other => panic!("{case}: teach this test about {other}"),
                };
                let resp = request
                    .header("authorization", auth.as_str())
                    .send()
                    .await
                    .unwrap();
                let status = resp.status().as_u16();
                assert_ne!(status, 401, "{case}");
                let refused = role_refusal(resp).await;
                if role == "machine" && method != "get" {
                    assert_eq!(status, 403, "{case}");
                    let expected = error_body("role_not_allowed", ROLE_REFUSAL);
                    assert_eq!(refused, Some(expected), "{case}");
                } else {
                    assert_eq!(refused, None, "{case}");
                }
            }
            checked += 1;
        }
    }
    assert!(checked > 40, "only {checked} operations");
}

/// The app over the database file `db` behind the checks in front of every route, the key check
/// included, as `main.rs` wires it on port 3000.
fn checked_app_over(db: &Path, conn: Connection) -> axum::Router {
    checked_app_with_hosts(db, conn, &[])
}

/// [`checked_app_over`] that also answers for `hosts`, as for `[server] hosts`.
fn checked_app_with_hosts(db: &Path, conn: Connection, hosts: &[&str]) -> axum::Router {
    // A ticket sync never runs `gh` here, and neither do the GitHub routes.
    let state = AppState::new(conn, Config::default(), db.to_path_buf(), 64)
        .with_ticket_fetch(Arc::new(
            conductor_core::test_helpers::StubTicketFetch::default(),
        ))
        .with_github(Arc::new(conductor_core::test_helpers::StubGithub::default()));
    let hosts: Vec<String> = hosts.iter().map(|host| host.to_string()).collect();
    let config = http_config(3000, &hosts);
    let keys = key_check(db, None);
    let routes = runkon_routes(db, &config, &keys);
    let timings = state.timings.clone();
    with_checks(app_router().merge(routes), &config, keys, 3000, timings).with_state(state)
}

/// The status and body of `app`'s reply to `method path` with `body` from another machine, with
/// `auth` as the `Authorization`. Only an error's body is read.
async fn answer_for_another_machine(
    app: &axum::Router,
    method: &str,
    path: &str,
    body: &Value,
    auth: &str,
) -> (u16, String) {
    use axum::body::Body;
    use axum::extract::ConnectInfo;
    use axum::http::Request;
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header("host", "localhost:3000")
        .header("content-type", "application/json")
        .header("authorization", auth)
        .body(Body::from(body.to_string()))
        .unwrap();
    let other_machine: SocketAddr = "192.168.1.100:0".parse().unwrap();
    request.extensions_mut().insert(ConnectInfo(other_machine));
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status().as_u16();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

/// On a server with keys, "localhost only" is gone: a person key approves a gate from another
/// machine. A machine key may not, from anywhere.
#[tokio::test]
async fn a_person_key_approves_a_gate_from_another_machine() {
    let tmp = TestDb::new();
    let conn = conductor_core::db::open_database(tmp.path()).unwrap();
    let run = seed_waiting_gate(&conn);
    let keys = make_keys(tmp.path());
    let app = checked_app_over(tmp.path(), conn);
    let path = format!("/api/workflows/runs/{run}/gate/approve");
    let body = json!({"step_id": "g1"});
    let gate = || -> String {
        let conn = conductor_core::db::open_database(tmp.path()).unwrap();
        conn.query_row(
            "SELECT status FROM workflow_run_steps WHERE id = 'g1'",
            [],
            |r| r.get(0),
        )
        .unwrap()
    };

    let (status, reply) =
        answer_for_another_machine(&app, "POST", &path, &body, &keys.machine).await;
    assert_eq!(status, 403, "{reply}");
    let reply: Value = serde_json::from_str(&reply).unwrap();
    assert_eq!(reply, error_body("role_not_allowed", ROLE_REFUSAL));
    assert_eq!(gate(), "waiting");

    let (status, reply) =
        answer_for_another_machine(&app, "POST", &path, &body, &keys.person).await;
    assert_eq!(status, 200, "{reply}");
    let reply: Value = serde_json::from_str(&reply).unwrap();
    assert_eq!(reply["status"], "approved", "{reply}");
    assert_eq!(gate(), "completed");
}

/// The mirror of `without_a_key_every_change_is_refused_from_this_machine_and_elsewhere` on a
/// server with keys: a person key from another machine gets past the key check of every route
/// that changes something.
#[tokio::test]
async fn a_person_key_passes_the_key_check_of_every_change_from_another_machine() {
    let tmp = TestDb::new();
    let conn = conductor_core::db::open_database(tmp.path()).unwrap();
    let keys = make_keys(tmp.path());
    let app = checked_app_over(tmp.path(), conn);
    let changes: Vec<&(&str, &str)> = KEPT_ROUTES
        .iter()
        .filter(|(method, _)| *method != "get")
        .collect();
    assert!(changes.len() > 10, "{changes:?}");
    for (method, path) in changes {
        let case = format!("{method} {path}");
        let body = json!({});
        let uri = uri_of(path);
        let method = method.to_uppercase();
        let (status, reply) =
            answer_for_another_machine(&app, &method, &uri, &body, &keys.person).await;
        assert_ne!(status, 401, "{case}");
        assert!(
            !reply.contains(SERVER_HAS_NO_KEY),
            "{case}: {status} {reply}"
        );
        assert!(!reply.contains("role_not_allowed"), "{case}: {reply}");
    }
}

/// `GET /api/caller` names the key with the id `conductor server key list` shows, for either
/// role, and says `open_server` on a server that never had a key, to this machine only.
#[tokio::test]
async fn get_caller_answers_the_key_or_open_server() {
    let server = TestServer::spawn_without_key(|_| {}).await;
    let url = format!("{}/api/caller", server.base);
    let (status, body) = get_json(url.clone()).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body, json!({"kind": "open_server"}));
    // Through a proxy on this machine, it is refused.
    let resp = reqwest::Client::new()
        .get(&url)
        .header("x-forwarded-for", "192.168.1.100")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body, error_body(SERVER_HAS_NO_KEY, NO_KEY_MESSAGE));

    let keys = make_keys(&server.db_path);
    let listed = conductor_core::server_keys::list(&server.conn()).unwrap();
    for (auth, name, role) in [
        (&keys.person, "iPhone", "person"),
        (&keys.machine, "Build PC", "machine"),
    ] {
        let id = &listed.iter().find(|key| key.name == name).unwrap().id;
        let resp = reqwest::Client::new()
            .get(&url)
            .header("authorization", auth.as_str())
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200, "{name}");
        let body: Value = resp.json().await.unwrap();
        assert_eq!(
            body,
            json!({"kind": "key", "id": id, "name": name, "role": role})
        );
    }
    // Without a key, now that the server has keys, nothing is answered.
    let resp = reqwest::get(&url).await.unwrap();
    assert_eq!(resp.status(), 401);
}

/// Real failing requests answer with a status, content type and body that the document has.
#[tokio::test]
async fn documented_errors_match_the_server() {
    type Ids<'a> = &'a [&'a str];
    const JSON: &str = "application/json";
    const TEXT: &str = "text/plain";

    let server = TestServer::spawn(|conn| {
        seed_check_run(conn, "completed");
        conductor_core::test_helpers::insert_test_agent_run(conn, "ar1", "w1");
        let mgr = AgentManager::new(conn);
        mgr.request_feedback("ar1", "Why?", None).unwrap();
        let asked = mgr.list_feedback_for_run("ar1").unwrap();
        mgr.submit_feedback(&asked[0].id, "Because").unwrap();
    })
    .await;
    let base = &server.base;
    let (_, runs) = get_json(format!("{base}/api/workflows/runs?status=completed")).await;
    let run = runs[0]["id"].as_str().unwrap();
    let (_, asked) = get_json(format!("{base}/api/agent/runs/ar1/feedback")).await;
    let answered = asked[0]["id"].as_str().unwrap();

    const WORKTREES: &str = "/api/repos/{id}/worktrees";
    const RESPOND: &str = "/api/worktrees/{id}/agent/feedback/{feedback_id}/respond";
    const TIMELINE: &str = "/api/agent/runs/{id}/timeline";
    const RUNS: &str = "/api/workflows/runs";
    const LOG: &str = "/api/workflows/runs/{id}/steps/{step_name}/log";
    const CANCEL: &str = "/api/workflows/runs/{id}/cancel";
    const RESUME: &str = "/api/workflows/runs/{id}/resume";
    const APPROVE: &str = "/api/workflows/runs/{id}/gate/approve";
    const REJECT: &str = "/api/workflows/runs/{id}/gate/reject";
    const CLOSE_ITEM: &str = "/api/queue/{item_id}/close-as-fixed";
    const FIX_ITEM: &str = "/api/queue/{item_id}/fix-from-note";
    const USE_RUN_ITEM: &str = "/api/queue/{item_id}/use-finished-run";
    const RECHECK_ITEM: &str = "/api/queue/{item_id}/recheck";
    const ANSWER: &str = r#"{"response":"x"}"#;
    const STEP: &str = r#"{"step_id":"nope"}"#;

    // (documented path, query, IDs in the path's order, status, content type)
    let gets: &[(&str, &str, Ids, u16, &str)] = &[
        (WORKTREES, "", &["nope"], 404, JSON),
        (WORKTREES, "?show_completed=maybe", &["r1"], 400, JSON),
        ("/api/worktrees/{id}", "", &["nope"], 404, JSON),
        ("/api/agent/runs", "?status=bogus", &[], 400, JSON),
        ("/api/agent/runs", "?status=a&status=b", &[], 400, JSON),
        ("/api/agent/runs/{id}", "", &["nope"], 400, JSON),
        (TIMELINE, "", &["nope"], 404, JSON),
        // Not a ULID, so it has no valid log path.
        (TIMELINE, "", &["ar1"], 400, JSON),
        (RUNS, "?status=bogus", &[], 400, JSON),
        (RUNS, "?limit=many", &[], 400, JSON),
        (RUNS, "?repo=nope", &[], 404, JSON),
        ("/api/workflows/runs/{id}", "", &["nope"], 404, JSON),
        (LOG, "?lines=many", &[run, "check"], 400, JSON),
        (LOG, "", &["nope", "check"], 404, JSON),
        (LOG, "", &[run, "nope"], 500, JSON),
        (LOG, "?mode=bogus", &[run, "check"], 500, JSON),
        ("/api/workflows/runs/{id}/gate/plan", "", &[run], 404, JSON),
    ];
    // (documented path, IDs, request content type, body, status, content type)
    let posts: &[(&str, Ids, &str, &str, u16, &str)] = &[
        (RESPOND, &["w1", "nope"], JSON, ANSWER, 404, JSON),
        (RESPOND, &["w2", answered], JSON, ANSWER, 400, JSON),
        (RESPOND, &["w1", answered], JSON, ANSWER, 500, JSON),
        (RESPOND, &["w1", answered], JSON, "{", 400, JSON),
        (RESPOND, &["w1", answered], JSON, "{}", 422, JSON),
        (RESPOND, &["w1", answered], TEXT, "{}", 415, JSON),
        (CANCEL, &["nope"], JSON, "", 404, JSON),
        (CANCEL, &[run], JSON, "", 500, JSON),
        (RESUME, &["nope"], JSON, "{}", 404, JSON),
        (RESUME, &[run], JSON, "{}", 409, JSON),
        (RESUME, &[run], JSON, "{", 400, JSON),
        (RESUME, &[run], JSON, r#"{"restart":"yes"}"#, 422, JSON),
        (RESUME, &[run], TEXT, "{}", 415, JSON),
        (APPROVE, &[run], JSON, "{}", 422, JSON),
        (APPROVE, &[run], JSON, STEP, 409, JSON),
        (APPROVE, &["nope"], JSON, STEP, 404, JSON),
        (APPROVE, &[run], JSON, "{", 400, JSON),
        (APPROVE, &[run], JSON, r#"{"selections":1}"#, 422, JSON),
        (APPROVE, &[run], TEXT, "{}", 415, JSON),
        (REJECT, &[run], JSON, "", 422, JSON),
        (REJECT, &[run], JSON, STEP, 409, JSON),
        (REJECT, &["nope"], JSON, STEP, 404, JSON),
        (REJECT, &[run], JSON, "{", 422, JSON),
        (CLOSE_ITEM, &["nope"], JSON, "", 404, JSON),
        (FIX_ITEM, &["nope"], JSON, "", 404, JSON),
        (USE_RUN_ITEM, &["nope"], JSON, "", 404, JSON),
        (RECHECK_ITEM, &["nope"], JSON, "", 404, JSON),
    ];

    /// `path` with its parameters replaced by `ids`, in order.
    fn fill(path: &str, ids: &[&str]) -> String {
        let mut ids = ids.iter();
        path.split('/')
            .map(|part| match part.starts_with('{') {
                true => *ids.next().expect("an ID for each path parameter"),
                false => part,
            })
            .collect::<Vec<_>>()
            .join("/")
    }

    let client = reqwest::Client::new();
    let mut cases = Vec::new();
    for (path, query, ids, status, content_type) in gets {
        let request = client.get(format!("{base}{}{query}", fill(path, ids)));
        cases.push(("get", *path, request, "", *status, *content_type));
    }
    for (path, ids, sent_type, body, status, content_type) in posts {
        let request = client
            .post(format!("{base}{}", fill(path, ids)))
            .header("content-type", *sent_type)
            .body(body.to_string());
        cases.push(("post", *path, request, *body, *status, *content_type));
    }

    let doc = api_document();
    for (method, path, request, sent, status, content_type) in cases {
        let case = format!("{method} {path}: {request:?}");
        let resp = request.send().await.unwrap();
        assert_eq!(resp.status().as_u16(), status, "{case}");
        let sent_type = resp.headers()["content-type"].to_str().unwrap().to_string();
        assert_eq!(
            sent_type.split(';').next(),
            Some(content_type),
            "{status} of {case}"
        );
        let documented = &doc["paths"][path][method]["responses"][status.to_string()];
        assert!(
            documented["content"][content_type].is_object(),
            "{status} {content_type} isn't documented for {case}"
        );
        let body: Value = resp.json().await.unwrap();
        // The refusals keep the codes they had; every other error has its status's.
        let code = match (path, status, sent) {
            (CLOSE_ITEM | FIX_ITEM | USE_RUN_ITEM | RECHECK_ITEM, 404, _) => "queue_item_not_found",
            (RESUME, 409, _) => "run_not_resumable",
            (APPROVE | REJECT, 409, _) => "gate_not_waiting",
            (APPROVE | REJECT, 422, "{}" | "") => "gate_step_id_required",
            _ => code_of_status(status),
        };
        assert_eq!(body["code"], code, "{case}: {body}");
        if code.starts_with("gate_") {
            assert_keys(&body, &[ERROR_FIELDS, &["waiting_gates"]]);
        } else {
            assert_keys(&body, &[ERROR_FIELDS]);
        }
        assert!(body["error"].is_string(), "{case}: {body}");
        assert_eq!(body["message"], body["error"], "{case}");
        assert_eq!(body["ids"], json!([]), "{case}");
    }
}

/// The same for the pool assignments, whose errors have conductor's body.
#[tokio::test]
async fn documented_assignment_errors_match_the_server() {
    const PATH: &str = "/api/pool-assignments";
    let server = TestServer::spawn(|_| {}).await;
    let client = reqwest::Client::new();
    let url = format!("{}{PATH}", server.base);
    let put = |body: &str| client.put(&url).body(body.to_string());
    let delete = |query: &str| client.delete(format!("{url}{query}"));
    let doc = api_document();
    for (method, request, status, content_type) in [
        (
            "get",
            client.get(&url).header("host", "example.com"),
            403,
            "application/json",
        ),
        ("put", put("{"), 400, "application/json"),
        (
            "put",
            put(r#"{"workflow":"w","pool":"agent","size":1}"#),
            400,
            "application/json",
        ),
        (
            "put",
            put(r#"{"workflow":"w","pool":"unknown"}"#),
            400,
            "application/json",
        ),
        (
            "put",
            put(r#"{"workflow":"w","pool":"agent","repo":"nope"}"#),
            404,
            "application/json",
        ),
        ("delete", delete(""), 400, "application/json"),
        (
            "delete",
            delete("?workflow=w&repo=nope"),
            404,
            "application/json",
        ),
    ] {
        let case = format!("{method} {PATH}: {request:?}");
        let response = request.send().await.unwrap();
        assert_eq!(response.status().as_u16(), status, "{case}");
        let given = response.headers()["content-type"].to_str().unwrap();
        assert!(given.starts_with(content_type), "{case}: {given}");
        let documented = &doc["paths"][PATH][method]["responses"][status.to_string()];
        assert!(documented["content"][content_type].is_object(), "{case}");
    }
}

/// The same for the queue's routes that are runkon's, whose errors have its body.
#[tokio::test]
async fn documented_queue_errors_match_the_server() {
    const LIST: &str = "/api/queue";
    const ITEM: &str = "/api/queue/{item_id}";
    const RETRY: &str = "/api/queue/{item_id}/retry";
    const PAUSE: &str = "/api/queue/pause";
    let server = TestServer::spawn(|_| {}).await;
    let client = reqwest::Client::new();
    let url = |path: &str| format!("{}{path}", server.base);
    let get = |path: &str| client.get(url(path));
    let post = |path: &str, body: Value| client.post(url(path)).json(&body);
    let put = |path: &str, body: Value| client.put(url(path)).json(&body);
    let unknown = format!("/api/queue/{}", conductor_core::new_id());
    let retry = format!("{unknown}/retry");
    let far = json!({"reason": "r", "until": "2199-01-01T00:00:00Z"});
    let ticket = json!({"items": [{"repo": "nope", "ticket": "1"}]});
    let doc = api_document();
    for (method, path, request, status, code) in [
        (
            "get",
            LIST,
            get("/api/queue?items=some"),
            422,
            "invalid_query",
        ),
        (
            "get",
            LIST,
            get(LIST).header("host", "example.com"),
            403,
            "foreign_host",
        ),
        ("get", ITEM, get("/api/queue/nope"), 422, "invalid_item_id"),
        ("get", ITEM, get(&unknown), 404, "item_not_found"),
        ("post", LIST, post(LIST, json!({})), 422, "invalid_body"),
        ("post", LIST, post(LIST, ticket), 422, "invalid_request"),
        (
            "post",
            LIST,
            client.post(url(LIST)).body("{}"),
            415,
            "unsupported_media_type",
        ),
        (
            "post",
            RETRY,
            post(&retry, json!({})),
            404,
            "item_not_found",
        ),
        ("put", PAUSE, put(PAUSE, far), 422, "invalid_pause"),
        (
            "delete",
            PAUSE,
            client
                .delete(url(PAUSE))
                .header(FOREIGN_ORIGIN.0, FOREIGN_ORIGIN.1),
            403,
            "foreign_origin",
        ),
    ] {
        let case = format!("{method} {path}: {request:?}");
        let response = request.send().await.unwrap();
        assert_eq!(response.status().as_u16(), status, "{case}");
        let documented = &doc["paths"][path][method]["responses"][status.to_string()];
        assert!(
            documented["content"]["application/json"].is_object(),
            "{case}"
        );
        let body: Value = response.json().await.unwrap();
        assert_keys(&body, &[&["code", "message", "ids"]]);
        assert_eq!(body["code"], code, "{case}");
    }
    let failed = &doc["paths"][LIST]["get"]["responses"]["500"];
    assert!(failed["content"]["application/json"].is_object());
}

/// The same for the pool routes, whose errors have runkon's body.
#[tokio::test]
async fn documented_pool_errors_match_the_server() {
    const SIZE: &str = "/api/pools/{pool}/capacity";
    let server = TestServer::spawn(|_| {}).await;
    let client = reqwest::Client::new();
    let url = |path: &str| format!("{}{}", server.base, path.replace("{pool}", "nope"));
    let put = |content_type: &str, body: &str| {
        client
            .put(url(SIZE))
            .header("content-type", content_type)
            .body(body.to_string())
    };
    let get = |path: &str| client.get(url(path));
    let json_type = "application/json";
    let doc = api_document();
    for (method, path, request, status, code) in [
        (
            "get",
            "/api/pools/{pool}",
            get("/api/pools/{pool}"),
            404,
            "unknown_pool",
        ),
        (
            "get",
            "/api/pools",
            get("/api/pools").header("host", "example.com"),
            403,
            "foreign_host",
        ),
        (
            "put",
            SIZE,
            put(json_type, r#"{"capacity":1}"#),
            404,
            "unknown_pool",
        ),
        ("put", SIZE, put(json_type, "{"), 400, "malformed_body"),
        ("put", SIZE, put(json_type, "{}"), 422, "invalid_body"),
        (
            "put",
            SIZE,
            put("text/plain", "{}"),
            415,
            "unsupported_media_type",
        ),
        (
            "delete",
            SIZE,
            client.delete(url(SIZE)),
            404,
            "unknown_pool",
        ),
    ] {
        let case = format!("{method} {path}: {request:?}");
        let response = request.send().await.unwrap();
        assert_eq!(response.status().as_u16(), status, "{case}");
        let documented = &doc["paths"][path][method]["responses"][status.to_string()];
        assert_eq!(
            documented["content"][json_type]["schema"]["$ref"], "#/components/schemas/ErrorBody",
            "{case}"
        );
        let body: Value = response.json().await.unwrap();
        assert_keys(&body, &[&["code", "message", "ids"]]);
        assert_eq!(body["code"], code, "{case}");
    }
}

#[tokio::test]
async fn removed_routes_answer_the_json_404() {
    let server = TestServer::spawn(seed_repo_and_worktree).await;
    let client = reqwest::Client::new();
    for (method, path) in [
        ("PATCH", "/api/repos/r1/model"),
        ("PATCH", "/api/repos/r1/settings"),
        ("GET", "/api/github/orgs"),
        ("GET", "/api/repos/r1/prs"),
        ("GET", "/api/worktrees"),
        ("GET", "/api/repos/r1/worktrees/w1"),
        ("DELETE", "/api/repos/r1/worktrees/w1"),
        ("PATCH", "/api/worktrees/w1/model"),
        ("PUT", "/api/worktrees/w1/ticket"),
        ("GET", "/api/ticket-labels"),
        ("GET", "/api/tickets"),
        ("GET", "/api/tickets/t1"),
        ("GET", "/api/repos/r1/tickets"),
        ("POST", "/api/repos/r1/tickets/sync"),
        ("GET", "/api/repos/r1/workflows"),
        ("GET", "/api/worktrees/w1/agent-runs"),
        ("GET", "/api/agent/runs/a1/events"),
        ("GET", "/api/agent/latest-runs"),
        ("GET", "/api/agent/ticket-totals"),
        ("GET", "/api/repos/r1/agent/latest-runs"),
        ("GET", "/api/repos/r1/agent/ticket-totals"),
        ("POST", "/api/repos/r1/agent/start"),
        ("GET", "/api/repos/r1/agent/runs"),
        ("POST", "/api/repos/r1/agent/a1/stop"),
        ("GET", "/api/repos/r1/agent/a1/events"),
        ("GET", "/api/worktrees/w1/agent/runs"),
        ("GET", "/api/worktrees/w1/agent/latest"),
        ("POST", "/api/worktrees/w1/agent/start"),
        ("POST", "/api/worktrees/w1/agent/stop"),
        ("GET", "/api/worktrees/w1/agent/events"),
        ("POST", "/api/worktrees/w1/agent/runs/a1/restart"),
        ("GET", "/api/worktrees/w1/agent/runs/a1/events"),
        ("GET", "/api/worktrees/w1/agent/runs/a1/children"),
        ("GET", "/api/worktrees/w1/agent/runs/a1/tree"),
        ("GET", "/api/worktrees/w1/agent/runs/a1/tree-totals"),
        ("GET", "/api/worktrees/w1/agent/prompt"),
        ("GET", "/api/worktrees/w1/agent/created-issues"),
        ("GET", "/api/worktrees/w1/agent/feedback"),
        ("POST", "/api/worktrees/w1/agent/feedback"),
        ("POST", "/api/worktrees/w1/agent/feedback/f1/dismiss"),
        ("GET", "/api/worktrees/w1/agent/runs/a1/feedback"),
        ("GET", "/api/worktrees/w1/workflows/defs"),
        ("GET", "/api/worktrees/w1/workflows/defs/x"),
        ("POST", "/api/worktrees/w1/workflows/run"),
        ("GET", "/api/worktrees/w1/workflows/runs"),
        ("GET", "/api/workflows/runs/x/steps/s1/fan_out_items"),
        ("GET", "/api/workflows/runs/x/children"),
        ("GET", "/api/workflows/analytics/aggregates"),
        ("GET", "/api/workflows/analytics/gates/pending"),
        ("GET", "/api/templates"),
        ("POST", "/api/templates/instantiate"),
        ("GET", "/api/repos/r1/sources"),
        ("POST", "/api/repos/r1/sources"),
        ("DELETE", "/api/repos/r1/sources/s1"),
        ("GET", "/api/stats/theme-unlocks"),
        ("GET", "/api/push/vapid-public-key"),
        ("POST", "/api/push/subscribe"),
        ("DELETE", "/api/push/subscribe"),
        ("POST", "/api/slack/commands"),
        ("GET", "/api/config/model"),
        ("PATCH", "/api/config/model"),
        ("GET", "/api/config/known-models"),
        ("POST", "/api/config/suggest-model"),
        ("GET", "/api/config/hooks"),
        ("POST", "/api/config/hooks/test"),
        ("GET", "/api/config/hooks/events"),
        ("PATCH", "/api/config/hooks/0/on"),
        ("POST", "/api/repos/r1/sessions"),
        ("GET", "/api/sessions/1-0"),
    ] {
        let resp = client
            .request(method.parse().unwrap(), format!("{}{path}", server.base))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 404, "{method} {path}");
        let body: Value = resp.json().await.unwrap();
        let message = format!("no such API route: {method} {path}");
        assert_eq!(body, error_body("no_such_route", &message));
    }
}

#[tokio::test]
async fn removed_methods_on_kept_paths_answer_405() {
    let server = TestServer::spawn(seed_repo_and_worktree).await;
    let client = reqwest::Client::new();
    for (method, path) in [
        ("POST", "/api/repos/r1/worktrees"),
        ("DELETE", "/api/worktrees/w1"),
        ("POST", "/api/workflows/runs"),
        // The queue's routes of 0.42, whose changes have other methods now (#4148).
        ("POST", "/api/queue/pause"),
        ("POST", "/api/queue/resume"),
    ] {
        let resp = client
            .request(method.parse().unwrap(), format!("{}{path}", server.base))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 405, "{method} {path}");
        assert!(resp.headers().contains_key("allow"), "{method} {path}");
        if path.starts_with("/api/queue/") {
            // runkon's routes: their 405 stays empty.
            continue;
        }
        let body: Value = resp.json().await.unwrap();
        let message = body["message"].as_str().unwrap_or_default();
        let start = format!("{method} isn't allowed on {path}. Allowed: ");
        assert!(message.starts_with(&start), "{method} {path}: {body}");
        assert_eq!(body, error_body("method_not_allowed", message));
    }

    let moved = format!("{}/api/queue/some-item/move", server.base);
    let (status, body) = post_json(moved, json!({"first": true})).await;
    assert_eq!(status, 404, "{body}");
    let error = body["error"].as_str().unwrap();
    assert!(error.contains("no such API route"), "{body}");
}

/// A method the path doesn't have: the whole body names the methods it has, and `Allow` stays.
#[tokio::test]
async fn a_wrong_method_answers_the_error_shape_and_keeps_allow() {
    let server = TestServer::spawn(|_| {}).await;
    let resp = reqwest::Client::new()
        .put(format!("{}/api/repos", server.base))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 405);
    assert_eq!(resp.headers()["allow"], "GET,HEAD,POST");
    let body: Value = resp.json().await.unwrap();
    assert_eq!(
        body,
        error_body(
            "method_not_allowed",
            "PUT isn't allowed on /api/repos. Allowed: GET, HEAD, POST."
        )
    );
}

/// A run that doesn't exist: a 404 with the code of its status.
#[tokio::test]
async fn a_missing_run_is_not_found() {
    let server = TestServer::spawn(|_| {}).await;
    let id = "01MB0A7Q2M";
    let (status, body) = get_json(format!("{}/api/workflows/runs/{id}", server.base)).await;
    assert_eq!(status, 404);
    assert_eq!(
        body,
        error_body("not_found", "workflow run not found: 01MB0A7Q2M")
    );
}

/// A body that can't be read keeps the status and the text axum gives it, in the error shape.
#[tokio::test]
async fn a_body_that_cant_be_read_answers_the_error_shape() {
    let server = TestServer::spawn(|conn| {
        seed_check_run(conn, "completed");
    })
    .await;
    let runs = format!("{}/api/workflows/runs", server.base);
    let (_, list) = get_json(format!("{runs}?status=completed")).await;
    let run_id = list[0]["id"].as_str().unwrap();
    let url = format!("{runs}/{run_id}/resume");
    let client = reqwest::Client::new();
    let send = |content_type: Option<&str>, body: &str| {
        let mut request = client.post(&url).body(body.to_string());
        if let Some(content_type) = content_type {
            request = request.header("content-type", content_type);
        }
        request.send()
    };

    let resp = send(Some("application/json"), "{").await.unwrap();
    assert_eq!(resp.status(), 400);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(
        body,
        error_body(
            "invalid_request",
            "Failed to parse the request body as JSON: EOF while parsing an object at line 1 column 1"
        )
    );

    let resp = send(None, "{}").await.unwrap();
    assert_eq!(resp.status(), 415);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(
        body,
        error_body(
            "invalid_request",
            "Expected request with `Content-Type: application/json`"
        )
    );

    let resp = send(Some("application/json"), r#"{"restart":"yes"}"#)
        .await
        .unwrap();
    assert_eq!(resp.status(), 422);
    let body: Value = resp.json().await.unwrap();
    let message = body["message"].as_str().unwrap_or_default();
    let start = "Failed to deserialize the JSON body into the target type: restart: ";
    assert!(message.starts_with(start), "{body}");
    assert_eq!(body, error_body("invalid_request", message));
}

/// A body over axum's limit of 2 MB is a 413, in the error shape. Sent without a socket, so the
/// server's early answer can't cut the upload off.
#[tokio::test]
async fn a_body_too_large_answers_the_error_shape() {
    use axum::body::Body;
    use axum::http::Request;
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    let tmp = TestDb::new();
    let conn = conductor_core::db::open_database(tmp.path()).unwrap();
    let app = app_over(tmp.path(), conn);
    let body = format!(r#"{{"from_step":"{}"}}"#, "x".repeat(3 * 1024 * 1024));
    let request = Request::post("/api/workflows/runs/nope/resume")
        .header("content-type", "application/json")
        .body(Body::from(body))
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), 413);
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(
        body,
        error_body(
            "invalid_request",
            "Failed to buffer the request body: length limit exceeded"
        )
    );
}

/// `POST /api/push/devices` keeps its 422 for a body it can't read, in the error shape.
#[tokio::test]
async fn a_push_device_body_that_cant_be_read_is_a_422() {
    let server = push_server().await;
    let url = format!("{}/api/push/devices", server.base);
    let (status, body) = post_json(url.clone(), json!({})).await;
    assert_eq!(status, 422);
    assert_eq!(
        body,
        error_body(
            "invalid_request",
            "Failed to deserialize the JSON body into the target type: missing field `token` at line 1 column 2"
        )
    );
    let resp = reqwest::Client::new()
        .post(url)
        .header("content-type", "application/json")
        .body("{")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 422);
    let body: Value = resp.json().await.unwrap();
    let message = body["message"].as_str().unwrap_or_default();
    assert!(
        message.starts_with("Failed to parse the request body as JSON"),
        "{body}"
    );
    assert_eq!(body, error_body("invalid_request", message));
}

/// A query and a path value that can't be read are 400s, in the error shape.
#[tokio::test]
async fn a_query_or_path_value_that_cant_be_read_answers_the_error_shape() {
    let server = TestServer::spawn(|_| {}).await;
    let (status, body) = get_json(format!("{}/api/workflows/runs?limit=many", server.base)).await;
    assert_eq!(status, 400);
    let message = body["message"].as_str().unwrap_or_default();
    assert!(
        message.starts_with("Failed to deserialize query string"),
        "{body}"
    );
    assert_eq!(body, error_body("invalid_request", message));

    // Not UTF-8 once decoded.
    let (status, body) = get_json(format!("{}/api/worktrees/%FF", server.base)).await;
    assert_eq!(status, 400);
    let message = body["message"].as_str().unwrap_or_default();
    assert!(message.starts_with("Invalid URL"), "{body}");
    assert_eq!(body, error_body("invalid_request", message));
}

/// Push without `[notifications.apns]`: a 501 with the code of its status.
#[tokio::test]
async fn push_not_configured_is_not_configured() {
    let server = TestServer::spawn(|_| {}).await;
    let (status, body) = post_json(
        format!("{}/api/push/devices", server.base),
        json!({"token": PUSH_TOKEN, "environment": "production"}),
    )
    .await;
    assert_eq!(status, 501);
    assert_eq!(
        body,
        error_body(
            "not_configured",
            "Apple push isn't configured: set [notifications.apns] in config.toml"
        )
    );
}

/// A change of the queue from another machine, on a server without a key, refused in front of
/// conductor's own route: the 401 `server_has_no_key`.
#[tokio::test]
async fn a_queue_change_from_another_machine_without_a_key_is_refused() {
    use axum::body::Body;
    use axum::extract::ConnectInfo;
    use axum::http::Request;
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    let tmp = TestDb::new();
    let conn = conductor_core::db::open_database(tmp.path()).unwrap();
    let app = checked_app_over(tmp.path(), conn);
    let mut request = Request::post("/api/queue/nope/close-as-fixed")
        .header("host", "localhost:3000")
        .header("content-type", "application/json")
        .body(Body::from("{}"))
        .unwrap();
    let other_machine: SocketAddr = "192.168.1.100:0".parse().unwrap();
    request.extensions_mut().insert(ConnectInfo(other_machine));
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), 401);
    assert_eq!(response.headers()["www-authenticate"], "Bearer");
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body, error_body(SERVER_HAS_NO_KEY, NO_KEY_MESSAGE));
}

// ── Bearer token ────────────────────────────────────────────────────────

const TEST_TOKEN: &str = "test-token-4026";

/// GET `path` on `base`, with `Authorization: Bearer <token>` when `token` is given.
async fn get_with_token(base: &str, path: &str, token: Option<&str>) -> reqwest::Response {
    let mut req = reqwest::Client::new().get(format!("{base}{path}"));
    if let Some(token) = token {
        req = req.bearer_auth(token);
    }
    req.send().await.unwrap()
}

async fn assert_unauthorized(resp: reqwest::Response) {
    assert_eq!(resp.status(), 401);
    assert_eq!(
        resp.headers()
            .get(reqwest::header::WWW_AUTHENTICATE)
            .and_then(|v| v.to_str().ok()),
        Some("Bearer")
    );
    assert!(resp.bytes().await.unwrap().is_empty());
}

#[tokio::test]
async fn token_guards_api_routes() {
    let server = TestServer::spawn_with_token(TEST_TOKEN).await;
    assert_unauthorized(get_with_token(&server.base, "/api/repos", None).await).await;
    assert_unauthorized(get_with_token(&server.base, "/api/repos", Some("wrong")).await).await;
    let resp = get_with_token(&server.base, "/api/repos", Some(TEST_TOKEN)).await;
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.unwrap();
    assert!(body.is_array());
}

#[tokio::test]
async fn token_guards_the_event_stream() {
    let server = TestServer::spawn_with_token(TEST_TOKEN).await;
    assert_unauthorized(get_with_token(&server.base, "/api/events", None).await).await;
    assert_unauthorized(get_with_token(&server.base, "/api/events", Some("wrong")).await).await;
    // Read the headers only: the stream stays open.
    let resp = get_with_token(&server.base, "/api/events", Some(TEST_TOKEN)).await;
    assert_eq!(resp.status(), 200);
    let content_type = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_string();
    assert!(
        content_type.starts_with("text/event-stream"),
        "{content_type}"
    );
    drop(resp);
}

#[tokio::test]
async fn token_leaves_health_open() {
    let server = TestServer::spawn_with_token(TEST_TOKEN).await;
    let resp = get_with_token(&server.base, "/health", None).await;
    assert_eq!(resp.status(), 200);
}

#[tokio::test]
async fn token_guards_the_openapi_document_and_the_fallback() {
    let server = TestServer::spawn_with_token(TEST_TOKEN).await;
    assert_unauthorized(get_with_token(&server.base, "/api/openapi.json", None).await).await;
    assert_unauthorized(get_with_token(&server.base, "/api/x", None).await).await;
    let resp = get_with_token(&server.base, "/api/x", Some(TEST_TOKEN)).await;
    assert_eq!(resp.status(), 404);
}

/// A server with an old token, stored as the key `server-token`, is never one without a key: a
/// request without a key, also a change from this machine, gets the empty 401, never
/// `server_has_no_key`. The token goes on working for reads and changes until it is revoked.
#[tokio::test]
async fn an_old_token_goes_on_working_as_a_key_and_never_counts_as_no_key() {
    let server = TestServer::spawn_with_token(TEST_TOKEN).await;
    let client = reqwest::Client::new();
    // A change the key check lets through gets the route's own answer: this run doesn't exist.
    let change = format!("{}/api/workflows/runs/nope/gate/approve", server.base);
    let post = |token: Option<&str>| {
        let mut req = client.post(&change).json(&json!({"step_id": "g1"}));
        if let Some(token) = token {
            req = req.bearer_auth(token);
        }
        req.send()
    };

    assert_unauthorized(get_with_token(&server.base, "/api/repos", None).await).await;
    assert_unauthorized(post(None).await.unwrap()).await;
    let resp = get_with_token(&server.base, "/api/repos", Some(TEST_TOKEN)).await;
    assert_eq!(resp.status(), 200);
    let resp = post(Some(TEST_TOKEN)).await.unwrap();
    assert_eq!(resp.status(), 404, "{}", resp.text().await.unwrap());

    conductor_core::test_helpers::revoke_key(&server.db_path, "server-token");
    assert_unauthorized(get_with_token(&server.base, "/api/repos", Some(TEST_TOKEN)).await).await;
    assert_unauthorized(post(Some(TEST_TOKEN)).await.unwrap()).await;
    assert_unauthorized(post(None).await.unwrap()).await;
}

// ── Cross-origin browser writes ─────────────────────────────────────────

/// A server whose queue is paused; returns it and the pause.
async fn spawn_paused() -> (TestServer, queue::QueuePause) {
    let server = TestServer::spawn(|conn| {
        queue::pause_queue(
            conn,
            &queue::PauseRequest {
                reason: Some("release".into()),
                ..Default::default()
            },
            // A pause without an end, so the time it starts at changes nothing the routes read.
            conductor_core::test_helpers::t0(),
        )
        .unwrap();
    })
    .await;
    let pause = queue::read_pause(&server.conn())
        .unwrap()
        .expect("seeded pause");
    (server, pause)
}

/// POST `body` as JSON to `path` on `server`, with the given extra headers.
async fn post_with_headers(
    server: &TestServer,
    path: &str,
    body: Value,
    headers: &[(&str, &str)],
) -> reqwest::Response {
    let mut req = reqwest::Client::new()
        .post(format!("{}{path}", server.base))
        .json(&body);
    for (name, value) in headers {
        req = req.header(*name, *value);
    }
    req.send().await.unwrap()
}

/// End the queue's pause on `server`, with the given extra headers.
async fn resume_with_headers(server: &TestServer, headers: &[(&str, &str)]) -> reqwest::Response {
    let mut req = reqwest::Client::new().delete(format!("{}/api/queue/pause", server.base));
    for (name, value) in headers {
        req = req.header(*name, *value);
    }
    req.send().await.unwrap()
}

/// A gate-approve path for the server's one seeded waiting run.
fn gate_approve_path(server: &TestServer) -> String {
    let run_id: String = server
        .conn()
        .query_row("SELECT id FROM workflow_runs", [], |r| r.get(0))
        .unwrap();
    format!("/api/workflows/runs/{run_id}/gate/approve")
}

/// Step `g1`'s status and gate feedback.
fn gate_row(server: &TestServer) -> (String, Option<String>) {
    server
        .conn()
        .query_row(
            "SELECT status, gate_feedback FROM workflow_run_steps WHERE id = 'g1'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap()
}

/// The two localhost origins the server allows.
fn allowed_origins(server: &TestServer) -> [String; 2] {
    [
        server.base.clone(),
        server.base.replace("127.0.0.1", "localhost"),
    ]
}

async fn assert_cross_origin_refused(resp: reqwest::Response) {
    assert_eq!(resp.status(), 403);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["code"], "foreign_origin", "{body}");
}

const FOREIGN_ORIGIN: (&str, &str) = ("origin", "https://example.com");
const CROSS_SITE: (&str, &str) = ("sec-fetch-site", "cross-site");

#[tokio::test]
async fn cross_origin_queue_resume_is_refused() {
    for header in [FOREIGN_ORIGIN, CROSS_SITE] {
        let (server, pause) = spawn_paused().await;
        let resp = resume_with_headers(&server, &[header]).await;
        assert_cross_origin_refused(resp).await;
        assert_eq!(
            queue::read_pause(&server.conn()).unwrap(),
            Some(pause),
            "{header:?}"
        );
    }
}

#[tokio::test]
async fn cross_origin_gate_approve_is_refused() {
    for header in [FOREIGN_ORIGIN, CROSS_SITE] {
        let server = TestServer::spawn(|conn| {
            seed_waiting_gate(conn);
        })
        .await;
        let path = gate_approve_path(&server);
        let body = json!({"step_id": "g1", "feedback": "a note"});
        let resp = post_with_headers(&server, &path, body, &[header]).await;
        assert_cross_origin_refused(resp).await;
        assert_eq!(
            gate_row(&server),
            ("waiting".to_string(), None),
            "{header:?}"
        );
    }
}

#[tokio::test]
async fn gate_approve_from_a_localhost_origin_or_no_origin_passes() {
    for origin in [Some(0), Some(1), None] {
        let server = TestServer::spawn(|conn| {
            seed_waiting_gate(conn);
        })
        .await;
        let path = gate_approve_path(&server);
        let origins = allowed_origins(&server);
        let headers: Vec<(&str, &str)> = origin
            .map(|i| vec![("origin", origins[i].as_str())])
            .unwrap_or_default();
        let body = json!({"step_id": "g1", "feedback": "a note"});
        let resp = post_with_headers(&server, &path, body, &headers).await;
        assert_eq!(resp.status(), 200, "{origin:?}");
        assert_eq!(
            gate_row(&server),
            ("completed".to_string(), Some("a note".to_string())),
            "{origin:?}"
        );
    }
}

#[tokio::test]
async fn same_origin_queue_resume_passes() {
    let (server, _) = spawn_paused().await;
    let origin = server.base.clone();
    let headers = [
        ("origin", origin.as_str()),
        ("sec-fetch-site", "same-origin"),
    ];
    let resp = resume_with_headers(&server, &headers).await;
    assert_eq!(resp.status(), 200);
    assert_eq!(queue::read_pause(&server.conn()).unwrap(), None);
}

#[tokio::test]
async fn cross_origin_reads_are_unaffected() {
    let server = TestServer::spawn(seed_repo_and_worktree).await;
    for path in ["/api/repos", "/api/queue"] {
        let resp = reqwest::Client::new()
            .get(format!("{}{path}", server.base))
            .header(FOREIGN_ORIGIN.0, FOREIGN_ORIGIN.1)
            .header(CROSS_SITE.0, CROSS_SITE.1)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200, "{path}");
    }
}

#[tokio::test]
async fn cross_origin_write_is_refused_with_the_right_token() {
    let server = TestServer::spawn_with_token(TEST_TOKEN).await;
    let resp = reqwest::Client::new()
        .delete(format!("{}/api/queue/pause", server.base))
        .bearer_auth(TEST_TOKEN)
        .header(CROSS_SITE.0, CROSS_SITE.1)
        .send()
        .await
        .unwrap();
    assert_cross_origin_refused(resp).await;
}

// ── Host names (#4051) ──────────────────────────────────────────────────

/// Routes that aren't the pool routes, which check the host on their own too.
const HOST_CHECKED_ROUTES: [&str; 3] = ["/api/repos", "/api/queue", "/api/pools"];

/// GET `path` on `server` under the host `host`, with the bearer `token` when given.
async fn get_under_host(
    server: &TestServer,
    path: &str,
    host: &str,
    token: Option<&str>,
) -> reqwest::Response {
    let mut req = reqwest::Client::new()
        .get(format!("{}{path}", server.base))
        .header("host", host);
    if let Some(token) = token {
        req = req.bearer_auth(token);
    }
    req.send().await.unwrap()
}

/// A DNS-rebound page reaches the server under its own name: every route refuses it, whether or
/// not a token is set.
#[tokio::test]
async fn a_foreign_host_is_refused_on_every_route() {
    let open = TestServer::spawn(|_| {}).await;
    let guarded = TestServer::spawn_with_token(TEST_TOKEN).await;
    for (server, token) in [(&open, None), (&guarded, Some(TEST_TOKEN))] {
        for path in HOST_CHECKED_ROUTES {
            let case = format!("{path} with token {token:?}");
            let resp = get_under_host(server, path, "evil.example", token).await;
            assert_eq!(resp.status(), 403, "{case}");
            let body: Value = resp.json().await.unwrap();
            assert_eq!(body["code"], "foreign_host", "{case}: {body}");
            let message = body["message"].as_str().unwrap();
            assert!(message.contains("evil.example"), "{case}: {message}");
            assert!(message.contains("`[server] hosts`"), "{case}: {message}");
        }
    }
}

#[tokio::test]
async fn listed_hosts_are_answered() {
    const LISTED: &str = "mac.example.ts.net";
    let server = TestServer::spawn_with_hosts(&[LISTED], DefaultCaller::Person).await;
    let port = server.base.rsplit(':').next().unwrap().to_string();
    for host in [
        format!("localhost:{port}"),
        format!("127.0.0.1:{port}"),
        LISTED.to_string(),
    ] {
        for path in HOST_CHECKED_ROUTES {
            let resp = get_under_host(&server, path, &host, None).await;
            assert_eq!(resp.status(), 200, "{path} under {host}");
        }
    }
}

/// CORS stays outermost: a browser's preflight gets its answer without the token.
#[tokio::test]
async fn a_cors_preflight_from_localhost_needs_no_token() {
    let server = TestServer::spawn_with_token(TEST_TOKEN).await;
    let origin = server.base.replace("127.0.0.1", "localhost");
    let resp = reqwest::Client::new()
        .request(
            reqwest::Method::OPTIONS,
            format!("{}/api/repos", server.base),
        )
        .header("origin", &origin)
        .header("access-control-request-method", "GET")
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success(), "{}", resp.status());
    assert_eq!(
        resp.headers()
            .get("access-control-allow-origin")
            .and_then(|v| v.to_str().ok()),
        Some(origin.as_str())
    );
}

// ---------------------------------------------------------------------------------------
// Apple push devices (#4045)
// ---------------------------------------------------------------------------------------

const PUSH_TOKEN: &str = "a1b2c3d4e5f60718293a4b5c6d7e8f90a1b2c3d4e5f60718293a4b5c6d7e8f90";

/// A server with `[notifications.apns]` set. The key isn't read by the device routes.
async fn push_server() -> TestServer {
    let mut config = Config::default();
    config.notifications.apns = Some(conductor_core::config::ApnsConfig {
        key_path: "/nonexistent/AuthKey_KEYID12345.p8".into(),
        key_id: "KEYID12345".into(),
        team_id: "TEAMID1234".into(),
        bundle_id: "com.example.conductor".into(),
    });
    TestServer::spawn_with_config(config).await
}

async fn delete_status(url: String) -> u16 {
    reqwest::Client::new()
        .delete(url)
        .send()
        .await
        .unwrap()
        .status()
        .as_u16()
}

#[tokio::test]
async fn push_device_routes_answer_501_without_apple_push_configured() {
    let server = TestServer::spawn(|_| {}).await;
    let (status, body) = post_json(
        format!("{}/api/push/devices", server.base),
        json!({"token": PUSH_TOKEN, "environment": "production"}),
    )
    .await;
    assert_eq!(status, 501, "{body}");
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .contains("[notifications.apns]"),
        "{body}"
    );
    let url = format!("{}/api/push/devices/{PUSH_TOKEN}", server.base);
    assert_eq!(delete_status(url).await, 501);
    assert!(conductor_core::push_devices::list(&server.conn())
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn push_device_is_registered_with_both_kinds_by_default_and_replaced_when_registered_again() {
    let server = push_server().await;
    let url = format!("{}/api/push/devices", server.base);
    let (status, body) = post_json(
        url.clone(),
        json!({"token": PUSH_TOKEN, "environment": "development", "server_ref": "home"}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["token"], PUSH_TOKEN);
    assert_eq!(body["environment"], "development");
    assert_eq!(body["kinds"], json!(["needs_you", "idle"]));
    assert_eq!(body["server_ref"], "home");
    let created_at = body["created_at"].clone();

    let (status, body) = post_json(
        url,
        json!({"token": PUSH_TOKEN, "environment": "production", "kinds": ["idle"]}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["environment"], "production");
    assert_eq!(body["kinds"], json!(["idle"]));
    assert!(body.get("server_ref").is_none(), "{body}");
    assert_eq!(body["created_at"], created_at);

    let devices = conductor_core::push_devices::list(&server.conn()).unwrap();
    assert_eq!(devices.len(), 1);
    assert_eq!(devices[0].kinds, ["idle"]);
}

#[tokio::test]
async fn push_device_with_empty_kinds_is_stored() {
    let server = push_server().await;
    let (status, body) = post_json(
        format!("{}/api/push/devices", server.base),
        json!({"token": PUSH_TOKEN, "environment": "production", "kinds": []}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["kinds"], json!([]));
}

#[tokio::test]
async fn push_device_with_an_unknown_kind_or_a_long_server_ref_is_refused_with_422() {
    let server = push_server().await;
    let url = format!("{}/api/push/devices", server.base);
    let (status, body) = post_json(
        url.clone(),
        json!({"token": PUSH_TOKEN, "environment": "production", "kinds": ["idle", "queue_done"]}),
    )
    .await;
    assert_eq!(status, 422, "{body}");
    assert!(
        body["error"].as_str().unwrap().contains("queue_done"),
        "{body}"
    );
    let (status, body) = post_json(
        url.clone(),
        json!({"token": PUSH_TOKEN, "environment": "production", "server_ref": "x".repeat(65)}),
    )
    .await;
    assert_eq!(status, 422, "{body}");
    let (status, body) =
        post_json(url, json!({"token": PUSH_TOKEN, "environment": "staging"})).await;
    assert_eq!(status, 422, "{body}");
    assert!(conductor_core::push_devices::list(&server.conn())
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn push_device_is_removed_and_removing_an_unknown_token_is_no_error() {
    let server = push_server().await;
    let (status, _) = post_json(
        format!("{}/api/push/devices", server.base),
        json!({"token": PUSH_TOKEN, "environment": "production"}),
    )
    .await;
    assert_eq!(status, 200);
    let url = format!("{}/api/push/devices/{PUSH_TOKEN}", server.base);
    assert_eq!(delete_status(url.clone()).await, 204);
    assert!(conductor_core::push_devices::list(&server.conn())
        .unwrap()
        .is_empty());
    assert_eq!(delete_status(url).await, 204);
}

// ── Compression (#4505) ──────────────────────────────────────────────

/// Thirty agent runs: a list of several KB.
fn seed_many_agent_runs(conn: &Connection) {
    seed_repo_and_worktree(conn);
    let mgr = AgentManager::new(conn);
    for i in 0..30 {
        let prompt = format!("prompt {i}: {}", "fix the thing ".repeat(8));
        mgr.create_run(Some("w1"), &prompt, None).unwrap();
    }
}

/// With `Accept-Encoding: gzip` a large list comes gzipped, and unpacked it is the very answer a
/// client without the header gets, which has no `Content-Encoding`.
#[tokio::test]
async fn a_large_list_is_gzipped_for_a_client_that_asks() {
    let server = TestServer::spawn(seed_many_agent_runs).await;
    let client = raw_client();
    let url = format!("{}/api/agent/runs", server.base);

    let (plain_encoding, plain) = get_raw(&client, &url, false).await;
    assert_eq!(plain_encoding, None);
    assert!(plain.len() >= 1024, "a large list: {} bytes", plain.len());
    assert_eq!(
        serde_json::from_slice::<Value>(&plain)
            .unwrap()
            .as_array()
            .unwrap()
            .len(),
        30
    );

    let (encoding, gzipped) = get_raw(&client, &url, true).await;
    assert_eq!(encoding.as_deref(), Some("gzip"));
    assert!(
        gzipped.len() < plain.len(),
        "{} >= {}",
        gzipped.len(),
        plain.len()
    );
    assert_eq!(gunzip(&gzipped), plain.to_vec());
}

/// An answer below 1 KB is sent as it is, even to a client that asks for gzip, and so is any
/// answer to a client that doesn't ask.
#[tokio::test]
async fn a_small_answer_or_a_client_that_does_not_ask_gets_no_encoding() {
    let server = TestServer::spawn(seed_agent_run).await;
    let client = raw_client();

    let small = format!("{}/api/agent/runs", server.base);
    let (encoding, body) = get_raw(&client, &small, true).await;
    assert!(body.len() < 1024, "a small answer: {} bytes", body.len());
    assert_eq!(encoding, None);
    serde_json::from_slice::<Value>(&body).unwrap();

    let (encoding, _) = get_raw(&client, &small, false).await;
    assert_eq!(encoding, None);
}

/// A client that accepts gzip gets the event stream uncompressed, and an event at once.
#[tokio::test]
async fn an_event_reaches_a_gzip_client_at_once_and_uncompressed() {
    let server = TestServer::spawn(|conn| {
        seed_check_run(conn, "running");
    })
    .await;
    let runs = format!("{}/api/workflows/runs", server.base);
    let (_, list) = get_json(runs.clone()).await;
    let run_id = list[0]["id"].as_str().unwrap();

    let mut stream = raw_client()
        .get(format!("{}/api/events", server.base))
        .header("accept-encoding", "gzip")
        .send()
        .await
        .unwrap();
    assert_eq!(stream.status(), 200);
    let content_type = stream.headers()["content-type"].to_str().unwrap();
    assert!(
        content_type.starts_with("text/event-stream"),
        "{content_type}"
    );
    assert!(stream.headers().get("content-encoding").is_none());

    let (status, _) = post_json(format!("{runs}/{run_id}/cancel"), json!({})).await;
    assert_eq!(status, 200);

    // gzip would hold a small event back until it had enough to compress, or the stream ended.
    let chunk = tokio::time::timeout(std::time::Duration::from_secs(5), stream.chunk())
        .await
        .expect("the event arrives at once")
        .unwrap()
        .unwrap();
    let text = String::from_utf8(chunk.to_vec()).expect("plain text, not gzip");
    assert!(
        text.contains("event: workflow_run_status_changed"),
        "{text}"
    );
}

/// The timings count an answer's size before compression, so their numbers stay comparable.
#[tokio::test]
async fn timings_count_the_size_before_compression() {
    let server = TestServer::spawn(seed_many_agent_runs).await;
    let client = raw_client();
    let url = format!("{}/api/agent/runs", server.base);

    let (encoding, gzipped) = get_raw(&client, &url, true).await;
    assert_eq!(encoding.as_deref(), Some("gzip"));
    let plain = gunzip(&gzipped);
    assert!(gzipped.len() < plain.len());

    let report = timings_when(&client, &server.base, |r| {
        route_entry(r, "/api/agent/runs", "GET").is_some()
    })
    .await;
    let entry =
        route_entry(&report, "/api/agent/runs", "GET").unwrap_or_else(|| panic!("{report}"));
    assert_eq!(entry["count"], 1, "{entry}");
    assert_eq!(entry["max_bytes"], plain.len() as u64, "{entry}");
}

/// The statements that opening a connection to `db` runs: the limits of #4497 leave them out.
fn statements_to_open(db: &Path) -> u64 {
    let sink = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    conductor_core::db::with_statement_sink(&sink, || {
        conductor_core::db::open_database(db).unwrap();
    });
    sink.load(std::sync::atomic::Ordering::Relaxed)
}

/// The statements that one `GET path` runs, less those of opening its connection, on a fresh
/// server over the database that `seed` makes. `route` is the template the timings report has.
/// The server has no key, and the reads come from this machine, so a key's bookkeeping isn't
/// counted.
async fn statements_of(path: &str, route: &str, seed: impl Fn(&Connection)) -> u64 {
    let server = TestServer::spawn_without_key(seed).await;
    let client = reqwest::Client::new();
    let resp = client
        .get(format!("{}{path}", server.base))
        .send()
        .await
        .unwrap();
    let status = resp.status();
    let body = resp.text().await.unwrap();
    assert_eq!(status, 200, "{path}: {body}");
    let report = timings_when(&client, &server.base, |r| {
        route_entry(r, route, "GET").is_some()
    })
    .await;
    let entry = route_entry(&report, route, "GET").unwrap_or_else(|| panic!("{report}"));
    assert_eq!(entry["count"], 1, "{entry}");
    let total = entry["max_statements"].as_u64().unwrap();
    let open = statements_to_open(&server.db_path);
    total
        .checked_sub(open)
        .unwrap_or_else(|| panic!("{route}: {total} statements, {open} to open"))
}

/// The milestone `1.2.0` of `alpha` with `tickets` merged tickets, each the same: a ticket run
/// with a child run that waited for a place in the `agent` pool, a run that failed at a `call
/// workflow` step whose child run failed, with nothing running after it until the merge run, and
/// a failed start. Each ticket blocks the next.
fn seed_milestone_report(conn: &Connection, tickets: usize) {
    use chrono::Duration;
    use conductor_core::test_helpers::{insert_blocks_edge, insert_test_repo, insert_test_wf_run};

    insert_test_repo(conn, "r1", "alpha", "/tmp/count-report");
    let start = utc("2026-01-10T10:00:00Z");
    type Time = chrono::DateTime<chrono::Utc>;
    let child_of = |child: &str, parent: &str, status: &str, from: Time, to: Time| {
        insert_test_wf_run(conn, child, "review-pr", status, None);
        conn.execute(
            "UPDATE workflow_runs SET parent_workflow_run_id = ?1, started_at = ?2, \
             ended_at = ?3 WHERE id = ?4",
            rusqlite::params![parent, from.to_rfc3339(), to.to_rfc3339(), child],
        )
        .unwrap();
    };
    let step = |id: &str, run: &str, name: &str, role: &str, status: &str, from: Time, to: Time| {
        queue::insert_timed_step(conn, id, run, name, role, status, from, Some(to));
    };
    let mut previous: Option<String> = None;
    for i in 0..tickets {
        let label = (i + 1).to_string();
        let queued = start + Duration::minutes(100 * i as i64);
        let at = |min: i64| queued + Duration::minutes(min);
        queue::insert_merged_ticket(conn, "r1", &label, "release/1.2.0", queued);
        let ticket = TicketSyncer::new(conn)
            .get_by_source_id("r1", &label)
            .unwrap()
            .id;

        let (run, child) = (format!("run-{label}"), format!("child-{label}"));
        child_of(&child, &run, "completed", at(15), at(25));
        let (review, lint) = (format!("{run}-review"), format!("{child}-lint"));
        step(
            &review,
            &run,
            "review",
            "workflow",
            "completed",
            at(15),
            at(25),
        );
        step(&lint, &child, "lint", "actor", "completed", at(15), at(20));
        let waited = Some(at(22));
        queue::insert_run_wait(conn, &child, None, "pool", "agent", at(20), waited);

        let failed = format!("failed-{label}");
        let failed_child = format!("failed-child-{label}");
        let worktree = format!("wt-{label}");
        let (from, to) = (at(31), at(33));
        let workflow = "ticket-to-pr";
        queue::insert_queue_run(
            conn,
            &failed,
            &worktree,
            &ticket,
            workflow,
            "failed",
            from,
            Some(to),
        );
        child_of(&failed_child, &failed, "failed", from, to);
        let review = format!("{failed}-review");
        step(&review, &failed, "review", "workflow", "failed", from, to);
        conn.execute(
            "UPDATE workflow_run_steps SET child_run_id = ?1 WHERE id = ?2",
            [&failed_child, &review],
        )
        .unwrap();
        let lint = format!("{failed_child}-lint");
        step(&lint, &failed_child, "lint", "actor", "failed", from, to);

        queue::insert_attempt(conn, &queue::item_id(&label), at(35), Some("no worktree"));
        if let Some(previous) = previous.replace(ticket.clone()) {
            insert_blocks_edge(conn, &previous, &ticket);
        }
    }
    queue::insert_hold_log(
        conn,
        start + Duration::minutes(5),
        start + Duration::minutes(8),
    );
}

#[tokio::test]
async fn the_milestone_report_runs_the_same_few_statements_for_any_number_of_tickets() {
    let path = "/api/queue/milestone-report?milestone=1.2.0&repo=alpha";
    let route = "/api/queue/milestone-report";
    let mut counts = Vec::new();
    for tickets in [5, 50] {
        let count = statements_of(path, route, |conn| seed_milestone_report(conn, tickets)).await;
        counts.push(count);
    }
    // 30, and the one that reads the pause rows (#4700).
    assert!(counts[0] <= 31, "{counts:?}");
    assert_eq!(counts[0], counts[1], "5 and 50 tickets: {counts:?}");
}

/// `repos` GitHub repos `repo1`, … and a Jira one, each synced just now, and the milestones of
/// `repo1`: `1.2.0` with `tickets` tickets numbered from 2, after ticket 1 in `1.1.0`. Each ticket
/// has two labels and two blockers, one in another repo and one with an error, and is a part of
/// the umbrella `repo1#1`; the ticket sync knows every other one. The second repo's tickets come
/// from its issue source.
fn seed_milestones(conn: &Connection, repos: usize, tickets: u64) {
    use conductor_core::issue_source::IssueSourceManager;
    use conductor_core::test_helpers::make_ticket;

    let now = chrono::Utc::now().to_rfc3339();
    let sources = IssueSourceManager::new(conn);
    for i in 1..=repos {
        let (id, slug) = (format!("r{i}"), format!("repo{i}"));
        conn.execute(
            "INSERT INTO repos (id, slug, local_path, remote_url, workspace_dir, created_at) \
             VALUES (?1, ?2, ?3, ?4, '/tmp/ws', '2026-01-01T00:00:00Z')",
            rusqlite::params![
                id,
                slug,
                format!("/tmp/{slug}"),
                format!("https://github.com/o/{slug}.git")
            ],
        )
        .unwrap();
        if i == 2 {
            let config = r#"{"owner": "o", "repo": "repo2"}"#;
            sources.add(&id, "github", config, &slug).unwrap();
        }
        conn.execute(
            "INSERT INTO milestone_syncs (repo_id, github_repo, synced_at, attempted_at) \
             VALUES (?1, ?2, ?3, ?3)",
            rusqlite::params![id, format!("o/{slug}"), now],
        )
        .unwrap();
    }
    conn.execute(
        "INSERT INTO repos (id, slug, local_path, remote_url, workspace_dir, created_at) \
         VALUES ('rj', 'jira', '/tmp/jira', '', '/tmp/ws', '2026-01-01T00:00:00Z')",
        [],
    )
    .unwrap();
    let jira = r#"{"jql": "project = X", "url": "https://x.example"}"#;
    sources.add("rj", "jira", jira, "jira").unwrap();

    for (number, title) in [(1, "1.1.0"), (2, "1.2.0")] {
        conn.execute(
            "INSERT INTO milestones (repo_id, number, title, description, url) \
             VALUES ('r1', ?1, ?2, 'About it', 'https://github.com/o/repo1/milestone/1')",
            rusqlite::params![number, title],
        )
        .unwrap();
    }
    let labels = r#"[{"name":"bug","color":"d73a4a"},{"name":"queue","color":null}]"#;
    for number in 1..=tickets + 1 {
        let (milestone, umbrella, part_of) = match number {
            1 => (1, true, None),
            _ => (2, false, Some("o/repo1#1")),
        };
        conn.execute(
            "INSERT INTO milestone_tickets (repo_id, number, milestone_number, title, body, url, \
             state, labels, umbrella, part_of) \
             VALUES ('r1', ?1, ?2, ?3, 'The body', ?4, 'open', ?5, ?6, ?7)",
            rusqlite::params![
                number,
                milestone,
                format!("Ticket {number}"),
                format!("https://github.com/o/repo1/issues/{number}"),
                labels,
                umbrella,
                part_of
            ],
        )
        .unwrap();
        for (position, (reference, state, error)) in [
            ("o/repo2#7", "open", None),
            ("unreadable link", "unknown", Some("no access")),
        ]
        .into_iter()
        .enumerate()
        {
            conn.execute(
                "INSERT INTO milestone_ticket_blockers (repo_id, ticket_number, reference, \
                 position, github_repo, number, title, state, milestone, error) \
                 VALUES ('r1', ?1, ?2, ?3, 'o/repo2', 7, 'A blocker', ?4, '1.1.0', ?5)",
                rusqlite::params![number, reference, position, state, error],
            )
            .unwrap();
        }
        if number % 2 == 1 {
            let ticket = make_ticket(&number.to_string(), "synced");
            TicketSyncer::new(conn)
                .upsert_tickets("r1", &[ticket])
                .unwrap();
        }
    }
}

#[tokio::test]
async fn the_milestones_run_the_same_few_statements_for_any_number_of_tickets_and_repos() {
    let route = "/api/milestones";
    let mut counts = Vec::new();
    for (repos, tickets) in [(3, 5), (3, 50), (1, 5)] {
        let count = statements_of(route, route, |conn| seed_milestones(conn, repos, tickets)).await;
        counts.push(count);
    }
    assert!(counts[0] <= 20, "{counts:?}");
    assert_eq!(counts[0], counts[1], "5 and 50 tickets: {counts:?}");
    assert_eq!(counts[0], counts[2], "3 repos and 1: {counts:?}");
}

#[tokio::test]
async fn a_milestone_ticket_runs_the_same_few_statements_for_any_number_of_other_tickets() {
    let path = "/api/milestones/ticket?repo=repo1&number=1";
    let route = "/api/milestones/ticket";
    let mut counts = Vec::new();
    for tickets in [5, 50] {
        let count = statements_of(path, route, |conn| seed_milestones(conn, 3, tickets)).await;
        counts.push(count);
    }
    assert!(counts[0] <= 20, "{counts:?}");
    assert_eq!(counts[0], counts[1], "5 and 50 other tickets: {counts:?}");
}
