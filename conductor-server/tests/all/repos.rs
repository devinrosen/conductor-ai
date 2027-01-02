//! Adding and removing repos over the API (#4586): each answer of `GET /api/repos`, its
//! `removal`, `DELETE`, `POST`, `GET /api/repos/adding` and the GitHub routes, the refusals, the
//! key rules, `repos_changed`, and that no request waits for a clone or `gh` while holding the
//! server's database lock.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::Request;
use conductor_core::config::Config;
use conductor_core::github::DiscoveredRepo;
use conductor_core::repo::{GithubDirectory, GithubOwners};
use conductor_core::test_helpers::{
    bare_remote_with_commit, insert_test_repo, make_machine_key, make_person_key, StubGithub,
    StubTicketFetch, TestDb,
};
use conductor_server::auth::{with_auth, KeyCheck, NO_KEY_MESSAGE, SERVER_HAS_NO_KEY};
use conductor_server::events::ConductorEvent;
use conductor_server::fallback::app_router;
use conductor_server::state::AppState;
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tokio::sync::broadcast;
use tower::ServiceExt;

const LOCALHOST: &str = "127.0.0.1:4000";

/// A server over a database file of its own, whose workspace root is in a temp folder.
struct Server {
    _db: TestDb,
    dir: tempfile::TempDir,
    state: AppState,
    /// The `Authorization` of a request that brings none of its own: a person key's, or none on
    /// a server [`Server::without_key`].
    auth: Option<String>,
}

impl Server {
    fn new() -> Self {
        Self::with(|state| state)
    }

    /// A server that has never had a key, whose requests go as they were sent.
    fn without_key() -> Self {
        Self::build(|state| state, false)
    }

    /// A server whose state `change` gives; a ticket sync and the GitHub routes never run `gh`.
    fn with(change: impl FnOnce(AppState) -> AppState) -> Self {
        Self::build(change, true)
    }

    fn build(change: impl FnOnce(AppState) -> AppState, key: bool) -> Self {
        let db = TestDb::new();
        let dir = tempfile::tempdir().unwrap();
        let db_path = db.path().to_path_buf();
        let conn = conductor_core::db::open_database(&db_path).unwrap();
        let auth = key.then(|| format!("Bearer {}", make_person_key(&db_path, "test")));
        let mut config = Config::default();
        config.general.workspace_root = dir.path().join("ws");
        let state = AppState::new(conn, config, db_path, 64)
            .with_ticket_fetch(Arc::new(StubTicketFetch::default()))
            .with_github(Arc::new(StubGithub::default()));
        Server {
            _db: db,
            dir,
            state: change(state),
            auth,
        }
    }

    fn db_path(&self) -> PathBuf {
        self.state.db_path.clone()
    }

    fn conn(&self) -> rusqlite::Connection {
        conductor_core::db::open_database(&self.db_path()).unwrap()
    }

    fn workspace(&self) -> PathBuf {
        self.dir.path().join("ws")
    }

    /// The status and JSON body of `method path` with `body`, from this machine, with `auth` as
    /// the `Authorization`, or the server's own when not given. An empty body reads as `null`.
    async fn send(
        &self,
        method: &str,
        path: &str,
        body: Option<Value>,
        auth: Option<&str>,
    ) -> (u16, Value) {
        self.send_from(LOCALHOST, method, path, body, auth).await
    }

