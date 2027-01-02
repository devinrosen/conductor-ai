use serde_json::json;

use super::*;
use crate::config::Config;
use crate::queue::runner::runner_status;
use crate::queue::{snapshot, status_json};
use crate::test_helpers::create_test_conn;
use crate::test_helpers::queue_fixture as fx;

/// Every open item of the fixture as read here, and as another machine reads it from the JSON:
/// the same row, `in_flight` included.
fn assert_both_sources_agree(conn: &rusqlite::Connection, what: &str) {
    let now = Utc::now();
    let entries = snapshot(conn, &Config::default()).unwrap();
    let runner = runner_status(conn).unwrap();
    let pause = runner.pause.as_ref();
    let json = status_json(&entries, &runner);
    let details = json["items"].as_array().unwrap();
    assert!(entries.len() > 20, "{what}: {} items", entries.len());
    assert_eq!(entries.len(), details.len());
    for (entry, detail) in entries.iter().zip(details) {
        let here = StatusRow::of_entry(entry, pause, now);
        let there = StatusRow::of_detail(detail, pause, now);
        assert_eq!(here, there, "{what}: {}", entry.item.label());
    }
    let under_way = details
        .iter()
        .any(|detail| StatusRow::of_detail(detail, pause, now).under_way);
    assert_eq!(json["in_flight"], under_way, "{what}");
}

#[test]
fn an_item_read_here_and_its_json_give_the_same_row() {
    let conn = create_test_conn();
    fx::seed_at(&conn, Utc::now());
    assert_both_sources_agree(&conn, "running");
    fx::pause_at(&conn, Utc::now());
    assert_both_sources_agree(&conn, "paused");
    fx::pause_except_at(&conn, Utc::now());
    assert_both_sources_agree(&conn, "paused except for a ticket");
}

#[test]
fn an_item_with_an_unknown_state_and_missing_fields_still_shows() {
    let now = Utc::now();
    let detail = json!({
        "position": 3,
        "repo": "my-app",
        "ticket": "41",
        "state": "levitating",
        "needs_person": true,
        "person_request": {"kind": "sing", "asks": "Sing for it"},
    });
    let row = StatusRow::of_detail(&detail, None, now);
    assert_eq!(row.position, 3);
    assert_eq!(row.brief.ticket, "my-app#41");
    assert_eq!(row.brief.state, "levitating");
    assert_eq!(row.brief.reason.as_deref(), Some("Sing for it"));
    assert_eq!(row.tone, RowTone::WaitingForPerson);
    assert!(!row.finished && !row.under_way);

    let empty = StatusRow::of_detail(&json!({}), None, now);
    assert_eq!(empty.brief.state, "unknown");
    assert_eq!(empty.tone, RowTone::Muted);
}
