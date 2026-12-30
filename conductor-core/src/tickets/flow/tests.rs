use chrono::{FixedOffset, MappedLocalTime, NaiveDateTime, Weekday};
use rusqlite::{named_params, Connection};

use super::*;
use crate::test_helpers::{create_test_conn, insert_test_repo};

/// US Central time with its clock changes: from the second Sunday of March at 2:00 (08:00 UTC) to
/// the first Sunday of November at 2:00 (07:00 UTC) it is UTC−5, else UTC−6. A zone of our own,
/// so the tests need no time zone database.
#[derive(Debug, Clone, Copy)]
struct Central;

const CST: i32 = -6 * 3600;
const CDT: i32 = -5 * 3600;

fn nth_sunday(year: i32, month: u32, n: u8) -> NaiveDate {
    NaiveDate::from_weekday_of_month_opt(year, month, Weekday::Sun, n).unwrap()
}

impl Central {
    fn offset_at_utc(utc: &NaiveDateTime) -> FixedOffset {
        let year = utc.date().year();
        let starts = nth_sunday(year, 3, 2).and_hms_opt(8, 0, 0).unwrap();
        let ends = nth_sunday(year, 11, 1).and_hms_opt(7, 0, 0).unwrap();
        let secs = if starts <= *utc && *utc < ends {
            CDT
        } else {
            CST
        };
        FixedOffset::east_opt(secs).unwrap()
    }
}

impl TimeZone for Central {
    type Offset = FixedOffset;

    fn from_offset(_offset: &FixedOffset) -> Self {
        Central
    }

    fn offset_from_local_date(&self, local: &NaiveDate) -> MappedLocalTime<FixedOffset> {
        self.offset_from_local_datetime(&local.and_hms_opt(12, 0, 0).unwrap())
    }

    fn offset_from_local_datetime(&self, local: &NaiveDateTime) -> MappedLocalTime<FixedOffset> {
        // An offset fits when the instant it gives has that offset. CDT gives the earlier one.
        let fits: Vec<FixedOffset> = [CDT, CST]
            .into_iter()
            .map(|secs| FixedOffset::east_opt(secs).unwrap())
            .filter(|off| Self::offset_at_utc(&(*local - *off)) == *off)
            .collect();
        match fits.as_slice() {
            [] => MappedLocalTime::None,
            [one] => MappedLocalTime::Single(*one),
            [first, second, ..] => MappedLocalTime::Ambiguous(*first, *second),
        }
    }

    fn offset_from_utc_date(&self, utc: &NaiveDate) -> FixedOffset {
        Self::offset_at_utc(&utc.and_hms_opt(12, 0, 0).unwrap())
    }

    fn offset_from_utc_datetime(&self, utc: &NaiveDateTime) -> FixedOffset {
        Self::offset_at_utc(utc)
    }
}

fn at(rfc3339: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(rfc3339)
        .unwrap()
        .with_timezone(&Utc)
}

/// Wednesday, December 30, 2026, at noon in Chicago. Its week began on Monday, December 28.
fn now() -> DateTime<Utc> {
    at("2026-12-30T18:00:00Z")
}

fn db() -> Connection {
    let conn = create_test_conn();
    insert_test_repo(&conn, "r1", "alpha", "/tmp/alpha");
    conn
}

/// Record a read of the closed issues of `repo_id`: counting starts at `counting_from`, and the
/// last read started at `read_at`.
fn read(conn: &Connection, repo_id: &str, counting_from: &str, read_at: &str) {
    conn.execute(
        "INSERT INTO ticket_closed_reads (repo_id, counting_from, read_at)
         VALUES (:repo_id, :counting_from, :read_at)",
        named_params! { ":repo_id": repo_id, ":counting_from": counting_from, ":read_at": read_at },
    )
    .unwrap();
}

/// A stored ticket, as the sync leaves it.
struct Row<'a> {
    repo_id: &'a str,
    source_type: &'a str,
    number: &'a str,
    labels: &'a [&'a str],
    body: &'a str,
    filed_at: Option<&'a str>,
    /// When and how it closed (`done` or `not_planned`); `None` while open.
    closed: Option<(&'a str, &'a str)>,
}

impl Default for Row<'_> {
    fn default() -> Self {
        Row {
            repo_id: "r1",
            source_type: "github",
            number: "1",
            labels: &[],
            body: "",
            filed_at: None,
            closed: None,
        }
    }
}