    /// [`Server::send`] from the machine `peer`.
    async fn send_from(
        &self,
        peer: &str,
        method: &str,
        path: &str,
        body: Option<Value>,
        auth: Option<&str>,
    ) -> (u16, Value) {
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .header("host", LOCALHOST)
            .header("content-type", "application/json");
        if let Some(auth) = auth.or(self.auth.as_deref()) {
            request = request.header("authorization", auth);
        }
        let mut request = request
            .body(body.map_or_else(Body::empty, |b| Body::from(b.to_string())))
            .unwrap();
        let peer: SocketAddr = peer.parse().unwrap();
        request.extensions_mut().insert(ConnectInfo(peer));
        let keys = KeyCheck::open(&self.db_path()).unwrap();
        let app = with_auth(app_router(), keys).with_state(self.state.clone());
        let response = app.oneshot(request).await.unwrap();
        let status = response.status().as_u16();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, value)
    }

    async fn get(&self, path: &str) -> (u16, Value) {
        self.send("GET", path, None, None).await
    }

    async fn post(&self, path: &str, body: Value) -> (u16, Value) {
        self.send("POST", path, Some(body), None).await
    }

    async fn delete(&self, path: &str) -> (u16, Value) {
        self.send("DELETE", path, None, None).await
    }

    /// `GET /api/repos/adding`'s list, once `done` holds of it, for up to 30 seconds.
    async fn adding_when(&self, done: impl Fn(&[Value]) -> bool) -> Vec<Value> {
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        loop {
            let (status, body) = self.get("/api/repos/adding").await;
            assert_eq!(status, 200, "{body}");
            let adding = body["adding"].as_array().unwrap().clone();
            if done(&adding) {
                return adding;
            }
            assert!(std::time::Instant::now() < deadline, "{adding:?}");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    fn slugs(&self) -> Vec<String> {
        let conn = self.conn();
        let mut stmt = conn
            .prepare("SELECT slug FROM repos ORDER BY slug")
            .unwrap();
        stmt.query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }
}

/// The `repos_changed` events received so far.
fn repos_changed(events: &mut broadcast::Receiver<ConductorEvent>) -> usize {
    let mut n = 0;
    while let Ok(event) = events.try_recv() {
        if event.event_name() == "repos_changed" {
            n += 1;
        }
    }
    n
}

/// `body`'s code and message.
fn code_and_message(body: &Value) -> (&str, &str) {
    (
        body["code"].as_str().unwrap_or_default(),
        body["message"].as_str().unwrap_or_default(),
    )
}

#[tokio::test]
async fn the_list_says_whether_a_repo_has_workflows_and_its_unfinished_items() {
    let server = Server::new();
    let checkout = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(checkout.path().join(".conductor/workflows")).unwrap();
    std::fs::write(checkout.path().join(".conductor/workflows/ship.wf"), "").unwrap();
    {
        let conn = server.conn();
        insert_test_repo(&conn, "r1", "my-app", checkout.path().to_str().unwrap());
        insert_test_repo(&conn, "r2", "plain", "/nonexistent/plain");
        conductor_core::queue::insert_item(&conn, "r1", "41");
        conductor_core::queue::insert_item(&conn, "r1", "42");
    }
    let (status, body) = server.get("/api/repos").await;
    assert_eq!(status, 200, "{body}");
    let repos = body.as_array().unwrap();
    assert_eq!(repos[0]["id"], "r1");
    assert_eq!(repos[0]["slug"], "my-app");
    assert_eq!(repos[0]["has_workflows"], true);
    assert_eq!(repos[0]["unfinished_queue_items"], 2);
    assert_eq!(repos[1]["slug"], "plain");
    assert_eq!(repos[1]["has_workflows"], false);
    assert_eq!(repos[1]["unfinished_queue_items"], 0);
}

#[tokio::test]
async fn a_repo_in_use_shows_its_blockers_and_its_removal_is_refused_with_them() {
    let server = Server::new();
    let item = {
        let conn = server.conn();
        insert_test_repo(&conn, "r1", "my-app", "/nonexistent/my-app");
        conductor_core::queue::insert_item(&conn, "r1", "41")
    };
    let blockers =
        json!([{"kind": "queue_item", "id": item, "ticket": "my-app#41", "state": "pending"}]);

    let (status, body) = server.get("/api/repos/r1/removal").await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        body,
        json!({
            "repo_id": "r1", "slug": "my-app", "private": null,
            "deletes": {"tickets": 1, "worktrees": 0, "workflow_runs": 0, "agent_runs": 0},
            "blockers": blockers,
        })
    );

    let mut events = server.state.events.subscribe();
    let (status, body) = server.delete("/api/repos/r1").await;
    assert_eq!(status, 409, "{body}");
    let message = "my-app is in use: queue item my-app#41 (pending). Let them finish or cancel \
                   them, then remove the repo.";
    assert_eq!(code_and_message(&body), ("repo_in_use", message));
    assert_eq!(body["blockers"], blockers);
    assert_eq!(server.slugs(), ["my-app"]);
    assert_eq!(repos_changed(&mut events), 0);
}

