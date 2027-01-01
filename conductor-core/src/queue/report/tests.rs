use rusqlite::params;
use serde_json::json;

use super::*;
use crate::queue::{
    edit_item, insert_attempt, insert_hold_log, insert_item_on_base, insert_merged_ticket,
    insert_queue_run, use_prepare_phase,
};
use crate::test_helpers::{
    create_test_conn, insert_blocks_edge, insert_test_repo, insert_test_wf_run, insert_test_wf_step,
};

const BASE: &str = "release/1.2.0";

/// `secs` seconds after 2026-01-10 10:00 UTC.
fn at_secs(secs: i64) -> DateTime<Utc> {
    "2026-01-10T10:00:00Z".parse::<DateTime<Utc>>().unwrap() + Duration::seconds(secs)
}

/// `min` minutes after 2026-01-10 10:00 UTC.
fn at(min: i64) -> DateTime<Utc> {
    at_secs(min * 60)
}

fn minutes(min: i64) -> i64 {
    min * 60_000
}

/// A database with the repo `alpha`, whose pool waits are recorded since `since`.
fn db(since: DateTime<Utc>) -> Connection {
    let conn = create_test_conn();
    insert_test_repo(&conn, "r1", "alpha", "/nonexistent/alpha");
    let since = since.format("%Y-%m-%d %H:%M:%S").to_string();
    let changed = conn
        .execute(
            "UPDATE runkon_flow_schema_versions SET applied_at = ?1 WHERE version = 9",
            [since],
        )
        .unwrap();
    assert_eq!(changed, 1);
    conn
}

fn report_at(conn: &Connection, now: DateTime<Utc>) -> Option<QueueReport> {
    milestone_report(conn, &Config::default(), "alpha", "1.2.0", now).unwrap()
}

/// A step row of `run` from minute `from` to `to`.
fn step(conn: &Connection, run: &str, name: &str, role: &str, status: &str, from: i64, to: i64) {
    let id = format!("{run}-{name}");
    let started = at(from).to_rfc3339();
    insert_test_wf_step(
        conn, &id, run, name, role, status, from, &started, None, None,
    );
    conn.execute(
        "UPDATE workflow_run_steps SET ended_at = ?2 WHERE id = ?1",
        params![id, at(to).to_rfc3339()],
    )
    .unwrap();
}

fn works(conn: &Connection, run: &str, name: &str, from: i64, to: i64) {
    step(conn, run, name, "actor", "completed", from, to);
}

fn gate(conn: &Connection, run: &str, gate_type: &str, from: i64, to: i64) {
    step(conn, run, gate_type, "gate", "completed", from, to);
    conn.execute(
        "UPDATE workflow_run_steps SET gate_type = ?2 WHERE id = ?1",
        [format!("{run}-{gate_type}").as_str(), gate_type],
    )
    .unwrap();
}

fn wait(conn: &Connection, run: &str, kind: &str, detail: &str, from: i64, to: i64) {
    conn.execute(
        "INSERT INTO workflow_run_waits (id, run_id, kind, detail, started_at, ended_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            crate::new_id(),
            run,
            kind,
            detail,
            at(from).to_rfc3339(),
            at(to).to_rfc3339()
        ],
    )
    .unwrap();
}

fn usage_wait(conn: &Connection, run: &str, from: i64, to: i64) {
    use crate::workflow::run_figures::{close_usage_waits, open_usage_wait};
    open_usage_wait(conn, run, &at(from).to_rfc3339()).unwrap();
    close_usage_waits(conn, run, &at(to).to_rfc3339()).unwrap();
}

/// A run of the queue for the ticket `label` from minute `from` to `to`.
#[allow(clippy::too_many_arguments)]
fn run(
    conn: &Connection,
    id: &str,
    label: &str,
    ticket: &str,
    workflow: &str,
    status: &str,
    from: i64,
    to: i64,
) {
    let worktree = format!("wt-{label}");
    let (from, to) = (at(from), Some(at(to)));
    insert_queue_run(conn, id, &worktree, ticket, workflow, status, from, to);
}