fn insert(conn: &Connection, row: Row<'_>) {
    conn.execute(
        "INSERT INTO tickets (id, repo_id, source_type, source_id, title, body, state, labels,
                              synced_at, filed_at, closed_at, closed_as)
         VALUES (:id, :repo_id, :source_type, :source_id, 'title', :body, :state, :labels,
                 '2026-12-30T00:00:00Z', :filed_at, :closed_at, :closed_as)",
        named_params! {
            ":id": crate::new_id(),
            ":repo_id": row.repo_id,
            ":source_type": row.source_type,
            ":source_id": row.number,
            ":body": row.body,
            ":state": if row.closed.is_some() { "closed" } else { "open" },
            ":labels": serde_json::to_string(row.labels).unwrap(),
            ":filed_at": row.filed_at,
            ":closed_at": row.closed.map(|(at, _)| at),
            ":closed_as": row.closed.map(|(_, how)| how),
        },
    )
    .unwrap();
}

fn flow_at(conn: &Connection, weeks: usize, now: DateTime<Utc>) -> RepoFlow {
    let flow = ticket_flow(
        conn,
        &Config::default(),
        Some("alpha"),
        weeks,
        now,
        &Central,
    )
    .unwrap();
    assert_eq!(flow.repos.len(), 1);
    flow.repos.into_iter().next().unwrap()
}

fn week<'a>(flow: &'a RepoFlow, starts_at: &str) -> &'a FlowWeek {
    flow.weeks
        .iter()
        .find(|w| w.starts_at == starts_at)
        .unwrap_or_else(|| panic!("no week starts at {starts_at}: {:?}", flow.weeks))
}

fn counts(bug: usize, feature: usize, upkeep: usize, none: usize) -> KindCounts {
    KindCounts {
        bug,
        feature,
        upkeep,
        none,
    }
}

#[test]
fn the_test_zone_changes_its_clocks_on_the_right_days() {
    assert_eq!(
        local_midnight(&Central, NaiveDate::from_ymd_opt(2026, 11, 2).unwrap()),
        at("2026-11-02T06:00:00Z")
    );
    assert_eq!(
        local_midnight(&Central, NaiveDate::from_ymd_opt(2026, 10, 26).unwrap()),
        at("2026-10-26T05:00:00Z")
    );
    assert_eq!(
        local_midnight(&Central, NaiveDate::from_ymd_opt(2026, 3, 9).unwrap()),
        at("2026-03-09T05:00:00Z")
    );
    assert_eq!(
        local_midnight(&Central, NaiveDate::from_ymd_opt(2026, 3, 2).unwrap()),
        at("2026-03-02T06:00:00Z")
    );
}

