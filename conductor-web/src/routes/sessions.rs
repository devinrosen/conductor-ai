//! Open an interactive Claude Code session and find its Remote Control link (#3764).

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;

use axum::extract::{ConnectInfo, Path, State};
use axum::Json;
use conductor_core::config::Config;
use conductor_core::error::{ConductorError, Result as CoreResult};
use conductor_core::repo::RepoManager;
use conductor_core::session::launch::{
    claude_dir, find_live, interactive_run, interactive_runs_for_main_checkout,
    interactive_runs_for_worktree, open_session, FocusMode, LaunchMode, OpenSessionOutcome,
    OpenSessionRequest, RealTmux, Tmux,
};
use conductor_core::session::remote_link::SessionHandle;
use conductor_core::worktree::WorktreeManager;
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use super::ensure_loopback;
use crate::error::ApiError;
use crate::state::AppState;

/// Where a session runs: a repo ID, plus a worktree ID unless it is the main checkout.
pub type SessionTarget = (String, Option<String>);

/// The last session this server launched in each target. The session hook records a launch only
/// after a moment (or after the folder trust prompt), and until then the database doesn't know it.
pub type OpenedSessions = HashMap<SessionTarget, OpenedSession>;

#[derive(Debug, Clone)]
pub struct OpenedSession {
    handle: SessionHandle,
    attach_command: String,
}

// Unknown fields are refused so that a misspelt `worktree_id` can't open the main checkout.
#[derive(Debug, Default, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct OpenRepoSessionRequest {
    /// Worktree to open the session in; leave out for the repo's main checkout.
    pub worktree_id: Option<String>,
    /// Start prompt. Ignored when a session is already live.
    pub prompt: Option<String>,
    /// Start fresh instead of resuming the newest past session. A live session is still returned.
    #[serde(default)]
    pub new_session: bool,
    /// tmux window name, for when the default one is taken. Only ASCII letters, digits, `_`
    /// and `-`.
    pub window: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum OpenedSessionState {
    /// A new session was started.
    Started,
    /// The newest past session was resumed.
    Resumed,
    /// A session was already running; nothing was launched.
    Live,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct OpenRepoSessionResponse {
    pub state: OpenedSessionState,
    /// Identifies the session in `GET /api/sessions/{handle}`. Null when its process is unknown.
    pub handle: Option<String>,
    /// Opens the session in the Claude app. Null until Remote Control connects.
    pub remote_control_url: Option<String>,
    /// The session's agent run. Null until the session hook has recorded it.
    pub run_id: Option<String>,
    /// Command that attaches to the session's tmux window. Null for a session outside tmux.
    pub attach_command: Option<String>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct SessionLinkResponse {
    pub handle: String,
    /// False once the session has ended; stop polling then.
    pub live: bool,
    /// Opens the session in the Claude app. Null until Remote Control connects.
    pub remote_control_url: Option<String>,
}

#[utoipa::path(
    post,
    path = "/api/repos/{id}/sessions",
    params(
        ("id" = String, Path, description = "Repo ID"),
    ),
    request_body(content = OpenRepoSessionRequest, description = "Where and how to open the session"),
    responses(
        (status = 200, description = "Session started, resumed or already live", body = OpenRepoSessionResponse),
        (status = 400, description = "Not called from localhost, missing checkout, inactive worktree, or tmux failure"),
        (status = 404, description = "Repo not found, or worktree not found in it"),
        (status = 422, description = "Malformed request body"),
    ),
    tag = "sessions",
)]
/// POST /api/repos/{id}/sessions
///
/// Opens, resumes or finds the Claude session of a repo's main checkout or a worktree, without
/// switching tmux focus.
pub async fn open_repo_session(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    State(state): State<AppState>,
    Path(repo_id): Path<String>,
    Json(req): Json<OpenRepoSessionRequest>,
) -> Result<Json<OpenRepoSessionResponse>, ApiError> {
    ensure_loopback(peer, "opening a session")?;
    // Owned and moved into the closure, so a client that disconnects mid-launch doesn't let a
    // second POST in early.
    let mut opened = Arc::clone(&state.opened_sessions).lock_owned().await;
    let config = state.config.read().await.clone();
    let db_path = state.db_path.clone();
    let response = tokio::task::spawn_blocking(move || {
        let conn = conductor_core::db::open_database(&db_path)?;
        open_and_link(&conn, &config, &repo_id, &req, &RealTmux, &mut opened)
    })
    .await??;
    Ok(Json(response))
}