/// A milestone of four tickets, in minutes:
///
/// ```text
/// 0    5         20      35         50 52  60      70  80    85   90   100 110 120 130
///      #1 run------------|          |#1 p| |#1 p,m|    |#2 m (stopped 85-90)|   |#3 r|#3 m|
///                #2 run-------------|
///                           40-45: #4, which left the queue
/// ```
fn milestone() -> Connection {
    let conn = db(at(-60));
    let (one, t1) = insert_item_on_base(&conn, "r1", "1", BASE, at(0));
    let (two, t2) = insert_item_on_base(&conn, "r1", "2", BASE, at(0));
    let (three, t3) = insert_item_on_base(&conn, "r1", "3", BASE, at(2));
    let (four, t4) = insert_item_on_base(&conn, "r1", "4", BASE, at(2));

    // Its child run waits for a pool place while the run of #2 works for a part of the time.
    run(&conn, "run-1", "1", &t1, "ticket-to-pr", "completed", 5, 35);
    works(&conn, "run-1", "implement", 5, 15);
    step(&conn, "run-1", "review", "workflow", "completed", 15, 30);
    gate(&conn, "run-1", "human_approval", 30, 34);
    works(&conn, "run-1", "push", 34, 35);
    insert_test_wf_run(&conn, "child-1", "review-pr", "completed", None);
    conn.execute(
        "UPDATE workflow_runs SET parent_workflow_run_id = 'run-1', started_at = ?1, ended_at = ?2 \
         WHERE id = 'child-1'",
        [at(15).to_rfc3339(), at(30).to_rfc3339()],
    )
    .unwrap();
    works(&conn, "child-1", "review-security", 15, 20);
    wait(&conn, "child-1", "pool", "agent", 20, 25);
    works(&conn, "child-1", "review-rust", 25, 30);

    // An automatic gate and a recorded wait for an outside source overlap.
    run(
        &conn,
        "run-2",
        "2",
        &t2,
        "ticket-to-pr",
        "completed",
        20,
        50,
    );
    works(&conn, "run-2", "implement", 20, 22);
    gate(&conn, "run-2", "pr_checks", 36, 42);
    wait(&conn, "run-2", "external", "ci", 40, 44);
    works(&conn, "run-2", "verify", 44, 50);

    // The item keeps only the second of its prepare runs.
    run(
        &conn,
        "prepare-1a",
        "1",
        &t1,
        "prepare-merge",
        "failed",
        50,
        52,
    );
    step(&conn, "prepare-1a", "resolve", "actor", "failed", 50, 52);
    run(
        &conn,
        "prepare-1b",
        "1",
        &t1,
        "prepare-merge",
        "completed",
        60,
        64,
    );
    works(&conn, "prepare-1b", "resolve", 60, 64);
    run(
        &conn,
        "merge-1",
        "1",
        &t1,
        "merge-prepared",
        "completed",
        64,
        70,
    );
    works(&conn, "merge-1", "merge", 64, 70);

    // It failed on a usage limit and was resumed.
    run(
        &conn,
        "merge-2",
        "2",
        &t2,
        "verify-and-merge",
        "completed",
        80,
        100,
    );
    works(&conn, "merge-2", "checks", 80, 85);
    wait(&conn, "merge-2", "stopped", "failed", 85, 90);
    usage_wait(&conn, "merge-2", 85, 90);
    works(&conn, "merge-2", "merge", 90, 100);

    run(
        &conn,
        "run-3",
        "3",
        &t3,
        "ticket-to-pr",
        "completed",
        110,
        120,
    );
    works(&conn, "run-3", "implement", 110, 120);
    run(
        &conn,
        "merge-3",
        "3",
        &t3,
        "verify-and-merge",
        "completed",
        120,
        130,
    );
    works(&conn, "merge-3", "merge", 120, 130);

    run(
        &conn,
        "run-4",
        "4",
        &t4,
        "ticket-to-pr",
        "cancelled",
        40,
        45,
    );
    crate::queue::remove_item(&conn, &four).unwrap();
    assert!(crate::queue::get_item(&conn, &four).is_err());

    use_prepare_phase(&conn, &one).unwrap();
    for (item, runs) in [
        (&one, ("run-1", Some("prepare-1b"), "merge-1")),
        (&two, ("run-2", None, "merge-2")),
        (&three, ("run-3", None, "merge-3")),
    ] {
        edit_item(&conn, item, |item| {
            item.state = QueueState::Merged;
            item.workflow_run_id = Some(runs.0.to_string());
            item.prepare_run_id = runs.1.map(str::to_string);
            item.merge_run_id = Some(runs.2.to_string());
        })
        .unwrap();
    }

    insert_attempt(&conn, &three, at(3), Some("no\n  worktree"));
    insert_hold_log(&conn, at_secs(70 * 60 + 30), at_secs(79 * 60 + 30));
    // #1 merged only after #2 had started, so it didn't hold #2 up.
    insert_blocks_edge(&conn, &t1, &t2);
    insert_blocks_edge(&conn, &t1, &t3);
    insert_blocks_edge(&conn, &t2, &t3);

    // Not the milestone's: a ready check, a run a person started, and another base.
    run(
        &conn,
        "check-1",
        "1",
        &t1,
        CHECK_WORKFLOW,
        "completed",
        1,
        4,
    );
    run(
        &conn,
        "by-hand",
        "1",
        &t1,
        "iterate-pr",
        "completed",
        101,
        105,
    );
    conn.execute(
        "UPDATE workflow_runs SET started_by = 'outside' WHERE id = 'by-hand'",
        [],
    )
    .unwrap();
    insert_merged_ticket(&conn, "r1", "9", "release/1.3.0", at(50));
    conn
}