#[test]
fn tickets_over_a_weeks_end_and_a_change_of_clocks_count_in_their_week() {
    let conn = db();
    read(&conn, "r1", "2025-12-01T00:00:00Z", "2026-12-30T17:00:00Z");
    let tickets = [
        // Sunday, December 27, 23:59:59 CST and Monday, December 28, 00:00 CST.
        ("1", "2026-12-28T05:59:59Z"),
        ("2", "2026-12-28T06:00:00Z"),
        // The clocks go back on Sunday, November 1. Sunday 23:30 CST, then Monday 00:30 CST.
        ("3", "2026-11-02T05:30:00Z"),
        ("4", "2026-11-02T06:30:00Z"),
        // The clocks go forward on Sunday, March 8. Sunday 23:30 CDT, then Monday 00:30 CDT.
        ("5", "2026-03-09T04:30:00Z"),
        ("6", "2026-03-09T05:30:00Z"),
    ];
    for (number, filed_at) in tickets {
        insert(
            &conn,
            Row {
                number,
                labels: &["bug"],
                filed_at: Some(filed_at),
                ..Row::default()
            },
        );
    }
    // Closed as done late on Sunday, November 1, and as not planned early on Monday, November 2.
    insert(
        &conn,
        Row {
            number: "7",
            labels: &["enhancement"],
            closed: Some(("2026-11-02T05:59:00Z", "done")),
            ..Row::default()
        },
    );
    insert(
        &conn,
        Row {
            number: "8",
            closed: Some(("2026-11-02T06:01:00Z", "not_planned")),
            ..Row::default()
        },
    );

    let flow = flow_at(&conn, 52, now());

    assert_eq!(
        flow.weeks.len(),
        53,
        "the week still going and 52 finished weeks"
    );
    assert_eq!(
        week(&flow, "2026-12-21T00:00:00-06:00").filed,
        counts(1, 0, 0, 0)
    );
    assert_eq!(
        week(&flow, "2026-12-28T00:00:00-06:00").filed,
        counts(1, 0, 0, 0)
    );
    let before_nov = week(&flow, "2026-10-26T00:00:00-05:00");
    assert_eq!(before_nov.ends_at, "2026-11-02T00:00:00-06:00");
    assert_eq!(before_nov.filed, counts(1, 0, 0, 0));
    assert_eq!(before_nov.done, counts(0, 1, 0, 0));
    assert_eq!(before_nov.not_planned, counts(0, 0, 0, 0));
    let after_nov = week(&flow, "2026-11-02T00:00:00-06:00");
    assert_eq!(after_nov.filed, counts(1, 0, 0, 0));
    assert_eq!(after_nov.done, counts(0, 0, 0, 0));
    assert_eq!(after_nov.not_planned, counts(0, 0, 0, 1));
    let before_mar = week(&flow, "2026-03-02T00:00:00-06:00");
    assert_eq!(before_mar.ends_at, "2026-03-09T00:00:00-05:00");
    assert_eq!(before_mar.filed, counts(1, 0, 0, 0));
    assert_eq!(
        week(&flow, "2026-03-09T00:00:00-05:00").filed,
        counts(1, 0, 0, 0)
    );
    let filed: usize = flow.weeks.iter().map(|w| w.filed.total()).sum();
    assert_eq!(filed, 6, "each ticket in one week");
}

#[test]
fn the_weeks_come_newest_first_with_the_week_still_going_first() {
    let conn = db();
    read(&conn, "r1", "2025-12-01T00:00:00Z", "2026-12-30T17:00:00Z");
    let flow = flow_at(&conn, 8, now());
    assert_eq!(flow.weeks.len(), 9);
    assert_eq!(flow.weeks[0].starts_at, "2026-12-28T00:00:00-06:00");
    assert_eq!(flow.weeks[0].ends_at, "2027-01-04T00:00:00-06:00");
    assert_eq!(flow.weeks[1].starts_at, "2026-12-21T00:00:00-06:00");
    assert_eq!(flow.weeks[8].starts_at, "2026-11-02T00:00:00-06:00");
    for pair in flow.weeks.windows(2) {
        assert_eq!(pair[1].ends_at, pair[0].starts_at);
    }
}

#[test]
fn weeks_1_gives_the_week_still_going_and_one_finished_week() {
    let conn = db();
    read(&conn, "r1", "2025-12-01T00:00:00Z", "2026-12-30T17:00:00Z");
    let flow = flow_at(&conn, 1, now());
    let spans: Vec<(&str, &str)> = flow
        .weeks
        .iter()
        .map(|w| (w.starts_at.as_str(), w.ends_at.as_str()))
        .collect();
    assert_eq!(
        spans,
        vec![
            ("2026-12-28T00:00:00-06:00", "2027-01-04T00:00:00-06:00"),
            ("2026-12-21T00:00:00-06:00", "2026-12-28T00:00:00-06:00"),
        ]
    );
}

#[test]
fn a_week_that_begins_before_counting_starts_is_left_out() {
    let conn = db();
    // Counting starts on Wednesday, December 9: the week of December 7 began before it.
    read(&conn, "r1", "2026-12-09T15:00:00Z", "2026-12-30T17:00:00Z");
    insert(
        &conn,
        Row {
            number: "1",
            filed_at: Some("2026-12-10T12:00:00Z"),
            ..Row::default()
        },
    );
    let flow = flow_at(&conn, 52, now());
    let starts: Vec<&str> = flow.weeks.iter().map(|w| w.starts_at.as_str()).collect();
    assert_eq!(
        starts,
        vec![
            "2026-12-28T00:00:00-06:00",
            "2026-12-21T00:00:00-06:00",
            "2026-12-14T00:00:00-06:00"
        ],
        "fewer weeks than asked for, and none shown as 0 before counting starts"
    );
    let filed: usize = flow.weeks.iter().map(|w| w.filed.total()).sum();
    assert_eq!(filed, 0, "the ticket of the week left out is in no week");
}

