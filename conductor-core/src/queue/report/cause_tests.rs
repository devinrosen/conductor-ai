//! The labels of a pause and a wait for a release (#4700), and the split of a stretch where its
//! cause changes. The labels of the other causes are in `tests.rs`.

use super::causes::{layered, release_waits, split, ReleaseWait};
use super::*;
use crate::queue::runkon::item::AfterRelease;
use crate::queue::{
    edit_item, insert_item_on_base, pause_queue, record_action, record_pause, remove_item,
    ActionRecord, Caller, PauseRequest, QueueActionKind,
};
use crate::test_helpers::{create_test_conn, insert_test_repo};

const BASE: &str = "release/1.2.0";

/// `secs` seconds after 2026-12-30 21:00 UTC.
fn at_secs(secs: i64) -> DateTime<Utc> {
    "2026-12-30T21:00:00Z".parse::<DateTime<Utc>>().unwrap() + Duration::seconds(secs)
}

/// `min` minutes after 2026-12-30 21:00 UTC.
fn at(min: i64) -> DateTime<Utc> {
    at_secs(min * 60)
}

/// The repo `alpha` with ticket #1 of the milestone queued at minute 0, and no run: nothing runs
/// from then until the report's time.
fn queued() -> (Connection, String) {
    let conn = create_test_conn();
    insert_test_repo(&conn, "r1", "alpha", "/nonexistent/alpha");
    let (item, _) = insert_item_on_base(&conn, "r1", "1", BASE, at(0));
    (conn, item)
}

/// The stretches of the report at minute 60, as `(from, to, label)` in minutes.
fn labels_at_60(conn: &Connection) -> Vec<(DateTime<Utc>, DateTime<Utc>, String)> {
    milestone_report(conn, &Config::default(), "alpha", "1.2.0", at(60))
        .unwrap()
        .unwrap()
        .idle
        .into_iter()
        .map(|s| {
            (
                parse_time(&s.from).unwrap(),
                parse_time(&s.to).unwrap(),
                s.label,
            )
        })
        .collect()
}

fn stretch(from: i64, to: i64, label: &str) -> (DateTime<Utc>, DateTime<Utc>, String) {
    (at(from), at(to), label.to_string())
}

/// A `pause` row at `secs` seconds, with `reason` and `detail`.
fn pause_row(conn: &Connection, secs: i64, reason: Option<&str>, detail: Option<String>) {
    let record = ActionRecord {
        detail,
        ..Default::default()
    };
    let record = record.with_note(reason);
    record_action(
        conn,
        Caller::person(),
        QueueActionKind::Pause,
        record,
        at_secs(secs),
    );
}

fn resume_row(conn: &Connection, secs: i64) {
    let record = ActionRecord::default();
    record_action(
        conn,
        Caller::person(),
        QueueActionKind::Resume,
        record,
        at_secs(secs),
    );
}

/// The item `item` waits for release `version`, which the runner saw ship at `shipped_at`; it
/// still waits when that is `None`.
fn waits_for(conn: &Connection, item: &str, version: &str, shipped_at: Option<DateTime<Utc>>) {
    edit_item(conn, item, |i| {
        i.after_release = Some(AfterRelease {
            version: version.into(),
            shipped: shipped_at.is_some(),
            open_at_ship: Vec::new(),
            shipped_at,
        })
    })
    .unwrap();
}

#[test]
fn a_pause_with_a_reason_labels_the_stretch_with_it() {
    let (conn, _) = queued();
    let reason = "0.52.0 starts after\n  0.51.0 is installed";
    pause_row(&conn, 0, Some(reason), None);
    resume_row(&conn, 60 * 60);
    assert_eq!(
        labels_at_60(&conn),
        [stretch(
            0,
            60,
            "paused: 0.52.0 starts after 0.51.0 is installed"
        )]
    );
}

#[test]
fn a_pause_without_a_reason_is_paused() {
    let (conn, _) = queued();
    // Still in force at the report's time.
    pause_row(&conn, 0, None, None);
    assert_eq!(labels_at_60(&conn), [stretch(0, 60, "paused")]);
}

#[test]
fn a_pause_for_a_while_ends_by_itself() {
    let (conn, item) = queued();
    let request = PauseRequest {
        reason: Some("release".into()),
        for_: Some("30m".into()),
        ..Default::default()
    };
    pause_queue(&conn, &request, at(0)).unwrap();
    record_pause(&conn, Caller::person(), at(0));
    // Alone it covers half the stretch, which keeps its old label.
    assert_eq!(labels_at_60(&conn), [stretch(0, 60, "unknown")]);

    // With a wait for a release after it, the stretch is split where the pause ended.
    waits_for(&conn, &item, "0.51.0", Some(at(60)));
    assert_eq!(
        labels_at_60(&conn),
        [
            stretch(0, 30, "paused: release"),
            stretch(30, 60, "waits for release 0.51.0"),
        ]
    );
}

