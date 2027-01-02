//! Deleting worktrees over the API (#4827): the answers of `GET /api/worktrees/{id}/removal` and
//! `DELETE /api/worktrees/{id}`, the refusals, the key rules, `worktrees_changed`, and that other
//! requests are answered while a delete runs. The repo's remote is a local bare repo, so `gh` is
//! never asked.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::Request;
use conductor_core::config::Config;
use conductor_core::test_helpers::{
    bare_remote_with_commit, git_fixture, git_rev, insert_test_repo, insert_test_wf_run,
    make_machine_key, make_person_key, place_test_wf_run, set_test_wf_run_wait, StubGithub,
    StubTicketFetch, TestDb,
};
use conductor_server::auth::{with_auth, KeyCheck};
use conductor_server::db_events::WorktreeWatcher;
use conductor_server::events::ConductorEvent;
use conductor_server::fallback::app_router;
use conductor_server::state::AppState;
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tower::ServiceExt;

const LOCALHOST: &str = "127.0.0.1:4000";

/// A server over a database file of its own, with repo `r1` (`my-app`, its remote a local bare
/// repo) and its worktree `w1` (`fix-41-login` on `fix/41-login`), which has no work.
struct Server {
    _db: TestDb,
    dir: tempfile::TempDir,
    state: AppState,
    /// The person key's `Authorization`, for a request that brings none of its own.
    auth: String,
}

impl Server {
    fn new() -> Self {
        Self::with(|state| state)
    }

    fn with(change: impl FnOnce(AppState) -> AppState) -> Self {
        let db = TestDb::new();
        let dir = tempfile::tempdir().unwrap();
        let db_path = db.path().to_path_buf();
        let conn = conductor_core::db::open_database(&db_path).unwrap();
        let bare = bare_remote_with_commit(dir.path(), "my-app");
        let repo = dir.path().join("my-app");
        git_fixture(
            dir.path(),
            &["clone", "-q", bare.as_str(), repo.to_str().unwrap()],
        );
        let folder = dir.path().join("fix-41-login");
        git_fixture(
            &repo,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "fix/41-login",
                folder.to_str().unwrap(),
                "main",
            ],
        );
        insert_test_repo(&conn, "r1", "my-app", repo.to_str().unwrap());
        conn.execute("UPDATE repos SET remote_url = ?1 WHERE id = 'r1'", [&bare])
            .unwrap();
        conn.execute(
            "INSERT INTO worktrees (id, repo_id, slug, branch, path, status, created_at) \
             VALUES ('w1', 'r1', 'fix-41-login', 'fix/41-login', ?1, 'active', \
             '2026-01-01T00:00:00Z')",
            [folder.to_str().unwrap()],
        )
        .unwrap();
        let state = AppState::new(conn, Config::default(), db_path, 64)
            .with_ticket_fetch(Arc::new(StubTicketFetch::default()))
            .with_github(Arc::new(StubGithub::default()));
        let auth = format!("Bearer {}", make_person_key(&state.db_path, "test"));
        Server {
            _db: db,
            dir,
            state: change(state),
            auth,
        }
    }

    fn conn(&self) -> rusqlite::Connection {
        conductor_core::db::open_database(&self.state.db_path).unwrap()
    }

    fn folder(&self) -> PathBuf {
        self.dir.path().join("fix-41-login")
    }

    /// A commit in the worktree that is on no remote. Returns its sha.
    fn commit(&self, subject: &str) -> String {
        git_fixture(
            &self.folder(),
            &["commit", "-q", "--allow-empty", "-m", subject],
        );
        git_rev(&self.folder(), "HEAD")
    }

    fn status(&self) -> String {
        self.conn()
            .query_row("SELECT status FROM worktrees WHERE id = 'w1'", [], |r| {
                r.get(0)
            })
            .unwrap()
    }

    async fn send(&self, method: &str, path: &str, auth: Option<&str>) -> (u16, Value) {
        send(&self.state, method, path, auth.or(Some(&self.auth))).await
    }

    async fn get(&self, path: &str) -> (u16, Value) {
        self.send("GET", path, None).await
    }

    async fn delete(&self, path: &str) -> (u16, Value) {
        self.send("DELETE", path, None).await
    }
}

/// The status and JSON body of `method path`, from this machine, with `auth` as the
/// `Authorization` when given. An empty body reads as `null`.
async fn send(state: &AppState, method: &str, path: &str, auth: Option<&str>) -> (u16, Value) {
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header("host", LOCALHOST);
    if let Some(auth) = auth {
        request = request.header("authorization", auth);
    }
    let mut request = request.body(Body::empty()).unwrap();
    let peer: SocketAddr = LOCALHOST.parse().unwrap();
    request.extensions_mut().insert(ConnectInfo(peer));
    let keys = KeyCheck::open(&state.db_path).unwrap();
    let app = with_auth(app_router(), keys).with_state(state.clone());
    let response = app.oneshot(request).await.unwrap();
    let status = response.status().as_u16();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, value)
}