#[tokio::test]
async fn a_free_repo_is_removed_with_what_went_with_it_and_an_unknown_one_is_not_found() {
    let server = Server::new();
    {
        let conn = server.conn();
        insert_test_repo(&conn, "r1", "my-app", "/nonexistent/my-app");
        let item = conductor_core::queue::insert_item(&conn, "r1", "41");
        conductor_core::queue::edit_item(&conn, &item, |i| {
            i.state = conductor_core::queue::QueueState::Merged;
        })
        .unwrap();
    }
    let removal = json!({
        "repo_id": "r1", "slug": "my-app", "private": null,
        "deletes": {"tickets": 1, "worktrees": 0, "workflow_runs": 0, "agent_runs": 0},
        "blockers": [],
    });
    let (status, body) = server.get("/api/repos/r1/removal").await;
    assert_eq!((status, body), (200, removal.clone()));

    let mut events = server.state.events.subscribe();
    let (status, body) = server.delete("/api/repos/r1").await;
    assert_eq!((status, body), (200, removal));
    assert!(server.slugs().is_empty());
    assert_eq!(repos_changed(&mut events), 1);

    for (method, path) in [
        ("GET", "/api/repos/r1/removal"),
        ("DELETE", "/api/repos/r1"),
    ] {
        let (status, body) = server.send(method, path, None, None).await;
        assert_eq!(status, 404, "{method} {path}: {body}");
        assert_eq!(body["code"], "not_found", "{method} {path}");
    }
}

/// A directory that answers as `StubGithub` and notes whether the server's database lock was
/// free while it was asked.
struct LockWatchingGithub {
    inner: StubGithub,
    db: Arc<tokio::sync::Mutex<rusqlite::Connection>>,
    lock_was_free: Arc<AtomicBool>,
}

impl GithubDirectory for LockWatchingGithub {
    fn owners(&self) -> conductor_core::error::Result<GithubOwners> {
        self.lock_was_free
            .store(self.db.try_lock().is_ok(), Ordering::SeqCst);
        self.inner.owners()
    }

    fn repos(
        &self,
        owner: Option<&str>,
        limit: usize,
    ) -> conductor_core::error::Result<Vec<DiscoveredRepo>> {
        self.lock_was_free
            .store(self.db.try_lock().is_ok(), Ordering::SeqCst);
        self.inner.repos(owner, limit)
    }
}

fn discovered(n: usize) -> DiscoveredRepo {
    DiscoveredRepo {
        name: format!("app-{n}"),
        full_name: format!("acme/app-{n}"),
        description: if n == 0 {
            String::new()
        } else {
            format!("app {n}")
        },
        clone_url: format!("https://github.com/acme/app-{n}"),
        ssh_url: format!("git@github.com:acme/app-{n}.git"),
        default_branch: "main".into(),
        private: n == 0,
    }
}

#[tokio::test]
async fn the_github_routes_answer_the_owners_and_repos_with_the_registered_ones() {
    let lock_was_free = Arc::new(AtomicBool::new(false));
    let free = lock_was_free.clone();
    let server = Server::with(move |state| {
        let github = LockWatchingGithub {
            inner: StubGithub {
                owners: GithubOwners {
                    account: "sam".into(),
                    organizations: vec!["acme".into()],
                },
                repos: (0..201).map(discovered).collect(),
                failing: None,
            },
            db: state.db.clone(),
            lock_was_free: free,
        };
        state.with_github(Arc::new(github))
    });
    {
        let conn = server.conn();
        insert_test_repo(&conn, "r1", "app-0", "/nonexistent/app-0");
        conn.execute(
            "UPDATE repos SET remote_url = 'git@github.com:acme/app-0.git' WHERE id = 'r1'",
            [],
        )
        .unwrap();
    }

    let (status, body) = server.get("/api/github/owners").await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body, json!({"account": "sam", "organizations": ["acme"]}));
    assert!(lock_was_free.swap(false, Ordering::SeqCst));

    let (status, body) = server.get("/api/github/repos?owner=acme").await;
    assert_eq!(status, 200, "{body}");
    assert!(lock_was_free.load(Ordering::SeqCst));
    assert_eq!(body["more"], true);
    let repos = body["repos"].as_array().unwrap();
    assert_eq!(repos.len(), 200);
    assert_eq!(
        repos[0],
        json!({
            "full_name": "acme/app-0", "name": "app-0", "description": null,
            "clone_url": "https://github.com/acme/app-0", "ssh_url": "git@github.com:acme/app-0.git",
            "default_branch": "main", "private": true, "registered_repo_id": "r1",
        })
    );
    assert_eq!(repos[1]["registered_repo_id"], Value::Null);
    assert_eq!(repos[1]["description"], "app 1");
}