#[test]
fn a_milestone_with_a_known_answer() {
    let conn = milestone();
    let report = report_at(&conn, at(500)).unwrap();
    let time = |min| at(min).to_rfc3339();
    assert_eq!(
        serde_json::to_value(&report).unwrap(),
        json!({
            "milestone": "1.2.0",
            "repo": "alpha",
            "wall_ms": minutes(130),
            "running_ms": minutes(97),
            "waits_ms": {
                "gate": minutes(4),
                "pool": minutes(3),
                "external": minutes(8),
                "usage": minutes(5),
                "stopped": minutes(5),
            },
            "pool_waits_recorded": "all",
            "pool_waits": [
                {"pool": "agent", "waited_ms": minutes(5), "longest_ms": minutes(5)},
            ],
            "active_ms": minutes(77),
            "idle": [
                {"from": time(0), "to": time(5),
                 "label": "#3 attempt failed: no worktree", "item": "3"},
                {"from": time(52), "to": time(60),
                 "label": "after #1 failed at resolve", "item": "1"},
                {"from": time(70), "to": time(80), "label": "usage limit", "item": null},
                {"from": time(100), "to": time(110), "label": "unknown", "item": null},
            ],
            "tickets": [
                {"ticket": "1", "queued_at": time(0), "started_at": time(5),
                 "merged_at": time(70), "working_ms": minutes(33),
                 // No step of #1 works while its child run waits, though one of #2 does.
                 "pool_waits": [
                     {"pool": "agent", "waited_ms": minutes(5), "longest_ms": minutes(5)},
                 ]},
                {"ticket": "2", "queued_at": time(0), "started_at": time(20),
                 "merged_at": time(100), "working_ms": minutes(37), "pool_waits": []},
                {"ticket": "3", "queued_at": time(2), "started_at": time(110),
                 "merged_at": time(130), "working_ms": minutes(20), "pool_waits": []},
                {"ticket": "4", "queued_at": null, "started_at": time(40),
                 "merged_at": null, "working_ms": minutes(5), "pool_waits": []},
            ],
            "chain": ["2", "3"],
        })
    );
}

#[test]
fn the_text_starts_with_a_one_line_summary() {
    let text = format_report(&report_at(&milestone(), at(500)).unwrap());
    assert_eq!(
        text.lines().next().unwrap(),
        "alpha 1.2.0: 2h10m from the first ticket queued to the last merge; runs going 1h37m, \
         1h17m of it working; nothing running 33m00s"
    );
    for part in [
        "  pool place             3m00s\n",
        "\nPools (each ticket's own waits, added up):\n  agent                  5m00s, longest 5m00s\n",
        "  after #1 failed at resolve\n",
        "Set the end: #2 -> #3",
    ] {
        assert!(text.contains(part), "no {part:?} in:\n{text}");
    }
    assert!(!text.contains("not recorded"), "{text}");
}

#[test]
fn pool_waits_from_before_they_were_recorded_are_never_zero() {
    let agent = json!([{"pool": "agent", "waited_ms": minutes(5), "longest_ms": minutes(5)}]);
    let (null, none) = (json!(null), json!([]));
    // The milestone's `pool_waits`, and those of tickets #1 to #4.
    for (since, recorded, text, pools) in [
        (at(5), "all", "3m00s", [&agent, &agent, &none, &none, &none]),
        // #1's first run started at 5; those of the other tickets were recorded.
        (
            at(6),
            "some",
            "not recorded for some runs",
            [&null, &null, &none, &none, &none],
        ),
        // Only #3's second run was recorded, so no ticket has all of its runs.
        (
            at(120),
            "some",
            "not recorded for some runs",
            [&null, &null, &null, &null, &null],
        ),
        (
            at(121),
            "none",
            "not recorded",
            [&null, &null, &null, &null, &null],
        ),
    ] {
        let conn = milestone();
        conn.execute(
            "UPDATE runkon_flow_schema_versions SET applied_at = ?1 WHERE version = 9",
            [since.format("%Y-%m-%d %H:%M:%S").to_string()],
        )
        .unwrap();
        let report = report_at(&conn, at(500)).unwrap();
        let json = serde_json::to_value(&report).unwrap();
        assert_eq!(json["pool_waits_recorded"], recorded, "{since}");
        let pool = if recorded == "all" {
            json!(minutes(3))
        } else {
            json!(null)
        };
        assert_eq!(json["waits_ms"]["pool"], pool, "{since}");
        assert_eq!(&json["pool_waits"], pools[0], "{since}");
        for (at, ticket) in json["tickets"].as_array().unwrap().iter().enumerate() {
            assert_eq!(&ticket["pool_waits"], pools[at + 1], "{since} #{}", at + 1);
        }
        let shown = format_report(&report);
        let line = format!("  pool place             {text}\n");
        assert!(shown.contains(&line), "{since}");
        let block = recorded == "all";
        assert_eq!(shown.contains("\nPools ("), block, "{since}:\n{shown}");
    }
    assert_eq!(pool_waits_recorded(None, &[at(0)]), PoolWaitsRecorded::None);
    assert_eq!(pool_waits_recorded(None, &[]), PoolWaitsRecorded::All);
}

