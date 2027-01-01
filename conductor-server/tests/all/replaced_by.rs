//! `replaced_by` (#4799) is on a run in the run list and in one run, as an object when a newer run
//! of its queue item replaced it and as `null` when nothing did, and the resume of a replaced run
//! is refused with 409 `run_not_resumable`.

use axum::body::Body;
use axum::http::Request;
use conductor_core::config::Config;
use conductor_core::queue::{self, QueueState};
use conductor_core::test_helpers::{
    insert_test_repo, insert_test_wf_run, insert_test_worktree, open_test_db_file,
    place_test_wf_run, set_test_wf_run_repo,
};
use conductor_server::routes::api_router;
use conductor_server::state::AppState;
use rusqlite::Connection;
use serde_json::{json, Value};
use tower::ServiceExt;

/// The status and JSON answer to `method uri` with the JSON `body`.
async fn call(state: &AppState, method: &str, uri: &str, body: Option<Value>) -> (u16, Value) {
    let request = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .body(body.map_or_else(Body::empty, |body| Body::from(body.to_string())))
        .unwrap();
    let response = api_router()
        .with_state(state.clone())
        .oneshot(request)
        .await
        .unwrap();
    let status = response.status().as_u16();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let text = String::from_utf8_lossy(&body).to_string();
    let value =
        serde_json::from_str(&text).unwrap_or_else(|e| panic!("{method} {uri}: {e}: {text}"));
    (status, value)
}

/// A root `prepare-merge` run `id` in the worktree `worktree` of the repo `r1`, as `status`,
/// started at `started`.
fn prepare_merge(conn: &Connection, id: &str, worktree: &str, status: &str, started: &str) {
    insert_test_wf_run(conn, id, "prepare-merge", status, None);
    place_test_wf_run(conn, id, None, worktree);
    set_test_wf_run_repo(conn, id, "r1");
    conn.execute(
        "UPDATE workflow_runs SET started_at = ?2 WHERE id = ?1",
        [id, started],
    )
    .unwrap();
}

/// The queue item of ticket `ticket` of the repo `r1`, preparing in `worktree` with the
/// `prepare-merge` run `new`, and the stopped `prepare-merge` run `old` that `new` replaced.
pub(super) fn replaced_item(conn: &Connection, ticket: &str, worktree: &str, old: &str, new: &str) {
    prepare_merge(conn, old, worktree, "stopped", "2026-12-21T10:00:00Z");
    prepare_merge(conn, new, worktree, "running", "2026-12-21T11:00:00Z");
    let item = queue::insert_item(conn, "r1", ticket);
    queue::edit_item(conn, &item, |item| {
        item.state = QueueState::Preparing;
        item.worktree_id = Some(worktree.to_string());
        item.prepare_run_id = Some(new.to_string());
    })
    .unwrap();
}

#[tokio::test]
async fn a_replaced_run_names_its_replacement_on_both_routes_and_is_not_resumed() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("conductor.db");
    let conn = open_test_db_file(&path);
    insert_test_repo(&conn, "r1", "app", "/nonexistent/app");
    insert_test_worktree(&conn, "w1", "r1", "feat-41", "/nonexistent/w1");
    replaced_item(&conn, "41", "w1", "old", "new");
    let state = AppState::new(conn, Config::default(), path, 64);

    let expected = [("old", json!({"run_id": "new"})), ("new", Value::Null)];
    let (status, list) = call(
        &state,
        "GET",
        "/api/workflows/runs?status=stopped,running",
        None,
    )
    .await;
    assert_eq!(status, 200, "{list}");
    for (id, replaced_by) in &expected {
        let listed = list.as_array().unwrap().iter().find(|r| r["id"] == *id);
        let listed = listed.unwrap_or_else(|| panic!("{id} isn't listed: {list}"));
        // Always there, `null` included.
        assert_eq!(
            listed.get("replaced_by"),
            Some(replaced_by),
            "the list: {listed}"
        );

        let uri = format!("/api/workflows/runs/{id}");
        let (status, one) = call(&state, "GET", &uri, None).await;
        assert_eq!(status, 200, "{one}");
        assert_eq!(one.get("replaced_by"), Some(replaced_by), "one run: {one}");
    }

    let uri = "/api/workflows/runs/old/resume";
    let (status, body) = call(&state, "POST", uri, Some(json!({}))).await;
    assert_eq!(status, 409, "{body}");
    assert_eq!(body["code"], "run_not_resumable", "{body}");
    assert_eq!(
        body["error"], "Cannot resume workflow run old: run new of queue item app#41 replaced it.",
        "{body}"
    );
    let (_, one) = call(&state, "GET", "/api/workflows/runs/old", None).await;
    assert_eq!(one["status"], "stopped", "{one}");
}