#[tokio::test]
async fn a_failing_gh_is_a_502_with_its_message() {
    let server =
        Server::with(|state| state.with_github(Arc::new(StubGithub::failing("not logged in"))));
    for path in ["/api/github/owners", "/api/github/repos"] {
        let (status, body) = server.get(path).await;
        assert_eq!(status, 502, "{path}: {body}");
        assert_eq!(body["code"], "upstream_failed", "{path}");
        assert!(
            body["message"].as_str().unwrap().contains("not logged in"),
            "{path}: {body}"
        );
    }
}

#[tokio::test]
async fn an_owner_that_gh_could_read_as_a_flag_is_a_400_and_gh_is_not_asked() {
    let server =
        Server::with(|state| state.with_github(Arc::new(StubGithub::failing("must not be asked"))));
    for owner in ["--json", "-q", "a%20b", "a%2Fb"] {
        let (status, body) = server
            .get(&format!("/api/github/repos?owner={owner}"))
            .await;
        assert_eq!(status, 400, "{owner}: {body}");
        assert_eq!(body["code"], "invalid_request", "{owner}");
    }
}

/// Holds each add in its clone until the test lets it go, and says when one got there.
struct Hold {
    entered: Mutex<mpsc::Receiver<()>>,
    release: mpsc::Sender<()>,
}

fn holding_server() -> (Server, Hold) {
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let entered_tx = Mutex::new(entered_tx);
    let release_rx = Mutex::new(release_rx);
    let server = Server::with(move |state| {
        state.with_before_clone(Arc::new(move || {
            entered_tx.lock().unwrap().send(()).unwrap();
            release_rx
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(30))
                .unwrap();
        }))
    });
    (
        server,
        Hold {
            entered: Mutex::new(entered_rx),
            release: release_tx,
        },
    )
}