#[test]
fn a_usage_hold_during_a_pool_wait_counts_as_usage() {
    let conn = milestone();
    insert_hold_log(&conn, at(23), at(24));
    let waits = report_at(&conn, at(500)).unwrap().waits_ms;
    assert_eq!((waits.pool, waits.usage), (Some(minutes(3)), minutes(6)));
}

#[test]
fn the_time_a_pool_was_held_for_a_usage_limit_is_no_pool_wait() {
    let conn = milestone();
    // In the middle of #1's wait for `agent` from 20 to 25.
    insert_hold_log(&conn, at(23), at(24));
    let report = report_at(&conn, at(500)).unwrap();
    let agent = vec![PoolWaitTimes {
        pool: "agent".to_string(),
        waited_ms: minutes(4),
        longest_ms: minutes(4),
    }];
    assert_eq!(report.tickets[0].pool_waits, Some(agent.clone()));
    assert_eq!(report.pool_waits, Some(agent));
}

fn pool_wait_times(pool: &str, waited: i64, longest: i64) -> PoolWaitTimes {
    PoolWaitTimes {
        pool: pool.to_string(),
        waited_ms: minutes(waited),
        longest_ms: minutes(longest),
    }
}

#[test]
fn a_ticket_that_waits_for_pools_has_an_entry_for_each_the_longest_first() {
    let conn = db(at(-60));
    let (_, t1) = insert_item_on_base(&conn, "r1", "1", BASE, at(0));
    run(&conn, "run-1", "1", &t1, "ticket-to-pr", "completed", 0, 70);
    works(&conn, "run-1", "implement", 0, 10);
    // Two waits for `compute` that overlap count once.
    wait(&conn, "run-1", "pool", "compute", 10, 30);
    wait(&conn, "run-1", "pool", "compute", 20, 40);
    // As long each: by name.
    wait(&conn, "run-1", "pool", "build", 50, 60);
    wait(&conn, "run-1", "pool", "agent", 40, 50);
    works(&conn, "run-1", "push", 60, 70);

    let report = report_at(&conn, at(100)).unwrap();
    let expected = vec![
        pool_wait_times("compute", 30, 20),
        pool_wait_times("agent", 10, 10),
        pool_wait_times("build", 10, 10),
    ];
    assert_eq!(report.tickets[0].pool_waits, Some(expected.clone()));
    assert_eq!(report.pool_waits, Some(expected));
}

#[test]
fn two_tickets_that_wait_for_a_pool_at_once_both_count_in_the_milestone() {
    let conn = db(at(-60));
    for label in ["1", "2"] {
        let (_, ticket) = insert_item_on_base(&conn, "r1", label, BASE, at(0));
        let id = format!("run-{label}");
        run(
            &conn,
            &id,
            label,
            &ticket,
            "ticket-to-pr",
            "completed",
            0,
            30,
        );
        works(&conn, &id, "implement", 0, 10);
        wait(&conn, &id, "pool", "compute", 10, 20);
        works(&conn, &id, "push", 20, 30);
    }
    let report = report_at(&conn, at(100)).unwrap();
    let own = Some(vec![pool_wait_times("compute", 10, 10)]);
    assert_eq!(report.tickets[0].pool_waits, own);
    assert_eq!(report.tickets[1].pool_waits, own);
    assert_eq!(
        report.pool_waits,
        Some(vec![pool_wait_times("compute", 20, 10)])
    );
    // The waits overlap, so the milestone's own wait counts them once, as before.
    assert_eq!(report.waits_ms.pool, Some(minutes(10)));
}