#[test]
fn a_week_that_begins_at_counting_start_is_shown() {
    let conn = db();
    read(&conn, "r1", "2026-12-21T06:00:00Z", "2026-12-30T17:00:00Z");
    let flow = flow_at(&conn, 8, now());
    assert_eq!(flow.weeks.len(), 2);
    assert_eq!(flow.weeks[1].starts_at, "2026-12-21T00:00:00-06:00");
}

#[test]
fn pace_leaves_out_what_was_filed_or_closed_today() {
    let conn = db();
    read(&conn, "r1", "2025-12-01T00:00:00Z", "2026-12-30T17:00:00Z");
    // The 14 whole days: from Wednesday, December 16, 00:00 CST (06:00 UTC) to today's midnight,
    // Wednesday, December 30, 00:00 CST (06:00 UTC).
    for (number, filed_at) in [
        ("1", "2026-12-16T06:00:00Z"),
        ("2", "2026-12-20T12:00:00Z"),
        ("3", "2026-12-24T12:00:00Z"),
        ("4", "2026-12-26T12:00:00Z"),
        ("5", "2026-12-28T12:00:00Z"),
        ("6", "2026-12-29T12:00:00Z"),
        ("7", "2026-12-30T05:59:59Z"),
        // Before the 14 days, and today.
        ("8", "2026-12-16T05:59:59Z"),
        ("9", "2026-12-30T06:00:00Z"),
        ("10", "2026-12-30T17:00:00Z"),
    ] {
        insert(
            &conn,
            Row {
                number,
                filed_at: Some(filed_at),
                ..Row::default()
            },
        );
    }
    for (number, closed_at, how) in [
        ("11", "2026-12-17T12:00:00Z", "done"),
        ("12", "2026-12-29T12:00:00Z", "not_planned"),
        // Today.
        ("13", "2026-12-30T07:00:00Z", "done"),
        ("14", "2026-12-30T16:00:00Z", "not_planned"),
    ] {
        insert(
            &conn,
            Row {
                number,
                closed: Some((closed_at, how)),
                ..Row::default()
            },
        );
    }

    let flow = flow_at(&conn, 8, now());
    let open = flow.open.unwrap();
    assert_eq!(open, counts(0, 0, 0, 10));
    let pace = flow.pace.unwrap();
    assert_eq!(pace.days, 14);
    // 7 filed in the 14 days, 2 closed: 0.5 and 0.142… a day. 10 open / 0.142… = 70 days.
    assert_eq!(pace.filed_per_day, 0.5);
    assert_eq!(pace.closed_per_day, 0.1);
    assert_eq!(
        pace.days_left,
        Some(70.0),
        "from closed_per_day before it is rounded"
    );
}

#[test]
fn a_day_with_a_change_of_clocks_is_one_day_of_the_pace() {
    let conn = db();
    read(&conn, "r1", "2025-12-01T00:00:00Z", "2026-11-10T17:00:00Z");
    // Tuesday, November 10, at noon: the 14 days run from Tuesday, October 27, 00:00 CDT
    // (05:00 UTC) to today's 00:00 CST (06:00 UTC), November 1 among them.
    let now = at("2026-11-10T18:00:00Z");
    for (number, closed_at) in [
        ("1", "2026-10-27T05:00:00Z"),
        ("2", "2026-11-01T06:30:00Z"),
        ("3", "2026-11-01T07:30:00Z"),
        ("4", "2026-11-10T05:59:59Z"),
        // Monday, October 26, 23:59 CDT, and today, 00:00 CST.
        ("5", "2026-10-27T04:59:00Z"),
        ("6", "2026-11-10T06:00:00Z"),
    ] {
        insert(
            &conn,
            Row {
                number,
                closed: Some((closed_at, "done")),
                ..Row::default()
            },
        );
    }
    let pace = flow_at(&conn, 8, now).pace.unwrap();
    // 4 closed over 14 days: 0.285… rounds to 0.3.
    assert_eq!(pace.closed_per_day, 0.3);
    assert_eq!(pace.days_left, Some(0.0), "nothing open");
}

