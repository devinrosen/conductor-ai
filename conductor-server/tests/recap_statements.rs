//! `GET /api/queue/recap` runs a fixed number of statements (#4493): the same with 5 and with 50
//! merged items in the window, and with 5 and with 50 unfinished items (#4562), and at most
//! [`LIMIT`], apart from those that opening its connection runs.

use std::net::SocketAddr;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use chrono::{DateTime, Duration, Utc};
use conductor_core::config::Config;
use conductor_core::queue::{self, ParkedFrom, QueueState};
use conductor_core::test_helpers::{
    insert_test_repo, insert_test_wf_run, insert_test_wf_step, TestDb,
};
use rusqlite::Connection;
use serde_json::Value;

use conductor_server::auth::KeyCheck;
use conductor_server::checks::with_checks;
use conductor_server::fallback::app_router;
use conductor_server::pools;
use conductor_server::state::AppState;

conductor_core::isolate_test_home!();

/// The most statements one recap may run, apart from opening its connection.
const LIMIT: u64 = 50;

/// The route template the timings report has.
const ROUTE: &str = "/api/queue/recap";

/// The statements that opening a connection to `db` runs.
fn statements_to_open(db: &Path) -> u64 {
    let sink = Arc::new(AtomicU64::new(0));
    conductor_core::db::with_statement_sink(&sink, || {
        conductor_core::db::open_database(db).unwrap();
    });
    sink.load(Ordering::Relaxed)
}

/// `merged` items of `alpha` merged in the 12 hours before `now`, each with three ended runs that
/// have current figures, a child run, an agent's cost and a failed start; and the same other items
/// whatever `merged` is: one at a waiting person gate, one parked as failed, one added in the
/// window, and a usage hold. Then `unfinished` more items, at a gate, failed and running by turns.
fn seed(conn: &Connection, merged: usize, unfinished: usize, now: DateTime<Utc>) {
    insert_test_repo(conn, "r1", "alpha", "/nonexistent/recap-statements");
    for i in 0..merged {
        let at = now - Duration::minutes(10 * (i as i64 + 1));
        queue::insert_costed_merge(conn, "r1", &format!("m-{i}"), at);
    }

    let hours_ago = |h: i64| now - Duration::hours(h);
    let (gated, _) = queue::insert_item_on_base(conn, "r1", "gated", "main", hours_ago(2));
    insert_test_wf_run(conn, "run-gated", "ticket-to-pr", "waiting", None);
    insert_test_wf_step(
        conn,
        "gate-gated",
        "run-gated",
        "review",
        "gate",
        "waiting",
        2,
        &hours_ago(1).to_rfc3339(),
        None,
        None,
    );
    conn.execute(
        "UPDATE workflow_run_steps SET gate_type = 'human_approval' WHERE id = 'gate-gated'",
        [],
    )
    .unwrap();
    queue::edit_item(conn, &gated, |item| {
        item.state = QueueState::Gated;
        item.workflow_run_id = Some("run-gated".into());
    })
    .unwrap();

    let (failed, _) = queue::insert_item_on_base(conn, "r1", "failed", "main", hours_ago(3));
    queue::park_item(
        conn,
        &failed,
        "tests failed",
        ParkedFrom::Run,
        None,
        None,
        None,
    )
    .unwrap();

    queue::insert_item_on_base(conn, "r1", "added", "main", hours_ago(1));
    queue::insert_hold_log(conn, hours_ago(4), hours_ago(3));
    queue::insert_unfinished_items(conn, "r1", unfinished, now);
}

async fn timings(client: &reqwest::Client, base: &str) -> Value {
    let resp = client
        .get(format!("{base}/api/debug/timings"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    resp.json().await.unwrap()
}

fn route_entry(report: &Value) -> Option<&Value> {
    report["routes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["route"] == ROUTE && r["method"] == "GET")
}

/// The statements one `GET /api/queue/recap` of the last day runs, less those of opening its
/// connection, on a server over a database seeded with `merged` merged and `unfinished` more
/// unfinished items.
async fn statements_of_recap(merged: usize, unfinished: usize) -> u64 {
    let tmp = TestDb::new();
    let db_path = tmp.path().to_path_buf();
    let conn = conductor_core::db::open_database(&db_path).unwrap();
    let now = Utc::now();
    seed(&conn, merged, unfinished, now);

    let state = AppState::new(conn, Config::default(), db_path.clone(), 64);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let config = pools::http_config([127, 0, 0, 1].into(), addr.port(), &[]).unwrap();
    let keys = KeyCheck::open(&db_path).unwrap();
    let app = with_checks(
        app_router(),
        &config,
        keys,
        addr.port(),
        state.timings.clone(),
    )
    .with_state(state);
    tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });
    let base = format!("http://{addr}");

    let client = reqwest::Client::new();
    let since = (now - Duration::hours(12)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let resp = client
        .get(format!("{base}{ROUTE}"))
        .query(&[("since", since.as_str())])
        .send()
        .await
        .unwrap();
    let status = resp.status();
    let body: Value = resp.json().await.unwrap();
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["totals"]["merged"], merged, "{body}");

    // The timings are recorded once the answer is sent: wait for them.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let report = loop {
        let report = timings(&client, &base).await;
        if route_entry(&report).is_some_and(|e| e["count"] == 1)
            || std::time::Instant::now() > deadline
        {
            break report;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    };
    let entry = route_entry(&report).unwrap_or_else(|| panic!("{report}"));
    assert_eq!(entry["count"], 1, "{entry}");
    let total = entry["max_statements"].as_u64().unwrap();
    let open = statements_to_open(&db_path);
    drop(tmp);
    total
        .checked_sub(open)
        .unwrap_or_else(|| panic!("{total} statements, {open} to open"))
}

#[tokio::test]
async fn the_recap_runs_the_same_few_statements_for_any_number_of_merged_items() {
    let few = statements_of_recap(5, 0).await;
    let many = statements_of_recap(50, 0).await;
    assert!(
        few <= LIMIT,
        "{few} statements with 5 merged items, at most {LIMIT}"
    );
    assert_eq!(few, many, "5 merged items: {few} statements, 50: {many}");
}

/// A third of the unfinished items wait at a person gate, a third are parked as failed and a
/// third are running: the recap reads their facts for all of them at once (#4562).
#[tokio::test]
async fn the_recap_runs_the_same_few_statements_for_any_number_of_unfinished_items() {
    let few = statements_of_recap(0, 5).await;
    let many = statements_of_recap(0, 50).await;
    assert!(
        few <= LIMIT,
        "{few} statements with 5 unfinished items, at most {LIMIT}"
    );
    assert_eq!(few, many, "5 unfinished: {few} statements, 50: {many}");
}