impl Hold {
    /// Once an add is held in its clone. Polled, so the runtime can run the add meanwhile.
    async fn wait_entered(&self) {
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        loop {
            let entered = self.entered.lock().unwrap().try_recv().is_ok();
            if entered {
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the add never got to its clone"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_add_from_a_local_bare_repo_clones_registers_and_syncs_it() {
    let (server, hold) = holding_server();
    let remotes = tempfile::tempdir().unwrap();
    let bare = bare_remote_with_commit(remotes.path(), "my-app");
    let mut events = server.state.events.subscribe();

    let (status, body) = server
        .post("/api/repos", json!({"source": bare, "slug": "my-app"}))
        .await;
    assert_eq!(status, 202, "{body}");
    assert_eq!(body["source"], bare.as_str());
    assert_eq!(body["slug"], "my-app");
    assert_eq!(body["state"], json!({"kind": "cloning"}));
    assert!(!body["id"].as_str().unwrap().is_empty());
    assert!(body["started_at"].as_str().unwrap().starts_with("20"));

    hold.wait_entered().await;
    // While the clone runs: the database lock is free, the list answers, and the add is listed.
    assert!(server.state.db.try_lock().is_ok());
    let (status, _) = server.get("/api/repos").await;
    assert_eq!(status, 200);
    let adding = server.adding_when(|a| !a.is_empty()).await;
    assert_eq!(adding, std::slice::from_ref(&body));
    // A second add of the same repo is refused while the first runs.
    let (status, second) = server.post("/api/repos", json!({"source": bare})).await;
    assert_eq!(status, 409, "{second}");
    assert_eq!(second["code"], "repo_being_added");
    let (status, second) = server
        .post("/api/repos", json!({"source": bare, "slug": "other-name"}))
        .await;
    assert_eq!(status, 409, "{second}");
    assert_eq!(second["code"], "repo_being_added");

    hold.release.send(()).unwrap();
    server.adding_when(|a| a.is_empty()).await;
    assert_eq!(server.slugs(), ["my-app"]);
    assert!(server.workspace().join("my-app/main/.git").exists());
    assert_eq!(
        repos_changed(&mut events),
        2,
        "one when it started, one when it was added"
    );

    // Registered now: a new add of it is a 409 with the repo.
    let repo_id: String = server
        .conn()
        .query_row("SELECT id FROM repos WHERE slug = 'my-app'", [], |r| {
            r.get(0)
        })
        .unwrap();
    let (status, again) = server.post("/api/repos", json!({"source": bare})).await;
    assert_eq!(status, 409, "{again}");
    assert_eq!(again["code"], "repo_already_registered");
    assert_eq!(again["repo_id"], repo_id.as_str());
}

#[tokio::test]
async fn a_failed_clone_registers_nothing_leaves_no_folder_and_is_listed_with_gits_message() {
    let server = Server::new();
    let mut events = server.state.events.subscribe();
    let source = "https://127.0.0.1:1/acme/gone.git";

    let (status, body) = server.post("/api/repos", json!({"source": source})).await;
    assert_eq!(status, 202, "{body}");
    let adding = server
        .adding_when(|a| a.first().is_some_and(|e| e["state"]["kind"] == "failed"))
        .await;
    assert_eq!(adding.len(), 1);
    assert_eq!(adding[0]["id"], body["id"]);
    assert_eq!(adding[0]["slug"], "gone");
    let message = adding[0]["state"]["message"].as_str().unwrap();
    assert!(!message.is_empty());
    assert!(server.slugs().is_empty());
    assert!(!server.workspace().join("gone").exists());
    // The workspace root is shared with other adds: a failed clone never takes it away.
    assert!(server.workspace().is_dir());
    assert_eq!(
        repos_changed(&mut events),
        2,
        "one when it started, one when it failed"
    );

    // The same source again replaces the failed entry.
    let (status, again) = server.post("/api/repos", json!({"source": source})).await;
    assert_eq!(status, 202, "{again}");
    let adding = server
        .adding_when(|a| a.iter().all(|e| e["id"] == again["id"]))
        .await;
    assert_eq!(adding.len(), 1);
}

#[tokio::test]
async fn a_folder_that_was_there_stays_after_a_failed_clone() {
    let server = Server::new();
    let existing = server.workspace().join("gone");
    std::fs::create_dir_all(&existing).unwrap();
    std::fs::write(existing.join("keep"), "mine").unwrap();
    let (status, _) = server
        .post(
            "/api/repos",
            json!({"source": "https://127.0.0.1:1/acme/gone.git"}),
        )
        .await;
    assert_eq!(status, 202);
    server
        .adding_when(|a| a.first().is_some_and(|e| e["state"]["kind"] == "failed"))
        .await;
    assert!(existing.join("keep").exists());
    assert!(!existing.join("main").exists());
}

#[tokio::test]
async fn sources_that_could_run_a_command_or_leak_a_password_are_refused_at_once() {
    let server = Server::new();
    let mut events = server.state.events.subscribe();
    for source in [
        "ext::sh -c touch% /tmp/x",
        "file:///tmp/x.git",
        "https://sam:secret@github.com/acme/x.git",
        "--upload-pack=x",
        "relative/folder",
    ] {
        let (status, body) = server.post("/api/repos", json!({"source": source})).await;
        assert_eq!(status, 400, "{source}: {body}");
        assert_eq!(body["code"], "invalid_request", "{source}");
        assert!(!body.to_string().contains("secret"), "{body}");
    }
    let (status, body) = server
        .post(
            "/api/repos",
            json!({"source": "https://github.com/acme/x", "slug": "../x"}),
        )
        .await;
    assert_eq!(status, 400, "{body}");
    let (_, adding) = server.get("/api/repos/adding").await;
    assert_eq!(adding, json!({"adding": []}));
    assert_eq!(repos_changed(&mut events), 0);
    assert!(!server.workspace().exists());
}

#[tokio::test]
async fn a_registered_name_or_remote_is_a_409_with_the_repo() {
    let server = Server::new();
    {
        let conn = server.conn();
        insert_test_repo(&conn, "r1", "my-app", "/nonexistent/my-app");
        conn.execute(
            "UPDATE repos SET remote_url = 'https://github.com/acme/my-app' WHERE id = 'r1'",
            [],
        )
        .unwrap();
    }
    for body in [
        json!({"source": "git@github.com:acme/my-app.git", "slug": "another"}),
        json!({"source": "https://github.com/acme/else", "slug": "my-app"}),
    ] {
        let (status, reply) = server.post("/api/repos", body.clone()).await;
        assert_eq!(status, 409, "{body}: {reply}");
        assert_eq!(reply["code"], "repo_already_registered", "{body}");
        assert_eq!(reply["repo_id"], "r1", "{body}");
    }
}

#[tokio::test]
async fn a_server_with_keys_wants_one_and_a_machine_key_may_not_add_or_remove() {
    let server = Server::without_key();
    insert_test_repo(&server.conn(), "r1", "my-app", "/nonexistent/my-app");
    let person = format!("Bearer {}", make_person_key(&server.db_path(), "iPhone"));
    let machine = format!("Bearer {}", make_machine_key(&server.db_path(), "Build PC"));

    for (method, path) in [
        ("GET", "/api/repos"),
        ("GET", "/api/repos/r1/removal"),
        ("GET", "/api/repos/adding"),
        ("POST", "/api/repos"),
        ("DELETE", "/api/repos/r1"),
    ] {
        let body = (method == "POST").then(|| json!({"source": "https://github.com/acme/x"}));
        let (status, _) = server.send(method, path, body, None).await;
        assert_eq!(status, 401, "{method} {path} without a key");
    }

    let refused = (
        "role_not_allowed",
        "The key \"Build PC\" can only read. Use a person key for this.",
    );
    let add = json!({"source": "https://github.com/acme/x"});
    let (status, body) = server
        .send("POST", "/api/repos", Some(add), Some(&machine))
        .await;
    assert_eq!((status, code_and_message(&body)), (403, refused));
    let (status, body) = server
        .send("DELETE", "/api/repos/r1", None, Some(&machine))
        .await;
    assert_eq!((status, code_and_message(&body)), (403, refused));
    assert_eq!(server.slugs(), ["my-app"]);
    let (_, adding) = server
        .send("GET", "/api/repos/adding", None, Some(&machine))
        .await;
    assert_eq!(adding, json!({"adding": []}));

    let (status, _) = server
        .send("GET", "/api/repos/r1/removal", None, Some(&machine))
        .await;
    assert_eq!(status, 200);
    let (status, body) = server
        .send("DELETE", "/api/repos/r1", None, Some(&person))
        .await;
    assert_eq!(status, 200, "{body}");
    assert!(server.slugs().is_empty());
}

/// A server that has never had a key takes no add and no removal (#4538), from this machine
/// either, and changes nothing.
#[tokio::test]
async fn without_a_key_no_one_may_add_or_remove() {
    let server = Server::without_key();
    insert_test_repo(&server.conn(), "r1", "my-app", "/nonexistent/my-app");
    let mut events = server.state.events.subscribe();
    for peer in [LOCALHOST, "192.168.1.100:4000"] {
        for (method, path, body) in [
            (
                "POST",
                "/api/repos",
                Some(json!({"source": "https://github.com/acme/x"})),
            ),
            ("DELETE", "/api/repos/r1", None),
        ] {
            let (status, body) = server.send_from(peer, method, path, body, None).await;
            assert_eq!(status, 401, "{method} {path} from {peer}: {body}");
            let refused = (SERVER_HAS_NO_KEY, NO_KEY_MESSAGE);
            assert_eq!(code_and_message(&body), refused, "{method} {path}");
        }
    }
    assert_eq!(server.slugs(), ["my-app"]);
    let (_, adding) = server.get("/api/repos/adding").await;
    assert_eq!(adding, json!({"adding": []}));
    assert_eq!(repos_changed(&mut events), 0);
}