#[test]
fn no_pool_wait_is_an_empty_list() {
    let conn = db(at(-60));
    let (_, t1) = insert_item_on_base(&conn, "r1", "1", BASE, at(0));
    run(&conn, "run-1", "1", &t1, "ticket-to-pr", "completed", 0, 10);
    works(&conn, "run-1", "implement", 0, 10);
    // A ticket without a run.
    insert_item_on_base(&conn, "r1", "2", BASE, at(0));
    let report = report_at(&conn, at(30)).unwrap();
    assert_eq!(report.pool_waits, Some(Vec::new()));
    for ticket in &report.tickets {
        assert_eq!(ticket.pool_waits, Some(Vec::new()), "#{}", ticket.ticket);
    }
    let json = serde_json::to_value(&report).unwrap();
    assert_eq!(json["pool_waits"], json!([]));
    assert!(!format_report(&report).contains("Pools ("));
}

#[test]
fn the_pools_of_the_tickets_add_up_with_the_longest_wait_of_any() {
    let tickets = [
        vec![
            pool_wait_times("agent", 3, 2),
            pool_wait_times("compute", 2, 2),
        ],
        vec![pool_wait_times("compute", 4, 3)],
        Vec::new(),
        vec![
            pool_wait_times("build", 3, 1),
            pool_wait_times("agent", 1, 1),
        ],
    ];
    assert_eq!(
        sum_pool_waits(tickets.iter().map(Vec::as_slice)),
        vec![
            pool_wait_times("compute", 6, 3),
            pool_wait_times("agent", 4, 2),
            pool_wait_times("build", 3, 1),
        ]
    );
    assert_eq!(
        sum_pool_waits(std::iter::empty::<&[PoolWaitTimes]>()),
        Vec::new()
    );
}

#[test]
fn the_text_lists_the_pools_of_the_milestone() {
    let mut report = report_at(&milestone(), at(500)).unwrap();
    report.pool_waits = Some(vec![
        PoolWaitTimes {
            pool: "compute".to_string(),
            waited_ms: minutes(240),
            longest_ms: minutes(58),
        },
        pool_wait_times("agent", 13, 5),
    ]);
    let text = format_report(&report);
    let block = "  stopped until resumed  5m00s\n\n\
                 Pools (each ticket's own waits, added up):\n  \
                 compute                4h00m, longest 58m00s\n  \
                 agent                  13m00s, longest 5m00s\n\n";
    assert!(text.contains(block), "{text}");
    for nothing in [Some(Vec::new()), None] {
        report.pool_waits = nothing;
        let text = format_report(&report);
        assert!(!text.contains("Pools ("), "{text}");
    }
}

fn iv(from: i64, to: i64) -> Interval {
    Interval::new(at_secs(from), at_secs(to))
}

fn broken(id: &str, ended: i64) -> BrokenRun {
    BrokenRun {
        id: id.to_string(),
        ticket: "7".to_string(),
        status: WorkflowRunStatus::Failed,
        ended: at_secs(ended),
    }
}

fn attempt(ended: i64) -> EndedAttempt {
    EndedAttempt {
        ticket: "8".to_string(),
        ended: at_secs(ended),
        why: None,
    }
}

#[test]
fn the_first_label_rule_that_applies_counts() {
    let stretch = iv(1000, 2000);
    let runs = [broken("a", 990), broken("b", 1000), broken("c", 939)];
    let attempts = [attempt(1100), attempt(1200), attempt(2001)];
    let hold = [iv(900, 2100)];
    assert_eq!(
        idle_cause(stretch, &hold, &runs, &attempts),
        IdleCause::UsageLimit
    );
    assert_eq!(
        idle_cause(stretch, &[], &runs, &attempts),
        IdleCause::Run(&runs[1])
    );
    // More than a minute before the stretch.
    assert_eq!(
        idle_cause(stretch, &[], &runs[2..], &attempts),
        IdleCause::Attempt(&attempts[1])
    );
    assert_eq!(
        idle_cause(stretch, &[], &[], &attempts[2..]),
        IdleCause::Unknown
    );
}

#[test]
fn a_hold_covers_a_stretch_but_for_a_minute_at_each_end() {
    let stretch = iv(1000, 2000);
    assert!(covers(&[iv(1060, 1940)], stretch));
    assert!(covers(&[iv(900, 1500), iv(1500, 2100)], stretch));
    assert!(!covers(&[iv(1061, 2000)], stretch));
    assert!(!covers(&[iv(1000, 1939)], stretch));
    assert!(!covers(&[iv(1000, 1500), iv(1501, 2000)], stretch));
    assert!(!covers(&[iv(0, 1000)], stretch));
    assert!(!covers(&[], iv(1000, 1010)));
}