/// The removal of the fixture's worktree with these counts and blockers.
fn removal(files: Value, commits: Value, count: Value, blockers: Value) -> Value {
    json!({
        "worktree_id": "w1", "repo_slug": "my-app", "slug": "fix-41-login",
        "branch": "fix/41-login",
        "uncommitted_files": files,
        "unpushed_commits": commits,
        "unpushed_commit_count": count,
        "blockers": blockers,
    })
}

/// A 409's body: the code, its message twice, no ids, and `removal` when given.
fn refusal(code: &str, message: &str, removal: Option<Value>) -> Value {
    let mut body = json!({"code": code, "message": message, "ids": [], "error": message});
    if let Some(removal) = removal {
        body["removal"] = removal;
    }
    body
}

#[tokio::test]
async fn a_free_worktree_without_work_shows_an_empty_removal_and_is_deleted() {
    let server = Server::new();
    let (status, body) = server.get("/api/worktrees/w1/removal").await;
    assert_eq!(
        (status, body),
        (200, removal(json!(0), json!([]), json!(0), json!([])))
    );
    assert_eq!(server.status(), "active", "the read changed nothing");

    let (status, body) = server.delete("/api/worktrees/w1").await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["id"], "w1");
    assert_eq!(body["slug"], "fix-41-login");
    assert_eq!(body["status"], "merged");
    let (_, shown) = server.get("/api/worktrees/w1").await;
    assert_eq!(body, shown, "as GET /api/worktrees/{{id}} gives it");
    assert_eq!(server.status(), "merged");
    assert!(!server.folder().exists());

    // Deleted already: refused without a removal, also with discard_work.
    let (status, body) = server.delete("/api/worktrees/w1?discard_work=true").await;
    assert_eq!(
        (status, body),
        (
            409,
            refusal(
                "worktree_already_removed",
                "fix-41-login is merged already: there is nothing to delete.",
                None,
            )
        )
    );
}

#[tokio::test]
async fn a_worktree_with_work_is_refused_with_its_removal_until_discard_work() {
    let server = Server::new();
    std::fs::write(server.folder().join("a.txt"), "a").unwrap();
    std::fs::write(server.folder().join("b.txt"), "b").unwrap();
    let sha = server.commit("try another parser");
    let with_work = removal(
        json!(2),
        json!([{"sha": sha, "subject": "try another parser"}]),
        json!(1),
        json!([]),
    );
    let (status, body) = server.get("/api/worktrees/w1/removal").await;
    assert_eq!((status, body), (200, with_work.clone()));

    let (status, body) = server.delete("/api/worktrees/w1").await;
    let message = "fix-41-login has 2 uncommitted files and 1 commit that is on no remote. Push \
                   or save them, or delete it with discard_work.";
    assert_eq!(
        (status, body),
        (409, refusal("worktree_has_work", message, Some(with_work)))
    );
    assert_eq!(server.status(), "active");
    assert!(server.folder().join("a.txt").exists());

    let (status, body) = server.delete("/api/worktrees/w1?discard_work=true").await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["status"], "abandoned");
    assert!(!server.folder().exists());
}

#[tokio::test]
async fn a_worktree_in_use_is_refused_with_its_blockers_also_with_discard_work() {
    let server = Server::new();
    let item = {
        let conn = server.conn();
        let item = conductor_core::queue::insert_item(&conn, "r1", "41");
        conductor_core::queue::edit_item(&conn, &item, |i| {
            i.state = conductor_core::queue::QueueState::Running;
            i.worktree_id = Some("w1".into());
        })
        .unwrap();
        insert_test_wf_run(&conn, "run1", "iterate-pr", "waiting", None);
        place_test_wf_run(&conn, "run1", None, "w1");
        set_test_wf_run_wait(&conn, "run1", None, Some("sam"));
        item
    };
    let in_use = removal(
        json!(0),
        json!([]),
        json!(0),
        json!([
            {"kind": "queue_item", "id": item, "ticket": "my-app#41", "state": "running"},
            {"kind": "workflow_run", "id": "run1", "workflow": "iterate-pr", "status": "paused"},
        ]),
    );
    let (status, body) = server.get("/api/worktrees/w1/removal").await;
    assert_eq!((status, body), (200, in_use.clone()));

    let message = "fix-41-login is in use: queue item my-app#41 (running), run run1 (iterate-pr, \
                   paused). Let them finish or cancel them, then delete the worktree.";
    for query in ["", "?discard_work=true"] {
        let (status, body) = server.delete(&format!("/api/worktrees/w1{query}")).await;
        assert_eq!(
            (status, body),
            (
                409,
                refusal("worktree_in_use", message, Some(in_use.clone()))
            ),
            "{query}"
        );
    }
    assert_eq!(server.status(), "active");
    assert!(server.folder().exists());
}