#[utoipa::path(
    get,
    path = "/api/sessions/{handle}",
    params(
        ("handle" = String, Path, description = "Handle returned by POST /api/repos/{id}/sessions"),
    ),
    responses(
        (status = 200, description = "Whether the session is running, and its link when known", body = SessionLinkResponse),
        (status = 400, description = "Not called from localhost, or malformed handle"),
    ),
    tag = "sessions",
)]
/// GET /api/sessions/{handle}
///
/// Poll for the Remote Control link of a session opened with `POST /api/repos/{id}/sessions`.
pub async fn get_session_link(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    State(state): State<AppState>,
    Path(handle): Path<String>,
) -> Result<Json<SessionLinkResponse>, ApiError> {
    ensure_loopback(peer, "reading a session link")?;
    let handle: SessionHandle = handle.parse()?;
    let config = state.config.read().await.clone();
    let response = tokio::task::spawn_blocking(move || SessionLinkResponse {
        handle: handle.to_string(),
        live: handle.is_live(),
        remote_control_url: link(&config, &handle),
    })
    .await?;
    Ok(Json(response))
}

fn link(config: &Config, handle: &SessionHandle) -> Option<String> {
    handle.remote_control_url(&claude_dir(config)?)
}

/// tmux format-expands a window name, so `#(…)` would run a shell command, and the name is also
/// part of the returned attach command. Accept only characters that mean nothing to either.
fn ensure_safe_window(window: Option<&str>) -> CoreResult<()> {
    let safe = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b == b'-';
    match window {
        Some(w) if !w.bytes().all(safe) => Err(ConductorError::InvalidInput(
            "window may only contain ASCII letters, digits, '_' and '-'".into(),
        )),
        _ => Ok(()),
    }
}

