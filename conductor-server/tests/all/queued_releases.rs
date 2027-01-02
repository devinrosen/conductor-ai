//! `GET /api/queue` shows each form of a queued release (#4454) in `runner_status.releases[]
//! .queued`: waiting, running with its run and failed with its reason. A release that isn't queued
//! has `null` there, which the `queue` golden of `queue_contract` shows.

use axum::body::Body;
use axum::http::Request;
use conductor_core::config::Config;
use conductor_core::test_helpers::{insert_test_repo, open_test_db_file};
use conductor_server::routes::api_router;
use conductor_server::state::AppState;
use serde_json::{json, Value};
use tower::ServiceExt;

#[tokio::test]
async fn get_queue_shows_each_form_of_a_queued_release() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("conductor.db");
    let conn = open_test_db_file(&path);
    insert_test_repo(&conn, "r1", "app", "/nonexistent/app");
    conn.execute_batch(
        "INSERT INTO queue_releases (id, repo_id, version, state, run_id, reason, added_at) VALUES
           ('q1', 'r1', '1.0.0', 'waiting', NULL, NULL, '2026-12-01T00:00:00Z'),
           ('q2', 'r1', '1.1.0', 'running', 'run-1', NULL, '2026-12-01T00:00:00Z'),
           ('q3', 'r1', '1.2.0', 'failed', 'run-2', 'rejected at the gate: not yet',
            '2026-12-01T00:00:00Z'),
           ('q4', 'r1', '1.3.0', 'failed', NULL, 'the worktree chore-release-1.3.0 has uncommitted changes',
            '2026-12-01T00:00:00Z'),
           ('q5', 'r1', '0.9.0', 'done', 'run-0', NULL, '2026-11-01T00:00:00Z');",
    )
    .unwrap();
    let state = AppState::new(conn, Config::default(), path, 64);

    let request = Request::builder()
        .method("GET")
        .uri("/api/queue")
        .header("host", "127.0.0.1:4000")
        .body(Body::empty())
        .unwrap();
    let response = api_router()
        .with_state(state)
        .oneshot(request)
        .await
        .unwrap();
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let text = String::from_utf8_lossy(&body).to_string();
    assert_eq!(status, 200, "{text}");
    let view: Value = serde_json::from_str(&text).unwrap();
    let releases = view["runner_status"]["releases"].as_array().unwrap();
    let queued = |version: &str| {
        let release = releases.iter().find(|r| r["version"] == version);
        let release = release.unwrap_or_else(|| panic!("{version} isn't listed: {text}"));
        assert_eq!(release["repo"], "app");
        release["queued"].clone()
    };
    let strip = |mut v: Value| {
        let object = v.as_object_mut().unwrap();
        assert!(object.remove("id").unwrap().is_string());
        assert!(object.remove("added_at").unwrap().is_string());
        v
    };
    assert_eq!(
        strip(queued("1.0.0")),
        json!({"state": {"kind": "waiting"}})
    );
    assert_eq!(
        strip(queued("1.1.0")),
        json!({"state": {"kind": "running", "run_id": "run-1"}})
    );
    assert_eq!(
        strip(queued("1.2.0")),
        json!({"state": {"kind": "failed", "run_id": "run-2",
                         "reason": "rejected at the gate: not yet"}})
    );
    assert_eq!(
        strip(queued("1.3.0")),
        json!({"state": {"kind": "failed", "run_id": null,
                         "reason": "the worktree chore-release-1.3.0 has uncommitted changes"}})
    );
    assert!(
        releases.iter().all(|r| r["version"] != "0.9.0"),
        "a shipped release isn't queued any more: {text}"
    );
}