/// When git can't say, the counts are `null`, and the delete is refused as work.
#[tokio::test]
async fn counts_git_couldnt_give_are_null_and_the_delete_is_refused() {
    let server = Server::new();
    std::fs::write(
        server.folder().join(".git"),
        "gitdir: /nonexistent/worktree\n",
    )
    .unwrap();
    let unknown = removal(Value::Null, Value::Null, Value::Null, json!([]));
    let (status, body) = server.get("/api/worktrees/w1/removal").await;
    assert_eq!((status, body), (200, unknown.clone()));

    let (status, body) = server.delete("/api/worktrees/w1").await;
    let message = "fix-41-login couldn't be checked for uncommitted files or commits that are on \
                   no remote. Push or save them, or delete it with discard_work.";
    assert_eq!(
        (status, body),
        (409, refusal("worktree_has_work", message, Some(unknown)))
    );
    assert_eq!(server.status(), "active");
}

#[tokio::test]
async fn an_unknown_worktree_is_not_found() {
    let server = Server::new();
    for (method, path) in [
        ("GET", "/api/worktrees/ghost/removal"),
        ("DELETE", "/api/worktrees/ghost"),
    ] {
        let (status, body) = server.send(method, path, None).await;
        assert_eq!(status, 404, "{method} {path}: {body}");
        assert_eq!(body["code"], "not_found", "{method} {path}");
    }
}

#[tokio::test]
async fn a_machine_key_may_read_the_removal_and_is_refused_the_delete() {
    let server = Server::new();
    let db = server.state.db_path.clone();
    let person = format!("Bearer {}", make_person_key(&db, "iPhone"));
    let machine = format!("Bearer {}", make_machine_key(&db, "Build PC"));

    let (status, body) = server
        .send("GET", "/api/worktrees/w1/removal", Some(&machine))
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["worktree_id"], "w1");

    let (status, body) = server
        .send("DELETE", "/api/worktrees/w1", Some(&machine))
        .await;
    assert_eq!(status, 403, "{body}");
    assert_eq!(body["code"], "role_not_allowed");
    assert_eq!(server.status(), "active");

    let (status, body) = server
        .send("DELETE", "/api/worktrees/w1", Some(&person))
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(server.status(), "merged");
}

/// The route sends no event of its own: the database watcher sends `worktrees_changed`, once, for
/// a delete by any process, this server's included.
#[tokio::test]
async fn worktrees_changed_is_sent_once_after_a_delete_over_the_api() {
    let server = Server::new();
    let mut events = server.state.events.subscribe();
    let conn = server.conn();
    let mut watcher = WorktreeWatcher::default();
    let mut changed = || {
        matches!(
            watcher.poll(&conn).unwrap(),
            Some(ConductorEvent::WorktreesChanged {})
        )
    };
    assert!(!changed(), "the first poll only looks");

    let (status, body) = server.delete("/api/worktrees/w1").await;
    assert_eq!(status, 200, "{body}");
    assert!(changed(), "the delete");
    assert!(!changed(), "once");
    let mut direct = 0;
    while let Ok(event) = events.try_recv() {
        if event.event_name() == "worktrees_changed" {
            direct += 1;
        }
    }
    assert_eq!(direct, 0, "the route doesn't send it a second time");
}

/// While a delete runs, on its own thread, other requests are answered and the server's database
/// lock is free.
#[tokio::test(flavor = "multi_thread")]
async fn other_requests_are_answered_while_a_delete_runs() {
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let entered_tx = Mutex::new(entered_tx);
    let release_rx = Mutex::new(release_rx);
    let server = Server::with(move |state| {
        state.with_before_worktree_delete(Arc::new(move || {
            entered_tx.lock().unwrap().send(()).unwrap();
            release_rx
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(30))
                .unwrap();
        }))
    });
    let state = server.state.clone();
    let auth = server.auth.clone();
    let delete =
        tokio::spawn(async move { send(&state, "DELETE", "/api/worktrees/w1", Some(&auth)).await });

    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while entered_rx.try_recv().is_err() {
        assert!(
            std::time::Instant::now() < deadline,
            "the delete never started"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(server.state.db.try_lock().is_ok());
    let (status, _) = server.get("/health").await;
    assert_eq!(status, 200);
    let (status, body) = server.get("/api/worktrees/w1").await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["status"], "active");

    release_tx.send(()).unwrap();
    let (status, body) = delete.await.unwrap();
    assert_eq!(status, 200, "{body}");
    assert_eq!(server.status(), "merged");
}
