use std::collections::BTreeSet;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use conductor_core::agent::{AgentManager, FeedbackOption, FeedbackRequestParams, FeedbackType};
use conductor_core::config::Config;
use conductor_core::repo::RepoManager;
use conductor_core::tickets::TicketSyncer;
use rusqlite::Connection;
use serde_json::{json, Value};
use tokio::sync::{Mutex, RwLock};

use conductor_web::config::WebConfig;
use conductor_web::events::EventBus;
use conductor_web::fallback::app_router;
use conductor_web::state::AppState;

/// Spawn a test server on a random port and return the base URL.
async fn spawn_test_server() -> String {
    spawn_test_server_with_setup(|_| {}).await
}

/// Spawn a test server with a DB setup callback invoked after migrations.
async fn spawn_test_server_with_setup(setup: impl Fn(&Connection)) -> String {
    TestServer::spawn(setup).await.base
}

/// A running test server and the database it serves.
struct TestServer {
    base: String,
    db_path: PathBuf,
}

impl TestServer {
    /// Uses a file-backed SQLite database so that `db_path` on `AppState` points to a
    /// live file — routes that open their own connection inside `spawn_blocking` will
    /// see the same data as the shared `db` handle.
    async fn spawn(setup: impl Fn(&Connection)) -> Self {
        let tmp = tempfile::NamedTempFile::new().expect("create temp db");
        let db_path = tmp.path().to_path_buf();
        let conn = conductor_core::db::open_database(&db_path).expect("open temp db");
        setup(&conn);

        let state = AppState {
            db: Arc::new(Mutex::new(conn)),
            config: Arc::new(RwLock::new(Config::default())),
            web_config: Arc::new(RwLock::new(WebConfig::default())),
            events: EventBus::new(64),
            db_path: db_path.clone(),
            workflow_done_notify: None,
            opened_sessions: Default::default(),
        };

        let app = app_router().with_state(state);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            // Keep `tmp` alive for the lifetime of the server so the temp file is not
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

#[tokio::test]
async fn test_list_repos_empty() {
    let base = spawn_test_server().await;
    let resp = reqwest::get(format!("{base}/api/repos")).await.unwrap();
    assert_eq!(resp.status(), 200);
    let body: Vec<serde_json::Value> = resp.json().await.unwrap();
    assert!(body.is_empty());
}

#[tokio::test]
async fn test_create_and_list_repo() {
    let base = spawn_test_server().await;
    let client = reqwest::Client::new();

    // Create a repo
    let resp = client
        .post(format!("{base}/api/repos"))
        .json(&serde_json::json!({
            "remote_url": "https://github.com/test/repo.git",
            "slug": "test-repo",
            "local_path": "/tmp/test-repo"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 201);
    let repo: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(repo["slug"], "test-repo");
    assert_eq!(repo["remote_url"], "https://github.com/test/repo.git");
    assert!(!repo["id"].as_str().unwrap().is_empty());

    // List repos
    let repos: Vec<serde_json::Value> = client
        .get(format!("{base}/api/repos"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(repos.len(), 1);
    assert_eq!(repos[0]["slug"], "test-repo");
}

#[tokio::test]
async fn test_create_repo_slug_inferred() {
    let base = spawn_test_server().await;
    let client = reqwest::Client::new();

    let resp = client
        .post(format!("{base}/api/repos"))
        .json(&serde_json::json!({
            "remote_url": "https://github.com/org/my-project.git",
            "local_path": "/tmp/my-project"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 201);
    let repo: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(repo["slug"], "my-project");
}

#[tokio::test]
async fn test_create_duplicate_repo_409() {
    let base = spawn_test_server().await;
    let client = reqwest::Client::new();

    let body = serde_json::json!({
        "remote_url": "https://github.com/test/dup.git",
        "slug": "dup",
        "local_path": "/tmp/dup"
    });

    let resp = client
        .post(format!("{base}/api/repos"))
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 201);

    let resp = client
        .post(format!("{base}/api/repos"))
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 409);
}

#[tokio::test]
async fn test_delete_repo() {
    let base = spawn_test_server().await;
    let client = reqwest::Client::new();

    // Create
    let resp = client
        .post(format!("{base}/api/repos"))
        .json(&serde_json::json!({
            "remote_url": "https://github.com/test/del.git",
            "slug": "del",
            "local_path": "/tmp/del"
        }))
        .send()
        .await
        .unwrap();
    let repo: serde_json::Value = resp.json().await.unwrap();
    let id = repo["id"].as_str().unwrap();

    // Delete
    let resp = client
        .delete(format!("{base}/api/repos/{id}"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 204);

    // Confirm empty
    let repos: Vec<serde_json::Value> = client
        .get(format!("{base}/api/repos"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(repos.is_empty());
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
    assert_eq!(body["error"], "no such API route: GET /api/notifications");
}

#[tokio::test]
async fn test_root_returns_plain_404() {
    let base = spawn_test_server().await;

    let resp = reqwest::get(format!("{base}/")).await.unwrap();
    assert_eq!(resp.status(), 404);
    assert_eq!(resp.text().await.unwrap(), "");
}

#[tokio::test]
async fn test_delete_nonexistent_repo_404() {
    let base = spawn_test_server().await;
    let client = reqwest::Client::new();

    let resp = client
        .delete(format!("{base}/api/repos/nonexistent-id"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 404);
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

// --- Flat GET /api/worktrees tests ---

fn seed_two_repos_with_worktrees(conn: &Connection) {
    conn.execute(
        "INSERT INTO repos (id, slug, local_path, remote_url, workspace_dir, created_at) \
         VALUES ('ra', 'repo-a', '/tmp/a', 'https://github.com/test/a.git', '/tmp/ws-a', '2024-01-01T00:00:00Z')",
        [],
    ).unwrap();
    conn.execute(
        "INSERT INTO repos (id, slug, local_path, remote_url, workspace_dir, created_at) \
         VALUES ('rb', 'repo-b', '/tmp/b', 'https://github.com/test/b.git', '/tmp/ws-b', '2024-01-01T00:00:00Z')",
        [],
    ).unwrap();
    conn.execute(
        "INSERT INTO worktrees (id, repo_id, slug, branch, path, status, created_at) \
         VALUES ('wa1', 'ra', 'feat-one', 'feat/one', '/tmp/ws-a/feat-one', 'active', '2024-01-01T00:00:00Z')",
        [],
    ).unwrap();
    conn.execute(
        "INSERT INTO worktrees (id, repo_id, slug, branch, path, status, created_at) \
         VALUES ('wb1', 'rb', 'feat-two', 'feat/two', '/tmp/ws-b/feat-two', 'active', '2024-01-01T00:00:00Z')",
        [],
    ).unwrap();
    conn.execute(
        "INSERT INTO worktrees (id, repo_id, slug, branch, path, status, created_at, completed_at) \
         VALUES ('wb2', 'rb', 'feat-done', 'feat/done', '/tmp/ws-b/feat-done', 'merged', '2024-01-01T00:00:00Z', '2024-02-01T00:00:00Z')",
        [],
    ).unwrap();
}

#[tokio::test]
async fn test_flat_list_worktrees_empty() {
    let base = spawn_test_server().await;
    let resp = reqwest::get(format!("{base}/api/worktrees")).await.unwrap();
    assert_eq!(resp.status(), 200);
    let body: Vec<serde_json::Value> = resp.json().await.unwrap();
    assert!(body.is_empty());
}

#[tokio::test]
async fn test_flat_list_worktrees_with_data() {
    let base = spawn_test_server_with_setup(seed_two_repos_with_worktrees).await;
    let client = reqwest::Client::new();

    let resp = client
        .get(format!("{base}/api/worktrees"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: Vec<serde_json::Value> = resp.json().await.unwrap();
    // Only active worktrees by default (2 active, 1 merged)
    assert_eq!(body.len(), 2);
    let slugs: Vec<&str> = body.iter().map(|w| w["slug"].as_str().unwrap()).collect();
    assert!(slugs.contains(&"feat-one"));
    assert!(slugs.contains(&"feat-two"));
    // repo_ids should differ — worktrees come from two different repos
    let repo_ids: std::collections::HashSet<&str> = body
        .iter()
        .map(|w| w["repo_id"].as_str().unwrap())
        .collect();
    assert_eq!(repo_ids.len(), 2);
}

#[tokio::test]
async fn test_flat_list_worktrees_default_hides_completed() {
    let base = spawn_test_server_with_setup(seed_worktrees_with_completed).await;
    let client = reqwest::Client::new();

    let resp = client
        .get(format!("{base}/api/worktrees"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: Vec<serde_json::Value> = resp.json().await.unwrap();
    assert_eq!(body.len(), 1);
    assert_eq!(body[0]["slug"], "feat-active");
}

#[tokio::test]
async fn test_flat_list_worktrees_show_completed_true() {
    let base = spawn_test_server_with_setup(seed_worktrees_with_completed).await;
    let client = reqwest::Client::new();

    let resp = client
        .get(format!("{base}/api/worktrees?show_completed=true"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: Vec<serde_json::Value> = resp.json().await.unwrap();
    assert_eq!(body.len(), 3);
}

#[tokio::test]
async fn test_list_tickets_empty() {
    let base = spawn_test_server().await;
    let client = reqwest::Client::new();

    // Create a repo
    let resp = client
        .post(format!("{base}/api/repos"))
        .json(&serde_json::json!({
            "remote_url": "https://github.com/test/tix.git",
            "slug": "tix",
            "local_path": "/tmp/tix"
        }))
        .send()
        .await
        .unwrap();
    let repo: serde_json::Value = resp.json().await.unwrap();
    let repo_id = repo["id"].as_str().unwrap();

    let resp = client
        .get(format!("{base}/api/repos/{repo_id}/tickets"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert!(body["tickets"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn test_list_all_tickets_empty() {
    let base = spawn_test_server().await;
    let resp = reqwest::get(format!("{base}/api/tickets")).await.unwrap();
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert!(body["tickets"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn test_ticket_detail_empty() {
    let base = spawn_test_server().await;
    let client = reqwest::Client::new();

    // Call detail for a ticket with no agent runs or linked worktrees
    let resp = client
        .get(format!("{base}/api/tickets/nonexistent-id"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert!(body["agent_totals"].is_null());
    assert_eq!(body["worktrees"].as_array().unwrap().len(), 0);
}

// --- Issue Source tests ---

/// Helper: create a repo and return (repo_id, base_url)
async fn create_test_repo(base: &str, slug: &str) -> String {
    let client = reqwest::Client::new();
    let resp = client
        .post(format!("{base}/api/repos"))
        .json(&serde_json::json!({
            "remote_url": format!("https://github.com/test/{slug}.git"),
            "slug": slug,
            "local_path": format!("/tmp/{slug}")
        }))
        .send()
        .await
        .unwrap();
    let repo: serde_json::Value = resp.json().await.unwrap();
    repo["id"].as_str().unwrap().to_string()
}

#[tokio::test]
async fn test_list_issue_sources_empty() {
    let base = spawn_test_server().await;
    let repo_id = create_test_repo(&base, "src-empty").await;
    let client = reqwest::Client::new();

    let resp = client
        .get(format!("{base}/api/repos/{repo_id}/sources"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let sources: Vec<serde_json::Value> = resp.json().await.unwrap();
    assert!(sources.is_empty());
}

#[tokio::test]
async fn test_create_github_source_auto_infer() {
    let base = spawn_test_server().await;
    let repo_id = create_test_repo(&base, "gh-infer").await;
    let client = reqwest::Client::new();

    // Create without config_json — should auto-infer from remote URL
    let resp = client
        .post(format!("{base}/api/repos/{repo_id}/sources"))
        .json(&serde_json::json!({
            "source_type": "github"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 201);
    let source: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(source["source_type"], "github");

    // Verify config was auto-inferred
    let config: serde_json::Value =
        serde_json::from_str(source["config_json"].as_str().unwrap()).unwrap();
    assert_eq!(config["owner"], "test");
    assert_eq!(config["repo"], "gh-infer");
}

#[tokio::test]
async fn test_create_github_source_explicit_config() {
    let base = spawn_test_server().await;
    let repo_id = create_test_repo(&base, "gh-explicit").await;
    let client = reqwest::Client::new();

    let resp = client
        .post(format!("{base}/api/repos/{repo_id}/sources"))
        .json(&serde_json::json!({
            "source_type": "github",
            "config_json": "{\"owner\":\"custom\",\"repo\":\"project\"}"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 201);
    let source: serde_json::Value = resp.json().await.unwrap();
    let config: serde_json::Value =
        serde_json::from_str(source["config_json"].as_str().unwrap()).unwrap();
    assert_eq!(config["owner"], "custom");
    assert_eq!(config["repo"], "project");
}

#[tokio::test]
async fn test_create_jira_source() {
    let base = spawn_test_server().await;
    let repo_id = create_test_repo(&base, "jira-src").await;
    let client = reqwest::Client::new();

    let resp = client
        .post(format!("{base}/api/repos/{repo_id}/sources"))
        .json(&serde_json::json!({
            "source_type": "jira",
            "config_json": "{\"jql\":\"project = TEST\",\"url\":\"https://jira.example.com\"}"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 201);
    let source: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(source["source_type"], "jira");
}

#[tokio::test]
async fn test_create_jira_source_requires_config() {
    let base = spawn_test_server().await;
    let repo_id = create_test_repo(&base, "jira-noconfig").await;
    let client = reqwest::Client::new();

    let resp = client
        .post(format!("{base}/api/repos/{repo_id}/sources"))
        .json(&serde_json::json!({
            "source_type": "jira"
        }))
        .send()
        .await
        .unwrap();
    // Should fail — Jira requires config_json
    assert!(resp.status().is_client_error() || resp.status().is_server_error());
}

#[tokio::test]
async fn test_create_duplicate_source_409() {
    let base = spawn_test_server().await;
    let repo_id = create_test_repo(&base, "dup-src").await;
    let client = reqwest::Client::new();

    // First GitHub source
    let resp = client
        .post(format!("{base}/api/repos/{repo_id}/sources"))
        .json(&serde_json::json!({ "source_type": "github" }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 201);

    // Duplicate should fail with 409
    let resp = client
        .post(format!("{base}/api/repos/{repo_id}/sources"))
        .json(&serde_json::json!({ "source_type": "github" }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 409);
}

#[tokio::test]
async fn test_delete_issue_source() {
    let base = spawn_test_server().await;
    let repo_id = create_test_repo(&base, "del-src").await;
    let client = reqwest::Client::new();

    // Create
    let resp = client
        .post(format!("{base}/api/repos/{repo_id}/sources"))
        .json(&serde_json::json!({ "source_type": "github" }))
        .send()
        .await
        .unwrap();
    let source: serde_json::Value = resp.json().await.unwrap();
    let source_id = source["id"].as_str().unwrap();

    // Delete
    let resp = client
        .delete(format!("{base}/api/repos/{repo_id}/sources/{source_id}"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 204);

    // Confirm empty
    let sources: Vec<serde_json::Value> = client
        .get(format!("{base}/api/repos/{repo_id}/sources"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(sources.is_empty());
}

#[tokio::test]
async fn test_both_source_types_allowed() {
    let base = spawn_test_server().await;
    let repo_id = create_test_repo(&base, "both-src").await;
    let client = reqwest::Client::new();

    // Add GitHub
    let resp = client
        .post(format!("{base}/api/repos/{repo_id}/sources"))
        .json(&serde_json::json!({ "source_type": "github" }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 201);

    // Add Jira
    let resp = client
        .post(format!("{base}/api/repos/{repo_id}/sources"))
        .json(&serde_json::json!({
            "source_type": "jira",
            "config_json": "{\"jql\":\"project = X\",\"url\":\"https://j.example.com\"}"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 201);

    // List should have 2
    let sources: Vec<serde_json::Value> = client
        .get(format!("{base}/api/repos/{repo_id}/sources"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(sources.len(), 2);
}

// ── Repo-scoped agent cross-repo isolation tests ──────────────────────

/// Shared setup for cross-repo IDOR tests: spawns a server with one repo + one
/// agent run, then returns (base_url, repo_id, run_id).
async fn setup_repo_agent_run() -> (String, String, String) {
    use conductor_core::agent::AgentManager;
    use conductor_core::config::Config;
    use conductor_core::repo::RepoManager;

    let base = spawn_test_server_with_setup(|conn| {
        let config = Config::default();
        let repo_mgr = RepoManager::new(conn, &config);
        let repo = repo_mgr
            .register(
                "repo-a",
                "/tmp/repo-a",
                "https://github.com/test/a.git",
                None,
            )
            .unwrap();
        let mgr = AgentManager::new(conn);
        mgr.create_repo_run(&repo.id, "test prompt", None).unwrap();
    })
    .await;

    let client = reqwest::Client::new();

    let repos: Vec<serde_json::Value> = client
        .get(format!("{base}/api/repos"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let repo_id = repos[0]["id"].as_str().unwrap().to_string();

    let runs: Vec<serde_json::Value> = client
        .get(format!("{base}/api/repos/{repo_id}/agent/runs"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(runs.len(), 1);
    let run_id = runs[0]["id"].as_str().unwrap().to_string();

    (base, repo_id, run_id)
}

#[tokio::test]
async fn test_stop_repo_agent_rejects_wrong_repo_id() {
    let (base, _repo_id, run_id) = setup_repo_agent_run().await;
    let client = reqwest::Client::new();

    let resp = client
        .post(format!(
            "{base}/api/repos/nonexistent-repo/agent/{run_id}/stop"
        ))
        .send()
        .await
        .unwrap();
    assert!(
        resp.status().is_client_error() || resp.status().is_server_error(),
        "cross-repo stop should be rejected, got {}",
        resp.status()
    );
}

#[tokio::test]
async fn test_repo_agent_events_rejects_wrong_repo_id() {
    let (base, _repo_id, run_id) = setup_repo_agent_run().await;
    let client = reqwest::Client::new();

    let resp = client
        .get(format!(
            "{base}/api/repos/nonexistent-repo/agent/{run_id}/events"
        ))
        .send()
        .await
        .unwrap();
    assert!(
        resp.status().is_client_error() || resp.status().is_server_error(),
        "cross-repo events should be rejected, got {}",
        resp.status()
    );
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

/// Seed a worktree agent run with `subprocess_pid` set to a non-existent PID.
/// This exercises the `subprocess_pid=Some` branch in `cancel_agent_blocking`
/// without spawning a real process — the PID is safely out of range on all
/// supported platforms, so `cancel_subprocess` returns immediately after the
/// failed SIGTERM attempt.
fn seed_agent_run_with_subprocess_pid(conn: &Connection) {
    seed_repo_and_worktree(conn);
    let mgr = AgentManager::new(conn);
    let run = mgr.create_run(Some("w1"), "test prompt", None).unwrap();
    // Use a PID that definitely does not exist (far above any realistic pid_max).
    mgr.update_run_subprocess_pid(&run.id, 999_999_999).unwrap();
}

fn seed_test_repo(conn: &Connection) -> conductor_core::repo::Repo {
    let config = Config::default();
    let repo_mgr = RepoManager::new(conn, &config);
    repo_mgr
        .register(
            "test-repo",
            "/tmp/repo",
            "https://github.com/test/repo.git",
            None,
        )
        .unwrap()
}

fn seed_repo_agent_run(conn: &Connection) {
    let repo = seed_test_repo(conn);
    AgentManager::new(conn)
        .create_repo_run(&repo.id, "repo prompt", None)
        .unwrap();
}

/// Seed a repo agent run with `subprocess_pid` set to a non-existent PID.
/// See `seed_agent_run_with_subprocess_pid` for rationale.
fn seed_repo_agent_run_with_subprocess_pid(conn: &Connection) {
    let repo = seed_test_repo(conn);
    let mgr = AgentManager::new(conn);
    let run = mgr.create_repo_run(&repo.id, "repo prompt", None).unwrap();
    mgr.update_run_subprocess_pid(&run.id, 999_999_999).unwrap();
}

// ── Agent read/query route tests ──────────────────────────────────────

#[tokio::test]
async fn test_list_agent_runs_empty() {
    let base = spawn_test_server_with_setup(seed_repo_and_worktree).await;
    let resp = reqwest::get(format!("{base}/api/worktrees/w1/agent-runs"))
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: Vec<serde_json::Value> = resp.json().await.unwrap();
    assert!(body.is_empty());
}

/// Fetch the first agent run ID for worktree w1 from the API.
async fn fetch_run_id(base: &str) -> String {
    let runs: Vec<serde_json::Value> = reqwest::get(format!("{base}/api/worktrees/w1/agent-runs"))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    runs[0]["id"].as_str().unwrap().to_string()
}

#[tokio::test]
async fn test_list_agent_runs_with_data() {
    let base = spawn_test_server_with_setup(seed_agent_run).await;
    let resp = reqwest::get(format!("{base}/api/worktrees/w1/agent-runs"))
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: Vec<serde_json::Value> = resp.json().await.unwrap();
    assert_eq!(body.len(), 1);
}

#[tokio::test]
async fn test_latest_run_none() {
    let base = spawn_test_server_with_setup(seed_repo_and_worktree).await;
    let resp = reqwest::get(format!("{base}/api/worktrees/w1/agent/latest"))
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert!(body.is_null());
}

#[tokio::test]
async fn test_latest_run_with_data() {
    let base = spawn_test_server_with_setup(seed_agent_run).await;
    let resp = reqwest::get(format!("{base}/api/worktrees/w1/agent/latest"))
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert!(body.is_object());
    assert!(body["id"].is_string());
}

#[tokio::test]
async fn test_latest_runs_by_worktree() {
    let base = spawn_test_server().await;
    let resp = reqwest::get(format!("{base}/api/agent/latest-runs"))
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert!(body.is_object());
    assert_eq!(body.as_object().unwrap().len(), 0);
}

#[tokio::test]
async fn test_latest_runs_by_worktree_for_repo() {
    let base = spawn_test_server_with_setup(seed_agent_run).await;
    let resp = reqwest::get(format!("{base}/api/repos/r1/agent/latest-runs"))
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert!(body.is_object());
    assert_eq!(body.as_object().unwrap().len(), 1);
}

#[tokio::test]
async fn test_ticket_totals_empty() {
    let base = spawn_test_server().await;
    let resp = reqwest::get(format!("{base}/api/agent/ticket-totals"))
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert!(body.is_object());
    assert_eq!(body.as_object().unwrap().len(), 0);
}

#[tokio::test]
async fn test_ticket_totals_for_repo() {
    let base = spawn_test_server_with_setup(seed_repo_and_worktree).await;
    let resp = reqwest::get(format!("{base}/api/repos/r1/agent/ticket-totals"))
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert!(body.is_object());
}

#[tokio::test]
async fn test_get_agent_prompt_no_ticket() {
    let base = spawn_test_server_with_setup(seed_repo_and_worktree).await;
    let resp = reqwest::get(format!("{base}/api/worktrees/w1/agent/prompt"))
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["prompt"], "");
}

#[tokio::test]
async fn test_get_events_empty() {
    let base = spawn_test_server_with_setup(seed_repo_and_worktree).await;
    let resp = reqwest::get(format!("{base}/api/worktrees/w1/agent/events"))
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: Vec<serde_json::Value> = resp.json().await.unwrap();
    assert!(body.is_empty());
}

#[tokio::test]
async fn test_get_run_events_empty() {
    let base = spawn_test_server_with_setup(seed_agent_run).await;
    let run_id = fetch_run_id(&base).await;
    let resp = reqwest::get(format!(
        "{base}/api/worktrees/w1/agent/runs/{run_id}/events"
    ))
    .await
    .unwrap();
    assert_eq!(resp.status(), 200);
    let body: Vec<serde_json::Value> = resp.json().await.unwrap();
    assert!(body.is_empty());
}

#[tokio::test]
async fn test_list_child_runs_empty() {
    let base = spawn_test_server_with_setup(seed_agent_run).await;
    let run_id = fetch_run_id(&base).await;
    let resp = reqwest::get(format!(
        "{base}/api/worktrees/w1/agent/runs/{run_id}/children"
    ))
    .await
    .unwrap();
    assert_eq!(resp.status(), 200);
    let body: Vec<serde_json::Value> = resp.json().await.unwrap();
    assert!(body.is_empty());
}

#[tokio::test]
async fn test_get_run_tree() {
    let base = spawn_test_server_with_setup(seed_agent_run).await;
    let run_id = fetch_run_id(&base).await;
    let resp = reqwest::get(format!("{base}/api/worktrees/w1/agent/runs/{run_id}/tree"))
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: Vec<serde_json::Value> = resp.json().await.unwrap();
    assert_eq!(body.len(), 1); // root run only
}

#[tokio::test]
async fn test_get_run_tree_totals() {
    let base = spawn_test_server_with_setup(seed_agent_run).await;
    let run_id = fetch_run_id(&base).await;
    let resp = reqwest::get(format!(
        "{base}/api/worktrees/w1/agent/runs/{run_id}/tree-totals"
    ))
    .await
    .unwrap();
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert!(body.is_object());
}

#[tokio::test]
async fn test_list_created_issues_empty() {
    let base = spawn_test_server_with_setup(seed_repo_and_worktree).await;
    let resp = reqwest::get(format!("{base}/api/worktrees/w1/agent/created-issues"))
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: Vec<serde_json::Value> = resp.json().await.unwrap();
    assert!(body.is_empty());
}

#[tokio::test]
async fn test_list_repo_agent_runs_empty() {
    let base = spawn_test_server_with_setup(seed_repo_and_worktree).await;
    let resp = reqwest::get(format!("{base}/api/repos/r1/agent/runs"))
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: Vec<serde_json::Value> = resp.json().await.unwrap();
    assert!(body.is_empty());
}

#[tokio::test]
async fn test_list_repo_agent_runs_with_data() {
    let base = spawn_test_server_with_setup(seed_repo_agent_run).await;
    // Get repo id
    let repos: Vec<serde_json::Value> = reqwest::get(format!("{base}/api/repos"))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let repo_id = repos[0]["id"].as_str().unwrap();
    let resp = reqwest::get(format!("{base}/api/repos/{repo_id}/agent/runs"))
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: Vec<serde_json::Value> = resp.json().await.unwrap();
    assert_eq!(body.len(), 1);
}

// ── Agent error/IDOR tests ───────────────────────────────────────────

#[tokio::test]
async fn test_stop_repo_agent_nonexistent_run() {
    let base = spawn_test_server_with_setup(seed_repo_and_worktree).await;
    let client = reqwest::Client::new();
    let resp = client
        .post(format!("{base}/api/repos/r1/agent/bad-id/stop"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 400);
}

#[tokio::test]
async fn test_repo_agent_events_nonexistent_run() {
    let base = spawn_test_server_with_setup(seed_repo_and_worktree).await;
    let resp = reqwest::get(format!("{base}/api/repos/r1/agent/bad-id/events"))
        .await
        .unwrap();
    assert_eq!(resp.status(), 400);
}

// ── Agent feedback route tests ───────────────────────────────────────

#[tokio::test]
async fn test_get_pending_feedback_none() {
    let base = spawn_test_server_with_setup(seed_repo_and_worktree).await;
    let resp = reqwest::get(format!("{base}/api/worktrees/w1/agent/feedback"))
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert!(body.is_null());
}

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

#[tokio::test]
async fn test_dismiss_feedback_nonexistent() {
    let base = spawn_test_server_with_setup(seed_repo_and_worktree).await;
    let client = reqwest::Client::new();
    let resp = client
        .post(format!(
            "{base}/api/worktrees/w1/agent/feedback/bad-id/dismiss"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 404);
}

#[tokio::test]
async fn test_list_run_feedback_empty() {
    let base = spawn_test_server_with_setup(seed_agent_run).await;
    // Get the run id
    let runs: Vec<serde_json::Value> = reqwest::get(format!("{base}/api/worktrees/w1/agent/runs"))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let run_id = runs[0]["id"].as_str().unwrap();
    let resp = reqwest::get(format!(
        "{base}/api/worktrees/w1/agent/runs/{run_id}/feedback"
    ))
    .await
    .unwrap();
    assert_eq!(resp.status(), 200);
    let body: Vec<serde_json::Value> = resp.json().await.unwrap();
    assert!(body.is_empty());
}

// ── Restart agent route tests ────────────────────────────────────────

fn seed_failed_agent_run(conn: &Connection) {
    seed_repo_and_worktree(conn);
    let mgr = AgentManager::new(conn);
    let run = mgr
        .create_run(Some("w1"), "test prompt", Some("feat-test"))
        .unwrap();
    mgr.update_run_failed(&run.id, "crashed").unwrap();
}

#[tokio::test]
async fn test_restart_agent_unknown_run() {
    let base = spawn_test_server_with_setup(seed_repo_and_worktree).await;
    let client = reqwest::Client::new();
    let resp = client
        .post(format!(
            "{base}/api/worktrees/w1/agent/runs/nonexistent-id/restart"
        ))
        .send()
        .await
        .unwrap();
    // Unknown run_id → error from restart_run
    assert!(resp.status().is_client_error() || resp.status().is_server_error());
}

#[tokio::test]
async fn test_restart_agent_rejects_active_run() {
    let base = spawn_test_server_with_setup(seed_agent_run).await;
    let client = reqwest::Client::new();
    let run_id = fetch_run_id(&base).await;

    let resp = client
        .post(format!(
            "{base}/api/worktrees/w1/agent/runs/{run_id}/restart"
        ))
        .send()
        .await
        .unwrap();
    // Active run → cannot restart
    assert!(resp.status().is_client_error() || resp.status().is_server_error());
}

#[tokio::test]
async fn test_restart_agent_wrong_worktree_id() {
    let base = spawn_test_server_with_setup(seed_failed_agent_run).await;
    let client = reqwest::Client::new();
    let run_id = fetch_run_id(&base).await;

    // Use a different worktree_id than the one the run belongs to
    let resp = client
        .post(format!(
            "{base}/api/worktrees/wrong-wt/agent/runs/{run_id}/restart"
        ))
        .send()
        .await
        .unwrap();
    // IDOR guard → error
    assert!(resp.status().is_client_error() || resp.status().is_server_error());
}

// ── Orchestrate agent route tests ────────────────────────────────────

/// POST /api/worktrees/{id}/agent/orchestrate with an unknown worktree ID must
/// return a 4xx error (worktree not found).
#[tokio::test]
async fn test_orchestrate_agent_unknown_worktree_404() {
    let base = spawn_test_server().await;
    let client = reqwest::Client::new();
    let resp = client
        .post(format!(
            "{base}/api/worktrees/nonexistent-wt/agent/orchestrate"
        ))
        .json(&serde_json::json!({
            "prompt": "do something"
        }))
        .send()
        .await
        .unwrap();
    assert!(
        resp.status().is_client_error(),
        "expected 4xx for unknown worktree, got {}",
        resp.status()
    );
}

/// POST /api/worktrees/{id}/agent/orchestrate while an agent is already active
/// must return a 4xx (conflict / agent already running).
#[tokio::test]
async fn test_orchestrate_agent_already_running_409() {
    let base = spawn_test_server_with_setup(seed_agent_run).await;
    let client = reqwest::Client::new();
    let resp = client
        .post(format!("{base}/api/worktrees/w1/agent/orchestrate"))
        .json(&serde_json::json!({
            "prompt": "do something"
        }))
        .send()
        .await
        .unwrap();
    assert!(
        resp.status().is_client_error(),
        "expected 4xx when agent already running, got {}",
        resp.status()
    );
}

// ── Model config route tests ─────────────────────────────────────────

#[tokio::test]
async fn test_get_global_model_default() {
    let base = spawn_test_server().await;
    let resp = reqwest::get(format!("{base}/api/config/model"))
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert!(body["model"].is_null());
}

#[tokio::test]
async fn test_list_known_models() {
    let base = spawn_test_server().await;
    let resp = reqwest::get(format!("{base}/api/config/known-models"))
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: Vec<serde_json::Value> = resp.json().await.unwrap();
    assert!(!body.is_empty());
    // Each model should have id and alias fields
    assert!(body[0]["id"].is_string());
    assert!(body[0]["alias"].is_string());
}

#[tokio::test]
async fn test_suggest_model() {
    let base = spawn_test_server().await;
    let client = reqwest::Client::new();
    let resp = client
        .post(format!("{base}/api/config/suggest-model"))
        .json(&serde_json::json!({ "prompt": "fix a bug" }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert!(body["suggested"].is_string());
}

#[tokio::test]
async fn test_patch_global_model_set_and_clear() {
    let base = spawn_test_server().await;
    let client = reqwest::Client::new();

    // Set a model
    let resp = client
        .patch(format!("{base}/api/config/model"))
        .json(&serde_json::json!({ "model": "claude-sonnet-4-20250514" }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["model"], "claude-sonnet-4-20250514");

    // Clear the model by sending null
    let resp = client
        .patch(format!("{base}/api/config/model"))
        .json(&serde_json::json!({ "model": null }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert!(body["model"].is_null());
}

// ── Stop agent (worktree-scoped) tests ──────────────────────────────

#[tokio::test]
async fn test_stop_agent_happy_path() {
    let base = spawn_test_server_with_setup(seed_agent_run).await;
    let client = reqwest::Client::new();
    let run_id = fetch_run_id(&base).await;

    // Verify the run is active before stopping
    let runs: Vec<serde_json::Value> = reqwest::get(format!("{base}/api/worktrees/w1/agent-runs"))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(runs[0]["status"], "running");

    // Stop the agent
    let resp = client
        .post(format!("{base}/api/worktrees/w1/agent/stop"))
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        200,
        "stop_agent should succeed for active run"
    );

    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["id"], run_id);
    assert_eq!(
        body["status"], "cancelled",
        "run should be marked cancelled"
    );
}

#[tokio::test]
async fn test_stop_agent_already_stopped() {
    let base = spawn_test_server_with_setup(seed_agent_run).await;
    let client = reqwest::Client::new();

    // First stop succeeds
    let resp = client
        .post(format!("{base}/api/worktrees/w1/agent/stop"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);

    // Second stop should fail (not running)
    let resp = client
        .post(format!("{base}/api/worktrees/w1/agent/stop"))
        .send()
        .await
        .unwrap();
    assert!(
        resp.status().is_client_error() || resp.status().is_server_error(),
        "stopping an already-cancelled run should error"
    );
}

// ── Stop repo agent helpers ─────────────────────────────────────────

/// Fetch the first repo ID and its first agent run ID from the API.
async fn fetch_repo_and_run_id(base: &str) -> (String, String) {
    let repos: Vec<serde_json::Value> = reqwest::get(format!("{base}/api/repos"))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let repo_id = repos[0]["id"].as_str().unwrap().to_string();

    let runs: Vec<serde_json::Value> =
        reqwest::get(format!("{base}/api/repos/{repo_id}/agent/runs"))
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
    let run_id = runs[0]["id"].as_str().unwrap().to_string();
    (repo_id, run_id)
}

// ── Stop repo agent happy-path tests ────────────────────────────────

#[tokio::test]
async fn test_stop_repo_agent_happy_path() {
    let base = spawn_test_server_with_setup(seed_repo_agent_run).await;
    let client = reqwest::Client::new();
    let (repo_id, run_id) = fetch_repo_and_run_id(&base).await;

    // Stop the repo agent
    let resp = client
        .post(format!("{base}/api/repos/{repo_id}/agent/{run_id}/stop"))
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        200,
        "stop_repo_agent should succeed for active run"
    );

    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["id"], run_id);
    assert_eq!(
        body["status"], "cancelled",
        "run should be marked cancelled"
    );
}

#[tokio::test]
async fn test_stop_repo_agent_already_stopped() {
    let base = spawn_test_server_with_setup(seed_repo_agent_run).await;
    let client = reqwest::Client::new();
    let (repo_id, run_id) = fetch_repo_and_run_id(&base).await;

    // First stop succeeds
    let resp = client
        .post(format!("{base}/api/repos/{repo_id}/agent/{run_id}/stop"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);

    // Second stop should fail
    let resp = client
        .post(format!("{base}/api/repos/{repo_id}/agent/{run_id}/stop"))
        .send()
        .await
        .unwrap();
    assert!(
        resp.status().is_client_error() || resp.status().is_server_error(),
        "stopping an already-cancelled run should error"
    );
}

// ── Stop agent / repo-agent with subprocess_pid set ─────────────────────────

#[tokio::test]
async fn test_stop_agent_with_subprocess_pid() {
    // The seeded run has subprocess_pid = 999_999_999 (non-existent PID).
    // This exercises the subprocess_pid=Some branch in cancel_agent_blocking;
    // cancel_subprocess returns quickly after the failed SIGTERM to a non-existent group.
    let base = spawn_test_server_with_setup(seed_agent_run_with_subprocess_pid).await;
    let client = reqwest::Client::new();

    let resp = client
        .post(format!("{base}/api/worktrees/w1/agent/stop"))
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        200,
        "stop_agent should succeed even when subprocess_pid points to a non-existent PID"
    );

    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(
        body["status"], "cancelled",
        "run should be marked cancelled regardless of subprocess kill outcome"
    );
}

#[tokio::test]
async fn test_stop_repo_agent_with_subprocess_pid() {
    let base = spawn_test_server_with_setup(seed_repo_agent_run_with_subprocess_pid).await;
    let client = reqwest::Client::new();
    let (repo_id, run_id) = fetch_repo_and_run_id(&base).await;

    let resp = client
        .post(format!("{base}/api/repos/{repo_id}/agent/{run_id}/stop"))
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        200,
        "stop_repo_agent should succeed even when subprocess_pid points to a non-existent PID"
    );

    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(
        body["status"], "cancelled",
        "run should be marked cancelled regardless of subprocess kill outcome"
    );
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
    "plan",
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
];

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

#[tokio::test]
async fn contract_health() {
    let server = TestServer::spawn(|_| {}).await;
    let (status, body) = get_json(format!("{}/health", server.base)).await;
    assert_eq!(status, 200);
    assert_keys(&body, &[&["status", "version", "built_at"]]);
    assert_eq!(body["status"], "ok");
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
    assert_keys(&body, &[&["error"]]);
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

#[tokio::test]
async fn contract_workflow_run_list() {
    let server = TestServer::spawn(|conn| {
        let run_id = seed_check_run(conn, "running");
        seed_check_step(conn, &run_id, "running");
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
            WORKFLOW_RUN_KEYS,
            &[
                "active_steps",
                "repo_slug",
                "worktree_slug",
                "total_steps",
                "current_step",
                "current_step_name",
                "current_iteration",
            ],
        ],
    );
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
    assert_keys(&run["active_steps"][0], &[STEP_KEYS]);

    let (status, completed) = get_json(format!("{url}?status=completed")).await;
    assert_eq!((status, completed), (200, json!([])));
}

#[tokio::test]
async fn contract_workflow_run_detail_and_steps() {
    let server = TestServer::spawn(|conn| {
        let run_id = seed_check_run(conn, "running");
        seed_check_step(conn, &run_id, "running");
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
    assert_keys(&run, &[WORKFLOW_RUN_KEYS]);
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
    assert_keys(&steps[1], &[STEP_KEYS]);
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
            "data": {"run_id": run_id, "worktree_id": "w1", "status": "cancelled"},
        })
    );

    let (status, _) = post_json(format!("{runs}/nope/cancel"), json!({})).await;
    assert_eq!(status, 404);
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

    // A completed run can't be resumed.
    let (status, body) = post_json(format!("{runs}/{run_id}/resume"), json!({})).await;
    assert_eq!(status, 500);
    assert!(
        body["error"].as_str().unwrap().contains("completed"),
        "{body}"
    );
    let (status, _) = post_json(format!("{runs}/nope/resume"), json!({})).await;
    assert_eq!(status, 404);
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
        let (status, body) = post_json(url, json!({"feedback": "a note"})).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body, json!({"status": answer, "step_id": "g1"}));
        let row: (String, Option<String>) = server
            .conn()
            .query_row(
                "SELECT status, gate_feedback FROM workflow_run_steps WHERE id = 'g1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(row, (stored.to_string(), Some("a note".to_string())));
    }
}

conductor_core::isolate_test_home!();
