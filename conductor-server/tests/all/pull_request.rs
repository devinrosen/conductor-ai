//! `pull_request` of a run (#4794) is the same in the run list and in one run: an object for a
//! run about a PR, and `null`, with the key there, for a run without one.

use std::collections::HashMap;

use axum::body::Body;
use axum::http::Request;
use conductor_core::config::Config;
use conductor_core::test_helpers::{
    insert_test_repo, insert_test_worktree, open_test_db_file, seed_workflow_run_on_worktree,
    set_test_wf_run_repo,
};
use conductor_core::workflow::WorkflowRunStatus;
use conductor_server::routes::api_router;
use conductor_server::state::AppState;
use serde_json::{json, Value};
use tower::ServiceExt;

/// The JSON answer to `GET uri`, which must succeed.
async fn get(state: &AppState, uri: &str) -> Value {
    let request = Request::builder()
        .method("GET")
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
    assert_eq!(status, 200, "GET {uri}: {text}");
    serde_json::from_str(&text).unwrap()
}

/// A running run in the worktree `w1` of the repo `r1`, with `inputs`.
fn running(conn: &rusqlite::Connection, inputs: &[(&str, &str)]) -> String {
    let id = seed_workflow_run_on_worktree(
        conn,
        "w1",
        "release",
        WorkflowRunStatus::Running,
        None,
        Some("release/1.0.0"),
    );
    set_test_wf_run_repo(conn, &id, "r1");
    let inputs: HashMap<String, String> = inputs
        .iter()
        .map(|(name, value)| (name.to_string(), value.to_string()))
        .collect();
    conductor_core::workflow::set_workflow_run_inputs(conn, &id, &inputs).unwrap();
    id
}

#[tokio::test]
async fn the_run_list_and_one_run_give_the_pull_request_or_null() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("conductor.db");
    let conn = open_test_db_file(&path);
    insert_test_repo(&conn, "r1", "app", "/nonexistent/app");
    insert_test_worktree(&conn, "w1", "r1", "feat-1", "/nonexistent/w1");
    let with_pr = running(&conn, &[("pr_number", "4790")]);
    let without = running(&conn, &[]);
    let state = AppState::new(conn, Config::default(), path, 64);

    let expected = [
        (
            with_pr,
            json!({"number": 4790, "url": "https://github.com/test/repo/pull/4790"}),
        ),
        (without, Value::Null),
    ];
    let list = get(&state, "/api/workflows/runs").await;
    for (id, pull_request) in &expected {
        let listed = list.as_array().unwrap().iter().find(|r| r["id"] == *id);
        let listed = listed.unwrap_or_else(|| panic!("{id} isn't listed: {list}"));
        assert!(listed.get("pull_request").is_some(), "the list: {listed}");
        assert_eq!(listed["pull_request"], *pull_request, "the list: {listed}");

        let one = get(&state, &format!("/api/workflows/runs/{id}")).await;
        assert!(one.get("pull_request").is_some(), "one run: {one}");
        assert_eq!(one["pull_request"], *pull_request, "one run: {one}");
    }
}