#[test]
fn a_cancelled_run_is_labelled_with_its_last_started_step() {
    let conn = db(at(-60));
    let (item, ticket) = insert_item_on_base(&conn, "r1", "1", BASE, at(0));
    run(
        &conn,
        "bare",
        "1",
        &ticket,
        "ticket-to-pr",
        "cancelled",
        0,
        10,
    );
    run(
        &conn,
        "stepped",
        "1",
        &ticket,
        "ticket-to-pr",
        "cancelled",
        20,
        30,
    );
    works(&conn, "stepped", "plan", 20, 25);
    step(&conn, "stepped", "implement", "actor", "running", 25, 30);
    insert_attempt(&conn, &item, at(45), None);
    run(
        &conn,
        "last",
        "1",
        &ticket,
        "ticket-to-pr",
        "completed",
        40,
        41,
    );

    let report = report_at(&conn, at(50)).unwrap();
    let labels: Vec<&str> = report.idle.iter().map(|s| s.label.as_str()).collect();
    assert_eq!(
        labels,
        [
            "after #1 cancelled",
            "after #1 cancelled at implement",
            "#1 attempt expired"
        ]
    );
}

#[test]
fn a_milestone_with_nothing_merged_lasts_until_now() {
    let conn = db(at(-60));
    let (_, ticket) = insert_item_on_base(&conn, "r1", "1", BASE, at(0));
    insert_item_on_base(&conn, "r1", "2", BASE, at(1));
    let worktree = "wt-1";
    let workflow = "ticket-to-pr";
    insert_queue_run(
        &conn,
        "live",
        worktree,
        &ticket,
        workflow,
        "running",
        at(10),
        None,
    );

    let report = report_at(&conn, at(30)).unwrap();
    assert_eq!(report.wall_ms, minutes(30));
    assert_eq!(report.running_ms, minutes(20));
    assert!(report.chain.is_empty());
    let second = &report.tickets[1];
    assert_eq!(second.queued_at, Some(at(1).to_rfc3339()));
    assert_eq!((&second.started_at, &second.merged_at), (&None, &None));
    assert_eq!(second.working_ms, 0);
    assert!(format_report(&report).contains("nothing merged yet"));
}

#[test]
fn a_milestone_with_no_run_has_no_running_time() {
    let conn = db(at(-60));
    insert_item_on_base(&conn, "r1", "1", BASE, at(0));
    let report = report_at(&conn, at(30)).unwrap();
    assert_eq!((report.wall_ms, report.running_ms), (minutes(30), 0));
    assert_eq!(report.pool_waits_recorded, PoolWaitsRecorded::All);
    assert_eq!(report.idle.len(), 1);
}

#[test]
fn only_the_repos_own_milestone_counts() {
    let conn = db(at(-60));
    insert_test_repo(&conn, "r2", "beta", "/nonexistent/beta");
    insert_merged_ticket(&conn, "r2", "21", BASE, at(0));
    assert_eq!(report_at(&conn, at(500)), None);

    insert_merged_ticket(&conn, "r1", "11", BASE, at(0));
    let report = report_at(&conn, at(500)).unwrap();
    assert_eq!(report.tickets.len(), 1);
    assert_eq!(report.tickets[0].ticket, "11");

    let config = Config::default();
    let report = |repo, milestone| milestone_report(&conn, &config, repo, milestone, at(500));
    assert_eq!(report("alpha", "9.9.9").unwrap(), None);
    assert!(matches!(
        report("gamma", "1.2.0"),
        Err(ConductorError::RepoNotFound { .. })
    ));
    assert!(matches!(
        report("alpha", " "),
        Err(ConductorError::InvalidInput(_))
    ));
}

#[test]
fn a_run_from_before_its_starter_was_kept_counts_for_a_queued_ticket() {
    let conn = db(at(-60));
    let (_, one) = insert_item_on_base(&conn, "r1", "1", BASE, at(0));
    let (removed, two) = insert_item_on_base(&conn, "r1", "2", BASE, at(0));
    crate::queue::remove_item(&conn, &removed).unwrap();
    run(
        &conn,
        "old-1",
        "1",
        &one,
        "ticket-to-pr",
        "completed",
        0,
        10,
    );
    run(
        &conn,
        "old-2",
        "2",
        &two,
        "ticket-to-pr",
        "completed",
        10,
        20,
    );
    conn.execute("UPDATE workflow_runs SET started_by = NULL", [])
        .unwrap();
    let report = report_at(&conn, at(30)).unwrap();
    assert_eq!(report.running_ms, minutes(10));
    assert_eq!(report.tickets.len(), 1);
}