#[test]
fn a_wait_for_a_release_labels_the_stretch_with_its_version() {
    let (conn, item) = queued();
    waits_for(&conn, &item, "0.51.0", Some(at_secs(59 * 60 + 30)));
    assert_eq!(
        labels_at_60(&conn),
        [stretch(0, 60, "waits for release 0.51.0")]
    );

    // A release that hasn't shipped yet: the wait goes on.
    waits_for(&conn, &item, "0.51.0", None);
    assert_eq!(
        labels_at_60(&conn),
        [stretch(0, 60, "waits for release 0.51.0")]
    );
}

#[test]
fn a_wait_for_a_release_then_a_pause_is_two_stretches() {
    let (conn, item) = queued();
    waits_for(&conn, &item, "0.51.0", Some(at(30)));
    pause_row(&conn, 30 * 60, Some("install"), None);
    assert_eq!(
        labels_at_60(&conn),
        [
            stretch(0, 30, "waits for release 0.51.0"),
            stretch(30, 60, "paused: install"),
        ]
    );
}

#[test]
fn a_pause_during_a_wait_for_a_release_is_paused_then_the_wait() {
    let (conn, item) = queued();
    waits_for(&conn, &item, "0.51.0", Some(at(60)));
    pause_row(&conn, 0, Some("release"), None);
    resume_row(&conn, 30 * 60);
    assert_eq!(
        labels_at_60(&conn),
        [
            stretch(0, 30, "paused: release"),
            stretch(30, 60, "waits for release 0.51.0"),
        ]
    );

    // A pause in the middle of the wait: the wait on each side of it.
    let (conn, item) = queued();
    waits_for(&conn, &item, "0.51.0", Some(at(60)));
    pause_row(&conn, 20 * 60, Some("release"), None);
    resume_row(&conn, 40 * 60);
    assert_eq!(
        labels_at_60(&conn),
        [
            stretch(0, 20, "waits for release 0.51.0"),
            stretch(20, 40, "paused: release"),
            stretch(40, 60, "waits for release 0.51.0"),
        ]
    );
}

#[test]
fn a_second_pause_with_another_reason_is_a_second_stretch() {
    let (conn, _) = queued();
    pause_row(&conn, 0, Some("one"), None);
    pause_row(&conn, 25 * 60, Some("two"), None);
    resume_row(&conn, 60 * 60);
    assert_eq!(
        labels_at_60(&conn),
        [
            stretch(0, 25, "paused: one"),
            stretch(25, 60, "paused: two")
        ]
    );
}

#[test]
fn a_stretch_covered_only_in_part_keeps_its_old_label() {
    let (conn, _) = queued();
    pause_row(&conn, 10 * 60, Some("release"), None);
    resume_row(&conn, 40 * 60);
    assert_eq!(labels_at_60(&conn), [stretch(0, 60, "unknown")]);
}

#[test]
fn a_release_shipped_without_a_time_is_unknown() {
    let (conn, item) = queued();
    edit_item(&conn, &item, |i| {
        i.after_release = Some(AfterRelease {
            version: "0.51.0".into(),
            shipped: true,
            open_at_ship: Vec::new(),
            shipped_at: None,
        })
    })
    .unwrap();
    assert_eq!(labels_at_60(&conn), [stretch(0, 60, "unknown")]);
}

#[test]
fn every_ticket_that_hadnt_ended_has_to_wait_for_the_release() {
    let (conn, item) = queued();
    waits_for(&conn, &item, "0.51.0", Some(at(60)));
    let (other, _) = insert_item_on_base(&conn, "r1", "2", BASE, at(0));
    // A ticket that doesn't wait for it.
    assert_eq!(labels_at_60(&conn), [stretch(0, 60, "unknown")]);
    // Removed from the queue, it doesn't count.
    remove_item(&conn, &other).unwrap();
    assert_eq!(
        labels_at_60(&conn),
        [stretch(0, 60, "waits for release 0.51.0")]
    );
}