#[test]
fn days_left_is_null_when_nothing_was_closed() {
    let conn = db();
    read(&conn, "r1", "2025-12-01T00:00:00Z", "2026-12-30T17:00:00Z");
    insert(
        &conn,
        Row {
            number: "1",
            labels: &["bug"],
            filed_at: Some("2026-12-20T12:00:00Z"),
            ..Row::default()
        },
    );
    let flow = flow_at(&conn, 8, now());
    let pace = flow.pace.unwrap();
    assert_eq!(pace.filed_per_day, 0.1);
    assert_eq!(pace.closed_per_day, 0.0);
    assert_eq!(pace.days_left, None);
    assert_eq!(flow.open, Some(counts(1, 0, 0, 0)));
    assert_eq!(flow.synced_at.as_deref(), Some("2026-12-30T11:00:00-06:00"));
}

#[test]
fn the_open_tickets_are_counted_by_kind() {
    let conn = db();
    read(&conn, "r1", "2025-12-01T00:00:00Z", "2026-12-30T17:00:00Z");
    for (number, labels) in [
        ("1", &["bug"][..]),
        ("2", &["bug", "enhancement"][..]),
        ("3", &["enhancement"][..]),
        ("4", &["documentation"][..]),
        ("5", &[][..]),
        ("6", &["qualified"][..]),
    ] {
        insert(
            &conn,
            Row {
                number,
                labels,
                ..Row::default()
            },
        );
    }
    insert(
        &conn,
        Row {
            number: "7",
            labels: &["bug"],
            closed: Some(("2026-12-29T12:00:00Z", "done")),
            ..Row::default()
        },
    );
    assert_eq!(flow_at(&conn, 8, now()).open, Some(counts(2, 1, 1, 2)));
}

#[test]
fn an_umbrella_by_its_label_or_by_a_parts_header_is_in_no_number() {
    let conn = db();
    read(&conn, "r1", "2025-12-01T00:00:00Z", "2026-12-30T17:00:00Z");
    let filed = Some("2026-12-22T12:00:00Z");
    // By its label: one open, one closed.
    insert(
        &conn,
        Row {
            number: "20",
            labels: &["umbrella", "enhancement"],
            filed_at: filed,
            ..Row::default()
        },
    );
    insert(
        &conn,
        Row {
            number: "21",
            labels: &["Umbrella"],
            filed_at: filed,
            closed: Some(("2026-12-23T12:00:00Z", "done")),
            ..Row::default()
        },
    );
    // Named only in a part's header: #30 open, #31 closed. The parts themselves count.
    insert(
        &conn,
        Row {
            number: "30",
            labels: &["enhancement"],
            filed_at: filed,
            ..Row::default()
        },
    );
    insert(
        &conn,
        Row {
            number: "31",
            labels: &["bug"],
            filed_at: filed,
            closed: Some(("2026-12-23T12:00:00Z", "not_planned")),
            ..Row::default()
        },
    );
    insert(
        &conn,
        Row {
            number: "32",
            body: "Part 1/2 of #30",
            filed_at: filed,
            ..Row::default()
        },
    );
    insert(
        &conn,
        Row {
            number: "33",
            body: "Part 1/1 of #31",
            filed_at: filed,
            closed: Some(("2026-12-23T12:00:00Z", "done")),
            ..Row::default()
        },
    );

    let flow = flow_at(&conn, 8, now());
    assert_eq!(flow.open, Some(counts(0, 0, 0, 1)), "only #32");
    let last = week(&flow, "2026-12-21T00:00:00-06:00");
    assert_eq!(last.filed, counts(0, 0, 0, 2), "only #32 and #33");
    assert_eq!(last.done, counts(0, 0, 0, 1), "only #33");
    assert_eq!(last.not_planned, counts(0, 0, 0, 0));
    let pace = flow.pace.unwrap();
    assert_eq!(pace.filed_per_day, 0.1, "2 filed over 14 days");
    assert_eq!(pace.closed_per_day, 0.1, "1 closed over 14 days");
}

#[test]
fn a_repo_with_only_jira_tickets_gets_the_never_read_answer() {
    let conn = db();
    insert(
        &conn,
        Row {
            source_type: "jira",
            number: "PROJ-1",
            filed_at: Some("2026-12-22T12:00:00Z"),
            ..Row::default()
        },
    );
    let flow = flow_at(&conn, 8, now());
    assert_eq!(
        flow,
        RepoFlow {
            repo: "alpha".to_string(),
            synced_at: None,
            open: None,
            pace: None,
            weeks: vec![],
        }
    );
    let json = serde_json::to_value(&flow).unwrap();
    assert_eq!(
        json,
        serde_json::json!({ "repo": "alpha", "synced_at": null, "open": null, "pace": null, "weeks": [] })
    );
}