/// A ticket that started at minute `started` and merged at `merged`.
fn ticket(id: &str, started: i64, merged: i64) -> Ticket {
    Ticket {
        id: format!("t{id}"),
        source_id: id.to_string(),
        started: Some(at(started)),
        merged: Some(at(merged)),
        ..Default::default()
    }
}

fn edge(from: &str, to: &str) -> (String, String) {
    (format!("t{from}"), format!("t{to}"))
}

#[test]
fn the_chain_goes_back_through_the_blocker_merged_last() {
    let tickets = [
        ticket("4117", 40, 50),
        ticket("4116", 0, 10),
        ticket("4205", 20, 30),
        ticket("4200", 0, 25),
    ];
    let blocks = [
        edge("4116", "4205"),
        edge("4205", "4117"),
        edge("4200", "4117"),
    ];
    assert_eq!(chain(&tickets, &blocks), ["4116", "4205", "4117"]);
    // Without its blocker the last ticket stands alone.
    assert_eq!(chain(&tickets, &blocks[..1]), ["4117"]);
}

#[test]
fn the_chain_stops_at_a_blocker_merged_after_the_start() {
    let tickets = [ticket("1", 0, 21), ticket("2", 20, 30)];
    assert_eq!(chain(&tickets, &[edge("1", "2")]), ["2"]);
}

#[test]
fn a_cycle_of_blockers_ends_the_chain() {
    // Nothing takes any time, so each is merged by the time the other starts.
    let tickets = [ticket("1", 10, 10), ticket("2", 10, 10)];
    let blocks = [edge("1", "2"), edge("2", "1")];
    assert_eq!(chain(&tickets, &blocks), ["1", "2"]);
}

/// [`milestone`] with a run in each broken state after the last merge of #2, in minutes:
///
/// ```text
/// 100 101 102  104 105  107 108  110
///     |#3 f|   |#3 s|   |#3 c|
/// ```
///
/// `nest-3` failed at its `call workflow` step `review`, whose child run failed at `lint`;
/// `stop-3` was stopped at `pr_checks`; and `cancel-3` was cancelled with no failed step,
/// while `plan` ran.
fn every_state() -> Connection {
    let conn = milestone();
    let t3 = TicketSyncer::new(&conn)
        .get_by_source_id("r1", "3")
        .unwrap()
        .id;
    run(
        &conn,
        "nest-3",
        "3",
        &t3,
        "ticket-to-pr",
        "failed",
        101,
        102,
    );
    step(&conn, "nest-3", "review", "workflow", "failed", 101, 102);
    insert_test_wf_run(&conn, "nest-3-child", "review-pr", "failed", None);
    conn.execute(
        "UPDATE workflow_runs SET parent_workflow_run_id = 'nest-3', started_at = ?1, \
         ended_at = ?2 WHERE id = 'nest-3-child'",
        [at(101).to_rfc3339(), at(102).to_rfc3339()],
    )
    .unwrap();
    conn.execute(
        "UPDATE workflow_run_steps SET child_run_id = 'nest-3-child' \
         WHERE id = 'nest-3-review'",
        [],
    )
    .unwrap();
    works(&conn, "nest-3-child", "review-security", 101, 101);
    step(&conn, "nest-3-child", "lint", "actor", "failed", 101, 102);

    run(
        &conn,
        "stop-3",
        "3",
        &t3,
        "ticket-to-pr",
        "stopped",
        104,
        105,
    );
    works(&conn, "stop-3", "implement", 104, 104);
    step(&conn, "stop-3", "pr_checks", "actor", "stopped", 104, 105);

    run(
        &conn,
        "cancel-3",
        "3",
        &t3,
        "ticket-to-pr",
        "cancelled",
        107,
        108,
    );
    step(&conn, "cancel-3", "skipped", "actor", "skipped", 108, 108);
    step(&conn, "cancel-3", "plan", "actor", "running", 107, 108);
    conn
}

/// The history as it was before #4497, which reads again on every call.
fn fresh_history(stores: &Stores<'_>) -> ConductorHistory {
    let runner = SqliteQueueStore::open_checked(stores.shared()).unwrap();
    let holds = move |pool: &PoolKey, span: Interval| {
        usage_holds(&runner, pool, span).map_err(|e| StatsError::Source(e.to_string()))
    };
    ConductorHistory::new(stores.shared(), Arc::new(holds))
}

