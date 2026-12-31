//! `GET /api/queue` never runs `gh` (#3817).
//!
//! A test binary of its own with a single test, not a module of `tests/all`, because it changes
//! `PATH` for the process: under plain `cargo test` the other tests there would see it.
#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use conductor_core::config::Config;
use conductor_core::queue::pools::open_pools;
use conductor_core::queue::{self, GhMergeLookup, QueueState};
use conductor_core::test_helpers::{insert_blocks_edge, insert_test_repo, make_ticket};
use conductor_core::tickets::TicketSyncer;
use conductor_server::auth::KeyCheck;
use conductor_server::fallback::app_router;
use conductor_server::state::AppState;
use conductor_server::{pools, queue_routes};
use http_body_util::BodyExt;
use tower::ServiceExt;

conductor_core::isolate_test_home!();

#[test]
fn queue_requests_never_run_gh() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("gh.log");
    let gh = dir.path().join("gh");
    let script = format!("#!/bin/sh\necho \"$@\" >> '{}'\nexit 1\n", log.display());
    std::fs::write(&gh, script).unwrap();
    std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut paths = vec![dir.path().to_path_buf()];
    paths.extend(std::env::split_paths(
        &std::env::var_os("PATH").unwrap_or_default(),
    ));
    // Before the runtime below starts any thread.
    std::env::set_var("PATH", std::env::join_paths(paths).unwrap());

    // An item blocked by a GitHub ticket that isn't queued: only GitHub knows if it merged.
    let db_path = dir.path().join("conductor.db");
    let conn = conductor_core::test_helpers::open_test_db_file(&db_path);
    let config = Config::default();
    insert_test_repo(&conn, "r1", "alpha", "/tmp/queue-without-github");
    let syncer = TicketSyncer::new(&conn);
    syncer
        .upsert_tickets("r1", &[make_ticket("1", "blocker"), make_ticket("2", "it")])
        .unwrap();
    let blocker = syncer.get_by_source_id("r1", "1").unwrap();
    let ticket = syncer.get_by_source_id("r1", "2").unwrap();
    insert_blocks_edge(&conn, &blocker.id, &ticket.id);
    let repo = queue::find_repo(&conn, &config, "alpha").unwrap();
    queue::add_items(&conn, &repo, &[ticket], "main", "ticket-to-pr").unwrap();

    let state_conn = conductor_core::db::open_database(&db_path).unwrap();
    let http = pools::http_config([127, 0, 0, 1].into(), 3000, &[]).unwrap();
    let keys = KeyCheck::open(&db_path).unwrap();
    let queue = queue_routes::router(open_pools(&db_path).unwrap(), http, keys);
    let app = app_router().merge(queue).with_state(AppState::new(
        state_conn,
        config.clone(),
        db_path,
        16,
    ));
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        for _ in 0..3 {
            let request = Request::get("/api/queue")
                .header("host", "localhost:3000")
                .body(Body::empty())
                .unwrap();
            let response = app.clone().oneshot(request).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let bytes = response.into_body().collect().await.unwrap().to_bytes();
            let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            let item = &body["items"][0];
            assert_eq!(item["wait"]["wait"], "blocker", "{body}");
            assert_eq!(item["detail"]["waiting_on"][0]["ticket"], "1", "{body}");
        }
    });
    let calls = || std::fs::read_to_string(&log).unwrap_or_default();
    assert_eq!(calls(), "");

    // The same data does make `queue status` ask, so the script would have caught a call.
    let entries = queue::refresh(&conn, &config, &GhMergeLookup::new()).unwrap();
    assert_eq!(entries[0].item.state, QueueState::Pending);
    assert!(calls().contains("pr list"), "{}", calls());
}
