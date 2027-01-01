//! `releases_milestone` (#4716) is the same in the run list, in one run and in the
//! `workflow_run_status_changed` event, and `null` for a run of another workflow.

use std::time::Duration;

use axum::body::Body;
use axum::http::Request;
use chrono::Utc;
use conductor_core::config::Config;
use conductor_core::milestones::test_support::{store_synced, SeedMilestone};
use conductor_core::test_helpers::{
    insert_test_repo, insert_test_worktree, open_test_db_file, seed_workflow_run_on_worktree,
    set_test_wf_run_repo,
};
use conductor_core::workflow::WorkflowRunStatus;
use conductor_server::routes::api_router;
use conductor_server::state::AppState;
use serde_json::{json, Value};
use tower::ServiceExt;

/// The JSON answer to `method uri`, which must succeed.
async fn call(state: &AppState, method: &str, uri: &str) -> Value {
    let request = Request::builder()
        .method(method)
        .uri(uri)
        .body(Body::empty())
        .unwrap();
    let response = api_router()
        .with_state(state.clone())
        .oneshot(request)
        .await
        .unwrap();
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let text = String::from_utf8_lossy(&body).to_string();
    assert_eq!(status, 200, "{method} {uri}: {text}");
    serde_json::from_str(&text).unwrap()
}

/// A running run of `workflow` in the worktree `w1` of the repo `r1`, on the base `base`.
fn running(conn: &rusqlite::Connection, workflow: &str, base: &str) -> String {
    let id = seed_workflow_run_on_worktree(
        conn,
        "w1",
        workflow,
        WorkflowRunStatus::Running,
        None,
        Some(base),
    );
    set_test_wf_run_repo(conn, &id, "r1");
    id
}

#[tokio::test]
async fn the_run_list_one_run_and_the_live_event_give_the_same_releases_milestone() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("conductor.db");
    let conn = open_test_db_file(&path);
    insert_test_repo(&conn, "r1", "app", "/nonexistent/app");
    insert_test_worktree(&conn, "w1", "r1", "feat-1", "/nonexistent/w1");
    let milestones = [SeedMilestone::new("acme/app", 28, "1.19.1", None)];
    store_synced(&conn, "r1", "acme/app", &milestones, &[], Utc::now());
    let release = running(&conn, "release", "release/1.19.1");
    let other = running(&conn, "ticket-to-pr", "release/1.19.1");
    let state = AppState::new(conn, Config::default(), path, 64);

    let expected = [
        (
            release,
            json!({"repo": "app", "number": 28, "title": "1.19.1"}),
        ),
        (other, Value::Null),
    ];
    let list = call(&state, "GET", "/api/workflows/runs").await;
    let mut events = state.events.subscribe();
    for (id, milestone) in &expected {
        let listed = list.as_array().unwrap().iter().find(|r| r["id"] == *id);
        let listed = listed.unwrap_or_else(|| panic!("{id} isn't listed: {list}"));
        assert_eq!(
            listed["releases_milestone"], *milestone,
            "the list: {listed}"
        );

        let one = call(&state, "GET", &format!("/api/workflows/runs/{id}")).await;
        assert_eq!(one["releases_milestone"], *milestone, "one run: {one}");

        call(&state, "POST", &format!("/api/workflows/runs/{id}/cancel")).await;
        // The event itself, as the stream sends it.
        let sent = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let event = events.recv().await.unwrap();
                if event.event_name() == "workflow_run_status_changed" {
                    let json = serde_json::to_value(&event).unwrap();
                    if json["data"]["run_id"] == *id {
                        return json;
                    }
                }
            }
        });
        let sent = sent.await.expect("the cancel sends the event");
        assert_eq!(
            sent["data"]["releases_milestone"], *milestone,
            "the event: {sent}"
        );
    }
}