/// The step at which `run` broke, as the report found it before #4497: one run at a time.
fn broken_step_alone(conn: &Connection, run: &BrokenRun) -> Option<String> {
    use crate::workflow::manager::failure_chain::NO_STEP;
    let failed = crate::workflow::run_failure_chain(conn, &run.id)
        .unwrap()
        .into_iter()
        .rfind(|link| link.step_name != NO_STEP)
        .map(|link| link.step_name);
    if failed.is_some() || run.status != WorkflowRunStatus::Cancelled {
        return failed;
    }
    crate::workflow::get_workflow_steps(conn, &run.id)
        .unwrap()
        .into_iter()
        .filter(|step| step.status != WorkflowStepStatus::Skipped)
        .filter_map(|step| {
            let started = WorkflowRun::parse_stored_time(step.started_at.as_deref()?)?;
            Some((started, step.position, step.step_name))
        })
        .max()
        .map(|(_, _, name)| name)
}

#[test]
fn the_report_from_the_kept_history_is_that_of_a_fresh_read_for_each_ticket() {
    let conn = every_state();
    let now = at(500);
    let repo = super::super::find_repo(&conn, &Config::default(), "alpha").unwrap();
    let stores = Stores::on(&conn).unwrap();
    let found = read_milestone(&conn, &stores, &repo.id, BASE).unwrap();
    let report = |history: &dyn HistorySource| {
        report_of(&conn, history, &repo, "1.2.0", &found, now)
            .unwrap()
            .unwrap()
    };
    let kept = report(&history(&stores).unwrap());
    let fresh = report(&fresh_history(&stores));
    assert_eq!(kept, fresh);
    assert_eq!(report_at(&conn, now).unwrap(), kept);

    let time = |min| at(min).to_rfc3339();
    let after: Vec<(String, String, &str)> = kept
        .idle
        .iter()
        .filter(|s| s.from >= time(100))
        .map(|s| (s.from.clone(), s.to.clone(), s.label.as_str()))
        .collect();
    assert_eq!(
        after,
        [
            (time(100), time(101), "unknown"),
            (time(102), time(104), "after #3 failed at lint"),
            (time(105), time(107), "after #3 stopped at pr_checks"),
            (time(108), time(110), "after #3 cancelled at plan"),
        ]
    );
}

#[test]
fn the_steps_of_the_broken_runs_read_together_are_those_read_one_at_a_time() {
    let conn = every_state();
    // A cancelled run that never started a step, and one that stopped at a failed step.
    let t1 = TicketSyncer::new(&conn)
        .get_by_source_id("r1", "1")
        .unwrap()
        .id;
    run(
        &conn,
        "bare-1",
        "1",
        &t1,
        "ticket-to-pr",
        "cancelled",
        36,
        37,
    );
    run(
        &conn,
        "cancel-1",
        "1",
        &t1,
        "ticket-to-pr",
        "cancelled",
        38,
        39,
    );
    step(&conn, "cancel-1", "verify", "actor", "failed", 38, 39);
    step(&conn, "cancel-1", "push", "actor", "running", 39, 39);

    let repo = super::super::find_repo(&conn, &Config::default(), "alpha").unwrap();
    let stores = Stores::on(&conn).unwrap();
    let found = read_milestone(&conn, &stores, &repo.id, BASE).unwrap();
    let runs: Vec<&BrokenRun> = found.broken.iter().collect();
    let ids: HashSet<&str> = runs.iter().map(|run| run.id.as_str()).collect();
    let broken = ["prepare-1a", "nest-3", "stop-3"];
    for id in broken.iter().chain(&["cancel-3", "bare-1", "cancel-1"]) {
        assert!(ids.contains(id), "{id} in {ids:?}");
    }
    let alone: HashMap<String, String> = runs
        .iter()
        .filter_map(|run| Some((run.id.clone(), broken_step_alone(&conn, run)?)))
        .collect();
    assert_eq!(broken_steps(&conn, &runs).unwrap(), alone);
    assert_eq!(alone.get("cancel-1").map(String::as_str), Some("verify"));
    assert_eq!(alone.get("bare-1"), None);
}

#[test]
fn a_ticket_s_times_come_from_what_the_milestone_s_read() {
    let conn = every_state();
    let now = at(500);
    let repo = super::super::find_repo(&conn, &Config::default(), "alpha").unwrap();
    let stores = Stores::on(&conn).unwrap();
    let found = read_milestone(&conn, &stores, &repo.id, BASE).unwrap();
    let count = |history: &dyn HistorySource| {
        let sink = Arc::new(std::sync::atomic::AtomicU64::new(0));
        crate::db::with_statement_sink(&sink, || {
            report_of(&conn, history, &repo, "1.2.0", &found, now).unwrap()
        });
        sink.load(std::sync::atomic::Ordering::Relaxed)
    };
    let kept = count(&history(&stores).unwrap());
    let fresh = count(&fresh_history(&stores));
    // A fresh read reads the runs again for each of the four tickets.
    assert!(kept + 4 <= fresh, "kept {kept}, fresh {fresh}");
}