#[test]
fn jira_tickets_are_in_no_number_of_a_repo_that_was_read() {
    let conn = db();
    read(&conn, "r1", "2025-12-01T00:00:00Z", "2026-12-30T17:00:00Z");
    insert(
        &conn,
        Row {
            source_type: "jira",
            number: "PROJ-1",
            filed_at: Some("2026-12-22T12:00:00Z"),
            ..Row::default()
        },
    );
    let flow = flow_at(&conn, 8, now());
    assert_eq!(flow.open, Some(counts(0, 0, 0, 0)));
    assert_eq!(flow.pace.unwrap().filed_per_day, 0.0);
}

#[test]
fn tickets_without_dates_are_in_no_week_and_not_shown_as_0_before_a_read() {
    let conn = db();
    // As the migration leaves them: closed and open tickets without dates, and no read.
    conn.execute(
        "INSERT INTO tickets (id, repo_id, source_type, source_id, title, state, synced_at)
         VALUES ('t1', 'r1', 'github', '1', 'old', 'closed', '2026-01-01T00:00:00Z'),
                ('t2', 'r1', 'github', '2', 'old', 'open', '2026-01-01T00:00:00Z')",
        [],
    )
    .unwrap();
    let before = flow_at(&conn, 8, now());
    assert_eq!(before.synced_at, None);
    assert_eq!(before.open, None);
    assert_eq!(before.pace, None);
    assert!(before.weeks.is_empty());

    read(&conn, "r1", "2025-12-01T00:00:00Z", "2026-12-30T17:00:00Z");
    let after = flow_at(&conn, 8, now());
    for w in &after.weeks {
        assert_eq!(w.filed.total() + w.done.total() + w.not_planned.total(), 0);
    }
    let pace = after.pace.unwrap();
    assert_eq!((pace.filed_per_day, pace.closed_per_day), (0.0, 0.0));
}

#[test]
fn a_ticket_open_again_counts_as_open_and_in_no_week_as_closed() {
    let conn = db();
    read(&conn, "r1", "2025-12-01T00:00:00Z", "2026-12-30T17:00:00Z");
    // A closed ticket the sync saw open again: open, its closing date gone.
    insert(
        &conn,
        Row {
            number: "1",
            labels: &["bug"],
            filed_at: Some("2026-12-14T12:00:00Z"),
            ..Row::default()
        },
    );
    let flow = flow_at(&conn, 8, now());
    assert_eq!(flow.open, Some(counts(1, 0, 0, 0)));
    for w in &flow.weeks {
        assert_eq!(w.done.total() + w.not_planned.total(), 0);
    }
}

#[test]
fn without_a_repo_every_registered_repo_comes_by_slug() {
    let conn = db();
    insert_test_repo(&conn, "r0", "zeta", "/tmp/zeta");
    insert_test_repo(&conn, "r2", "beta", "/tmp/beta");
    read(&conn, "r2", "2025-12-01T00:00:00Z", "2026-12-30T17:00:00Z");
    let flow = ticket_flow(&conn, &Config::default(), None, 8, now(), &Central).unwrap();
    let slugs: Vec<&str> = flow.repos.iter().map(|r| r.repo.as_str()).collect();
    assert_eq!(slugs, vec!["alpha", "beta", "zeta"]);
    assert!(flow.repos[0].synced_at.is_none());
    assert!(flow.repos[1].synced_at.is_some());
}

#[test]
fn weeks_out_of_range_is_invalid_and_an_unknown_repo_is_not_found() {
    let conn = db();
    for weeks in [0, 53, 60] {
        let err = ticket_flow(&conn, &Config::default(), None, weeks, now(), &Central).unwrap_err();
        assert!(
            matches!(&err, ConductorError::InvalidInput(m)
                if *m == format!("weeks must be from 1 to 52, not {weeks}")),
            "{err}"
        );
    }
    let err = ticket_flow(&conn, &Config::default(), Some("nope"), 8, now(), &Central).unwrap_err();
    assert!(matches!(err, ConductorError::RepoNotFound { .. }), "{err}");
}