#[test]
fn a_pause_that_left_out_a_ticket_of_the_milestone_doesnt_count() {
    let (conn, _) = queued();
    pause_row(
        &conn,
        0,
        Some("release"),
        Some(r#"{"except":["1"]}"#.into()),
    );
    assert_eq!(labels_at_60(&conn), [stretch(0, 60, "unknown")]);

    let (conn, _) = queued();
    pause_row(
        &conn,
        0,
        Some("release"),
        Some(r#"{"except":["beta#1","7"]}"#.into()),
    );
    assert_eq!(labels_at_60(&conn), [stretch(0, 60, "paused: release")]);
}

#[test]
fn a_minute_at_each_end_is_absorbed() {
    let (conn, _) = queued();
    pause_row(&conn, 60, Some("release"), None);
    resume_row(&conn, 59 * 60);
    assert_eq!(labels_at_60(&conn), [stretch(0, 60, "paused: release")]);

    let (conn, _) = queued();
    pause_row(&conn, 61, Some("release"), None);
    assert_eq!(labels_at_60(&conn), [stretch(0, 60, "unknown")]);
}

fn iv(from: i64, to: i64) -> Interval {
    Interval::new(at_secs(from), at_secs(to))
}

fn ticket(id: &str, merged: Option<i64>) -> Ticket {
    Ticket {
        id: id.to_string(),
        source_id: id.to_string(),
        merged: merged.map(at_secs),
        ..Default::default()
    }
}

fn item(ticket: &str, queued: i64, wait: ReleaseWait) -> ItemWait {
    ItemWait {
        ticket_id: ticket.to_string(),
        queued: at_secs(queued),
        wait,
    }
}

fn waits(version: &str, until: Option<i64>) -> ReleaseWait {
    ReleaseWait::Waits {
        version: version.to_string(),
        until: until.map(at_secs),
    }
}

fn piece(from: i64, to: i64, label: &str) -> (Interval, String) {
    (iv(from, to), label.to_string())
}

#[test]
fn a_release_wait_holds_while_every_item_left_waits_for_it() {
    let window = iv(0, 1000);
    let tickets = [ticket("a", Some(600)), ticket("b", None), ticket("c", None)];
    let items = [
        item("a", 0, waits("1.0.0", Some(400))),
        item("b", 100, waits("1.0.0", None)),
        // Queued later, without a wait.
        item("c", 800, ReleaseWait::NotWaiting),
    ];
    assert_eq!(
        release_waits(&items, &tickets, window),
        // From 400 `a` no longer waits, until it merges at 600; `c` comes at 800.
        [
            piece(0, 400, "waits for release 1.0.0"),
            piece(600, 800, "waits for release 1.0.0"),
        ]
    );

    // Two items that wait for different releases.
    let items = [
        item("b", 0, waits("1.0.0", None)),
        item("c", 500, waits("1.1.0", None)),
    ];
    assert_eq!(
        release_waits(&items, &tickets, window),
        [piece(0, 500, "waits for release 1.0.0")]
    );

    let items = [item("b", 0, ReleaseWait::EndUnknown)];
    assert!(release_waits(&items, &tickets, window).is_empty());
    assert!(release_waits(&[], &tickets, window).is_empty());
}

#[test]
fn the_layers_split_a_stretch_with_the_earlier_one_first() {
    let stretch = iv(1000, 2000);
    let holds = [piece(900, 1200, USAGE_LIMIT)];
    let pauses = [piece(1100, 1500, "paused")];
    let releases = [piece(0, 1980, "waits for release 1.0.0")];
    let pieces = layered(stretch, &[&holds, &pauses, &releases]);
    assert_eq!(
        split(stretch, &pieces),
        Some(vec![
            piece(1000, 1200, USAGE_LIMIT),
            piece(1200, 1500, "paused"),
            piece(1500, 2000, "waits for release 1.0.0"),
        ])
    );

    // A gap of a minute between two pieces goes to the first; of more, nothing is split.
    let gap = [piece(1000, 1500, "paused"), piece(1560, 2000, "paused: x")];
    assert_eq!(
        split(stretch, &layered(stretch, &[&gap])),
        Some(vec![
            piece(1000, 1560, "paused"),
            piece(1560, 2000, "paused: x")
        ])
    );
    let wide = [piece(1000, 1500, "paused"), piece(1561, 2000, "paused")];
    assert_eq!(split(stretch, &layered(stretch, &[&wide])), None);
    assert_eq!(split(stretch, &[]), None);

    // Neighbours of the same label are one part.
    let same = [piece(1000, 1500, "paused"), piece(1500, 2000, "paused")];
    assert_eq!(
        split(stretch, &layered(stretch, &[&same])),
        Some(vec![piece(1000, 2000, "paused")])
    );
}