/// Open the session and read its link once. Blocks while tmux settles, so never call it on the
/// async runtime.
fn open_and_link(
    conn: &Connection,
    config: &Config,
    repo_id: &str,
    req: &OpenRepoSessionRequest,
    tmux: &dyn Tmux,
    opened: &mut OpenedSessions,
) -> CoreResult<OpenRepoSessionResponse> {
    ensure_safe_window(req.window.as_deref())?;
    let repo = RepoManager::new(conn, config).get_by_id(repo_id)?;
    let worktree = req
        .worktree_id
        .as_deref()
        .map(|id| WorktreeManager::new(conn, config).get_by_id_for_repo(id, &repo.id))
        .transpose()?;
    if let Some(wt) = worktree.as_ref().filter(|wt| !wt.is_active()) {
        return Err(ConductorError::InvalidInput(format!(
            "worktree {} is not active; cannot open a session in it",
            wt.slug
        )));
    }

    let target = (repo.id.clone(), worktree.as_ref().map(|wt| wt.id.clone()));
    if let Some(session) = opened.get(&target) {
        if session.handle.is_live() {
            let rows = match &worktree {
                Some(wt) => interactive_runs_for_worktree(conn, &wt.id)?,
                None => interactive_runs_for_main_checkout(conn, &repo.id)?,
            };
            let pid = i64::from(session.handle.pid());
            let run = find_live(&rows, &|r| r.subprocess_pid == Some(pid));
            return Ok(OpenRepoSessionResponse {
                state: OpenedSessionState::Live,
                handle: Some(session.handle.to_string()),
                remote_control_url: link(config, &session.handle),
                run_id: run.map(|r| r.id.clone()),
                attach_command: Some(session.attach_command.clone()),
            });
        }
        opened.remove(&target);
    }

    let outcome = open_session(
        conn,
        config,
        &OpenSessionRequest {
            repo_slug: repo.slug,
            worktree_slug: worktree.map(|wt| wt.slug),
            new_session: req.new_session,
            prompt: req.prompt.clone(),
            window: req.window.clone(),
            focus: FocusMode::Report,
        },
        tmux,
    )?;

    let attach_command = outcome.attach_command().map(str::to_string);
    let (state, handle, run_id) = match outcome {
        OpenSessionOutcome::Focused { run_id, .. } | OpenSessionOutcome::LiveNoPane { run_id } => {
            let pid = interactive_run(conn, &run_id)?
                .and_then(|r| r.subprocess_pid)
                .and_then(|p| u32::try_from(p).ok());
            (
                OpenedSessionState::Live,
                pid.map(SessionHandle::for_pid),
                Some(run_id),
            )
        }
        OpenSessionOutcome::Launched {
            mode,
            pane_id,
            attach_command,
            ..
        } => {
            // The session is running by now, so failing to find its pid is not an error.
            let pid = tmux.pane_pid(&pane_id).unwrap_or_else(|e| {
                tracing::warn!(pane = %pane_id, error = %e, "could not read the session's pid");
                None
            });
            let handle = pid.map(SessionHandle::for_pid);
            if let Some(handle) = handle {
                opened.insert(
                    target,
                    OpenedSession {
                        handle,
                        attach_command,
                    },
                );
            }
            let state = match mode {
                LaunchMode::New => OpenedSessionState::Started,
                LaunchMode::Resume { .. } => OpenedSessionState::Resumed,
            };
            (state, handle, None)
        }
    };
    Ok(OpenRepoSessionResponse {
        state,
        remote_control_url: handle.as_ref().and_then(|h| link(config, h)),
        handle: handle.map(|h| h.to_string()),
        run_id,
        attach_command,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::time::Duration;

    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use conductor_core::test_helpers::{
        insert_test_agent_run_with, insert_test_repo, insert_test_worktree, TestAgentRun,
    };
    use http_body_util::BodyExt;
    use serde_json::{json, Value};
    use tempfile::{NamedTempFile, TempDir};
    use tower::ServiceExt;

    use crate::routes::api_router;
    use crate::test_helpers::empty_state;

    const LOOPBACK: &str = "127.0.0.1:0";

    struct Fixture {
        state: AppState,
        /// Serves as the repo's checkout and, through `sessions/`, as the Claude dir.
        dir: TempDir,
        _db: NamedTempFile,
    }

    /// Repo `r1` at a real directory with worktree `w1`, and repo `r2` with worktree `w2`.
    async fn fixture() -> Fixture {
        let (state, db) = empty_state();
        let dir = TempDir::new().unwrap();
        std::fs::create_dir(dir.path().join("sessions")).unwrap();
        let path = dir.path().to_str().unwrap();
        {
            let conn = state.db.lock().await;
            insert_test_repo(&conn, "r1", "test-repo", path);
            insert_test_worktree(&conn, "w1", "r1", "feat-test", "/tmp/ws/feat-test");
            insert_test_repo(&conn, "r2", "other", "/nonexistent/other");
            insert_test_worktree(&conn, "w2", "r2", "feat-other", "/tmp/ws/feat-other");
        }
        state.config.write().await.general.claude_config_dir = Some(path.to_string());
        Fixture {
            state,
            dir,
            _db: db,
        }
    }

    impl Fixture {
        /// An interactive run in `r1`, whose process is this test when it is live.
        async fn add_run(&self, id: &str, worktree_id: Option<&str>, live: bool) {
            let conn = self.state.db.lock().await;
            insert_test_agent_run_with(
                &conn,
                &TestAgentRun {
                    id,
                    worktree_id,
                    session_id: Some(id),
                    status: if live { "idle" } else { "completed" },
                    runtime: "interactive",
                    parent_run_id: None,
                    started_at: "2024-01-01T00:00:00Z",
                },
            );
            if live {
                let pid = std::process::id();
                conn.execute(
                    "UPDATE agent_runs SET subprocess_pid = ?2, subprocess_started_at = ?3 \
                     WHERE id = ?1",
                    rusqlite::params![
                        id,
                        pid,
                        conductor_core::process_utils::process_started_at_rfc3339(pid)
                    ],
                )
                .unwrap();
            }
        }

        /// Claude Code's session file for this test process.
        fn connect_remote_control(&self) {
            let pid = std::process::id();
            let file = json!({
                "pid": pid,
                "startedAt": chrono::Utc::now().timestamp_millis(),
                "bridgeSessionId": "session_mine",
            });
            std::fs::write(
                self.dir.path().join(format!("sessions/{pid}.json")),
                file.to_string(),
            )
            .unwrap();
        }

        async fn send(
            &self,
            method: &str,
            uri: &str,
            body: Body,
            peer: &str,
        ) -> (StatusCode, Value) {
            let mut req = Request::builder()
                .method(method)
                .uri(uri)
                .header("content-type", "application/json")
                .body(body)
                .unwrap();
            let peer: SocketAddr = peer.parse().unwrap();
            req.extensions_mut().insert(ConnectInfo(peer));
            let response = api_router()
                .with_state(self.state.clone())
                .oneshot(req)
                .await
                .unwrap();
            let status = response.status();
            let bytes = response.into_body().collect().await.unwrap().to_bytes();
            (
                status,
                serde_json::from_slice(&bytes).unwrap_or(Value::Null),
            )
        }

        async fn post(&self, repo: &str, body: Value) -> (StatusCode, Value) {
            let uri = format!("/api/repos/{repo}/sessions");
            self.send("POST", &uri, Body::from(body.to_string()), LOOPBACK)
                .await
        }

        async fn get(&self, handle: &str) -> (StatusCode, Value) {
            let uri = format!("/api/sessions/{handle}");
            self.send("GET", &uri, Body::empty(), LOOPBACK).await
        }
    }

    fn own_handle() -> String {
        SessionHandle::for_pid(std::process::id()).to_string()
    }

    #[tokio::test]
    async fn both_routes_reject_non_loopback_peers() {
        let f = fixture().await;
        f.add_run("live", None, true).await;
        let remote = "192.168.1.100:0";
        let (status, body) = f
            .send("POST", "/api/repos/r1/sessions", Body::from("{}"), remote)
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(body["error"].as_str().unwrap().contains("localhost"));

        let uri = format!("/api/sessions/{}", own_handle());
        let (status, body) = f.send("GET", &uri, Body::empty(), remote).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(body["error"].as_str().unwrap().contains("localhost"));
    }

    #[tokio::test]
    async fn live_session_is_returned_with_its_link_once_connected() {
        for worktree in [None, Some("w1")] {
            let body = json!({ "worktree_id": worktree });
            let f = fixture().await;
            f.add_run("live", worktree, true).await;

            let (status, opened) = f.post("r1", body.clone()).await;
            assert_eq!(status, StatusCode::OK, "{opened}");
            assert_eq!(
                opened,
                json!({
                    "state": "live",
                    "handle": own_handle(),
                    "remote_control_url": null,
                    "run_id": "live",
                    "attach_command": null,
                })
            );
            let handle = opened["handle"].as_str().unwrap();
            let (status, polled) = f.get(handle).await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(
                polled,
                json!({"handle": handle, "live": true, "remote_control_url": null})
            );

            f.connect_remote_control();
            let url = "https://claude.ai/code/session_mine";
            assert_eq!(f.get(handle).await.1["remote_control_url"], url);
            assert_eq!(f.post("r1", body).await.1["remote_control_url"], url);
        }
    }

    #[tokio::test]
    async fn post_does_not_need_the_shared_db_lock() {
        let f = fixture().await;
        f.add_run("live", None, true).await;
        let _db = f.state.db.lock().await;
        let (status, _) = tokio::time::timeout(Duration::from_secs(30), f.post("r1", json!({})))
            .await
            .expect("POST waited for the shared DB lock");
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn get_does_not_wait_for_an_open_in_progress() {
        let f = fixture().await;
        let _opening = f.state.opened_sessions.lock().await;
        let handle = own_handle();
        let (status, _) = tokio::time::timeout(Duration::from_secs(30), f.get(&handle))
            .await
            .expect("GET waited for an open in progress");
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn bad_requests_are_refused_before_anything_opens() {
        let f = fixture().await;
        f.state
            .db
            .lock()
            .await
            .execute("UPDATE worktrees SET status = 'merged' WHERE id = 'w1'", [])
            .unwrap();
        for (repo, body, expected) in [
            ("nope", json!({}), StatusCode::NOT_FOUND),
            ("r1", json!({"worktree_id": "w2"}), StatusCode::NOT_FOUND),
            ("r1", json!({"worktree_id": ""}), StatusCode::NOT_FOUND),
            ("r1", json!({"worktree_id": "w1"}), StatusCode::BAD_REQUEST),
            // r2's checkout doesn't exist.
            ("r2", json!({}), StatusCode::BAD_REQUEST),
            (
                "r1",
                json!({"worktreeId": "w1"}),
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
        ] {
            let (status, response) = f.post(repo, body.clone()).await;
            assert_eq!(status, expected, "{repo} {body}: {response}");
        }
        assert_eq!(f.get("not-a-handle").await.0, StatusCode::BAD_REQUEST);
    }

    /// A tmux whose panes run this test process.
    #[derive(Default)]
    struct FakeTmux {
        /// `(cwd, argv)` of each launch.
        launches: RefCell<Vec<(String, Vec<String>)>>,
        pid_unreadable: bool,
    }

    impl FakeTmux {
        fn launch(&self, cwd: &str, argv: &[String]) -> CoreResult<String> {
            self.launches
                .borrow_mut()
                .push((cwd.to_string(), argv.to_vec()));
            Ok("%9".into())
        }
    }

    impl Tmux for FakeTmux {
        fn has_session(&self, _: &str) -> CoreResult<bool> {
            Ok(!self.launches.borrow().is_empty())
        }
        fn new_session_detached(
            &self,
            _: &str,
            _: &str,
            cwd: &str,
            _: &[(String, String)],
            argv: &[String],
        ) -> CoreResult<String> {
            self.launch(cwd, argv)
        }
        fn new_window_detached(
            &self,
            _: &str,
            _: &str,
            cwd: &str,
            _: &[(String, String)],
            argv: &[String],
        ) -> CoreResult<String> {
            self.launch(cwd, argv)
        }
        fn window_exists(&self, _: &str, _: &str) -> CoreResult<bool> {
            Ok(false)
        }
        fn pane_target(&self, _: &str) -> CoreResult<Option<(String, String)>> {
            Ok(Some(("work".into(), "1".into())))
        }
        fn switch_to(&self, _: &str) -> CoreResult<()> {
            panic!("the web routes must never switch tmux focus");
        }
        fn pane_alive(&self, _: &str) -> CoreResult<bool> {
            Ok(true)
        }
        fn pane_pid(&self, _: &str) -> CoreResult<Option<u32>> {
            if self.pid_unreadable {
                return Err(ConductorError::Agent("tmux went away".into()));
            }
            Ok(Some(std::process::id()))
        }
    }

    #[tokio::test]
    async fn repeated_open_returns_the_session_the_hook_has_not_recorded_yet() {
        let f = fixture().await;
        f.connect_remote_control();
        let config = f.state.config.read().await.clone();
        let tmux = FakeTmux::default();
        let mut opened = OpenedSessions::new();
        let req = OpenRepoSessionRequest::default();

        let first = {
            let conn = f.state.db.lock().await;
            open_and_link(&conn, &config, "r1", &req, &tmux, &mut opened).unwrap()
        };
        assert_eq!(first.state, OpenedSessionState::Started);
        assert_eq!(first.handle, Some(own_handle()));
        assert_eq!(
            first.remote_control_url.as_deref(),
            Some("https://claude.ai/code/session_mine")
        );
        assert_eq!(first.run_id, None);
        assert!(first.attach_command.is_some());

        // The run is unknown until the hook records it; the session is the same either way.
        for run_id in [None, Some("recorded".to_string())] {
            if let Some(id) = &run_id {
                f.add_run(id, None, true).await;
            }
            let conn = f.state.db.lock().await;
            let again = open_and_link(&conn, &config, "r1", &req, &tmux, &mut opened).unwrap();
            assert_eq!(again.state, OpenedSessionState::Live);
            assert_eq!(again.handle, first.handle);
            assert_eq!(again.remote_control_url, first.remote_control_url);
            assert_eq!(again.attach_command, first.attach_command);
            assert_eq!(again.run_id, run_id);
        }
        let launches = tmux.launches.borrow();
        assert_eq!(launches.len(), 1);
        assert_eq!(launches[0].0, f.dir.path().to_str().unwrap());
    }

    #[tokio::test]
    async fn ended_launch_is_forgotten_and_the_past_session_resumed() {
        let f = fixture().await;
        f.add_run("past", Some("w1"), false).await;
        let config = f.state.config.read().await.clone();
        let tmux = FakeTmux::default();
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let ended = format!("{}-1", child.id());
        child.wait().unwrap();
        let mut opened = OpenedSessions::from([(
            ("r1".to_string(), Some("w1".to_string())),
            OpenedSession {
                handle: ended.parse().unwrap(),
                attach_command: String::new(),
            },
        )]);
        let req = OpenRepoSessionRequest {
            worktree_id: Some("w1".into()),
            ..Default::default()
        };

        let conn = f.state.db.lock().await;
        let out = open_and_link(&conn, &config, "r1", &req, &tmux, &mut opened).unwrap();
        assert_eq!(out.state, OpenedSessionState::Resumed);
        assert_eq!(out.handle, Some(own_handle()));
        assert_eq!(out.remote_control_url, None);
        let launches = tmux.launches.borrow();
        assert_eq!(launches.len(), 1);
        assert_eq!(launches[0].0, "/tmp/ws/feat-test");
        assert!(launches[0].1.ends_with(&["--resume".into(), "past".into()]));
    }

    #[tokio::test]
    async fn launch_succeeds_without_a_handle_when_the_pid_is_unreadable() {
        let f = fixture().await;
        let config = f.state.config.read().await.clone();
        let tmux = FakeTmux {
            pid_unreadable: true,
            ..Default::default()
        };
        let mut opened = OpenedSessions::new();
        let conn = f.state.db.lock().await;
        let req = OpenRepoSessionRequest::default();
        let out = open_and_link(&conn, &config, "r1", &req, &tmux, &mut opened).unwrap();
        assert_eq!(out.state, OpenedSessionState::Started);
        assert_eq!(out.handle, None);
        assert_eq!(out.remote_control_url, None);
        assert!(opened.is_empty());
    }

    #[tokio::test]
    async fn unsafe_window_names_are_refused_before_anything_launches() {
        let f = fixture().await;
        let config = f.state.config.read().await.clone();
        let tmux = FakeTmux::default();
        let mut opened = OpenedSessions::new();
        let conn = f.state.db.lock().await;
        let mut open = |window: &str| {
            let req = OpenRepoSessionRequest {
                window: Some(window.into()),
                ..Default::default()
            };
            open_and_link(&conn, &config, "r1", &req, &tmux, &mut opened)
        };

        for window in [
            "#(touch${IFS}/tmp/x)",
            "a;b",
            "$(id)",
            "`id`",
            "#{pid}",
            "a b",
        ] {
            assert!(
                matches!(open(window), Err(ConductorError::InvalidInput(_))),
                "{window}"
            );
        }
        assert!(tmux.launches.borrow().is_empty());

        let out = open("My_window-2").unwrap();
        assert!(out.attach_command.unwrap().ends_with(":My_window-2"));
    }

    #[test]
    fn openapi_covers_both_routes() {
        use utoipa::OpenApi;

        let doc = serde_json::to_value(crate::openapi::ApiDoc::openapi()).unwrap();
        assert!(doc["paths"]["/api/repos/{id}/sessions"]["post"].is_object());
        assert!(doc["paths"]["/api/sessions/{handle}"]["get"].is_object());
        for schema in [
            "OpenRepoSessionRequest",
            "OpenRepoSessionResponse",
            "OpenedSessionState",
            "SessionLinkResponse",
        ] {
            assert!(
                doc["components"]["schemas"][schema].is_object(),
                "{schema} is missing"
            );
        }
    }
}
