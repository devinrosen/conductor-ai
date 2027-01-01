use crate::queue::milestone_report;
use chrono::{DateTime, Duration, Utc};
use rusqlite::Connection;

use super::*;
use crate::queue::cost::tests::{link_child, spend};
use crate::queue::{
    edit_item, insert_item_on_base, insert_queue_run, insert_run_wait, insert_timed_step,
    park_item, set_run_dry_run, set_run_end, set_state, set_step_child_run, set_step_error,
    set_step_gate_type, ParkedFrom, DEFAULT_WORKFLOW,
};
use crate::test_helpers::{
    create_test_conn, insert_blocks_edge, insert_test_repo, insert_test_wf_run,
};
use crate::tickets::TicketSyncer;

/// `min` minutes after 2026-01-10 10:00 UTC.
fn at(min: i64) -> DateTime<Utc> {
    "2026-01-10T10:00:00Z".parse::<DateTime<Utc>>().unwrap() + Duration::minutes(min)
}

fn minutes(min: i64) -> i64 {
    min * 60_000
}

/// When the requests are made.
fn now() -> DateTime<Utc> {
    at(600)
}

/// A database with the repo `alpha`, whose pool waits are recorded since long before the runs.
fn db() -> Connection {
    let conn = create_test_conn();
    insert_test_repo(&conn, "r1", "alpha", "/nonexistent/alpha");
    let since = at(-600).format("%Y-%m-%d %H:%M:%S").to_string();
    let changed = conn
        .execute(
            "UPDATE runkon_flow_schema_versions SET applied_at = ?1 WHERE version = 9",
            [since],
        )
        .unwrap();
    assert_eq!(changed, 1);
    conn
}

fn trends(conn: &Connection, repo: Option<&str>, limit: usize) -> QueueTrends {
    queue_trends(conn, &Config::default(), repo, limit, now()).unwrap()
}

fn alpha(conn: &Connection) -> RepoTrends {
    let mut got = trends(conn, Some("alpha"), MAX_LIMIT);
    assert_eq!(got.repos.len(), 1);
    got.repos.remove(0)
}

fn computed() -> usize {
    COMPUTED.with(|c| c.get())
}

/// A row `<run>-<name>` of `run` that works from minute `from` to `to`.
fn row(conn: &Connection, run: &str, name: &str, role: &str, from: i64, to: i64) -> String {
    let id = format!("{run}-{name}");
    insert_timed_step(
        conn,
        &id,
        run,
        name,
        role,
        "completed",
        at(from),
        Some(at(to)),
    );
    id
}

fn agent(conn: &Connection, run: &str, name: &str, from: i64, to: i64) -> String {
    row(conn, run, name, "actor", from, to)
}

fn script(conn: &Connection, run: &str, name: &str, from: i64, to: i64) -> String {
    row(conn, run, name, "script", from, to)
}

fn gate(conn: &Connection, run: &str, gate_type: &str, from: i64, to: i64) {
    let id = row(conn, run, gate_type, "gate", from, to);
    set_step_gate_type(conn, &id, gate_type);
}

fn pool_wait(conn: &Connection, run: &str, step: Option<&str>, from: i64, to: i64) {
    insert_run_wait(conn, run, step, "pool", "agent", at(from), Some(at(to)));
}

/// A ticket `label` of `alpha` queued onto `release/<milestone>` at minute `queued`. Returns the
/// item's and the ticket's ID.
fn ticket(conn: &Connection, label: &str, milestone: &str, queued: i64) -> (String, String) {
    insert_item_on_base(
        conn,
        "r1",
        label,
        &format!("release/{milestone}"),
        at(queued),
    )
}

/// A run of the queue `id` of `workflow` for the ticket `label`, from minute `from` to `to`.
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
    insert_queue_run(
        conn,
        id,
        &worktree,
        ticket,
        workflow,
        status,
        at(from),
        Some(at(to)),
    );
}

/// The item `item` merged, with its ticket run `run` and its merge run `merge`.
fn merged(conn: &Connection, item: &str, run: &str, merge: &str) {
    edit_item(conn, item, |i| {
        i.state = QueueState::Merged;
        i.workflow_run_id = Some(run.to_string());
        i.merge_run_id = Some(merge.to_string());
    })
    .unwrap();
}

/// A merge run `merge-<label>` from minute `from` to `to` with one `merge` script.
fn merge_run(conn: &Connection, label: &str, ticket: &str, from: i64, to: i64) -> String {
    let id = format!("merge-{label}");
    run(
        conn,
        &id,
        label,
        ticket,
        "verify-and-merge",
        "completed",
        from,
        to,
    );
    script(conn, &id, "merge", from, to);
    id
}

fn parts(agent: i64, tests: i64, ci: i64, pool: i64, person: i64, other: i64) -> TimeParts {
    TimeParts {
        agent: minutes(agent),
        tests: minutes(tests),
        ci: minutes(ci),
        pool: minutes(pool),
        person: minutes(person),
        other: minutes(other),
    }
}

fn step_times(entries: &[(&str, i64)]) -> BTreeMap<String, i64> {
    entries
        .iter()
        .map(|(name, min)| (name.to_string(), minutes(*min)))
        .collect()
}

/// A wait for the pool `agent` of `waited` minutes, the longest `longest`.
fn agent_wait(waited: i64, longest: i64) -> PoolWaitTimes {
    PoolWaitTimes {
        pool: "agent".to_string(),
        waited_ms: minutes(waited),
        longest_ms: minutes(longest),
    }
}

fn known_ticket(conn: &Connection, label: &str) -> (Option<String>, Option<String>) {
    let t = TicketSyncer::new(conn)
        .get_by_source_id("r1", label)
        .unwrap();
    (Some(t.title), Some(t.url))
}

/// Two finished milestones, in minutes:
///
/// - `1.1.0`, ticket #11, queued at 0. Its ticket run (10–60): `implement` works 10–30, the
///   script `verify` 30–45 with its own pool wait 30–35, the script `push` 45–50, a person's gate
///   50–60. Its merge run (70–90): `wait-for-pr-checks` 70–80, `merged-suites` 80–85,
///   `fixed-suites` 85–88, `merge` 88–90. Cost 1.5 + 0.25.
/// - `1.2.0`, tickets #21 and #22, queued at 100; #21 blocks #22. #21's run (100–130):
///   `implement` 100–120, `verify-build` 115–125 (5 of it under `implement`), `verify-test`
///   125–130; its merge 135–140. #22's run (142–162): `implement` 142–152, the script
///   `frobnicate` 152–162; its merge 165–170. Costs 2.0, and 0.5 + 0.125.
fn two_milestones() -> Connection {
    let conn = db();

    let (item11, t11) = ticket(&conn, "11", "1.1.0", 0);
    run(
        &conn,
        "run-11",
        "11",
        &t11,
        DEFAULT_WORKFLOW,
        "completed",
        10,
        60,
    );
    agent(&conn, "run-11", "implement", 10, 30);
    let verify = script(&conn, "run-11", "verify", 30, 45);
    pool_wait(&conn, "run-11", Some(&verify), 30, 35);
    script(&conn, "run-11", "push", 45, 50);
    gate(&conn, "run-11", "human_approval", 50, 60);
    run(
        &conn,
        "merge-11",
        "11",
        &t11,
        "verify-and-merge",
        "completed",
        70,
        90,
    );
    script(&conn, "merge-11", "wait-for-pr-checks", 70, 80);
    script(&conn, "merge-11", "merged-suites", 80, 85);
    script(&conn, "merge-11", "fixed-suites", 85, 88);
    script(&conn, "merge-11", "merge", 88, 90);
    spend(&conn, "run-11", 1.5);
    spend(&conn, "merge-11", 0.25);
    merged(&conn, &item11, "run-11", "merge-11");

    let (item21, t21) = ticket(&conn, "21", "1.2.0", 100);
    let (item22, t22) = ticket(&conn, "22", "1.2.0", 100);
    run(
        &conn,
        "run-21",
        "21",
        &t21,
        DEFAULT_WORKFLOW,
        "completed",
        100,
        130,
    );
    agent(&conn, "run-21", "implement", 100, 120);
    script(&conn, "run-21", "verify-build", 115, 125);
    script(&conn, "run-21", "verify-test", 125, 130);
    let merge21 = merge_run(&conn, "21", &t21, 135, 140);
    spend(&conn, "run-21", 2.0);
    merged(&conn, &item21, "run-21", &merge21);

    run(
        &conn,
        "run-22",
        "22",
        &t22,
        DEFAULT_WORKFLOW,
        "completed",
        142,
        162,
    );
    agent(&conn, "run-22", "implement", 142, 152);
    script(&conn, "run-22", "frobnicate", 152, 162);
    let merge22 = merge_run(&conn, "22", &t22, 165, 170);
    spend(&conn, "run-22", 0.5);
    spend(&conn, &merge22, 0.125);
    merged(&conn, &item22, "run-22", &merge22);
    insert_blocks_edge(&conn, &t21, &t22);
    conn
}

#[test]
fn two_finished_milestones_with_a_known_answer() {
    let conn = two_milestones();
    let got = alpha(&conn);
    assert_eq!(got.repo, "alpha");
    assert!(got.failures.is_empty());

    let (title21, url21) = known_ticket(&conn, "21");
    let (title22, url22) = known_ticket(&conn, "22");
    let (title11, url11) = known_ticket(&conn, "11");
    let newest = MilestoneTrends {
        milestone: "1.2.0".to_string(),
        first_queued_at: at(100).to_rfc3339(),
        last_merged_at: at(170).to_rfc3339(),
        wall_ms: minutes(70),
        pool_waits_recorded: PoolWaitsRecorded::All,
        chain: vec!["21".to_string(), "22".to_string()],
        merged_tickets: 2,
        totals: MilestoneTotals {
            cost_usd: 2.625,
            parts_ms: parts(30, 10, 0, 0, 0, 20),
            steps_ms: step_times(&[
                ("frobnicate", 10),
                ("implement", 30),
                ("merge", 10),
                ("verify", 15),
            ]),
            pool_waits: Some(Vec::new()),
        },
        tickets: vec![
            TicketTrends {
                ticket: "21".to_string(),
                title: title21,
                url: url21,
                cost_usd: 2.0,
                run_ids: vec!["run-21".to_string(), "merge-21".to_string()],
                parts_ms: parts(20, 10, 0, 0, 0, 5),
                kind: None,
                pool_waits: Some(Vec::new()),
            },
            TicketTrends {
                ticket: "22".to_string(),
                title: title22,
                url: url22,
                cost_usd: 0.625,
                run_ids: vec!["run-22".to_string(), "merge-22".to_string()],
                parts_ms: parts(10, 0, 0, 0, 0, 15),
                kind: None,
                pool_waits: Some(Vec::new()),
            },
        ],
    };
    let oldest = MilestoneTrends {
        milestone: "1.1.0".to_string(),
        first_queued_at: at(0).to_rfc3339(),
        last_merged_at: at(90).to_rfc3339(),
        wall_ms: minutes(90),
        pool_waits_recorded: PoolWaitsRecorded::All,
        chain: vec!["11".to_string()],
        merged_tickets: 1,
        totals: MilestoneTotals {
            cost_usd: 1.75,
            parts_ms: parts(20, 18, 10, 5, 10, 7),
            steps_ms: step_times(&[
                ("implement", 20),
                ("merge", 2),
                ("merged-suites", 8),
                ("push", 5),
                ("verify", 10),
                ("wait-for-pr-checks", 10),
            ]),
            pool_waits: Some(vec![agent_wait(5, 5)]),
        },
        tickets: vec![TicketTrends {
            ticket: "11".to_string(),
            title: title11,
            url: url11,
            cost_usd: 1.75,
            run_ids: vec!["run-11".to_string(), "merge-11".to_string()],
            parts_ms: parts(20, 18, 10, 5, 10, 7),
            kind: None,
            pool_waits: Some(vec![agent_wait(5, 5)]),
        }],
    };
    assert_eq!(got.milestones, vec![newest, oldest]);
}

/// Ticket #31: `implement` works 0–20, the script `verify` 10–40 with its own pool wait 20–30,
/// and a person's gate 35–50. Ticket #32: `implement` 0–40, while its run waits for a place
/// 20–30. Both wait for a pool at the same time.
fn overlapping() -> Connection {
    let conn = db();
    let (item31, t31) = ticket(&conn, "31", "2.0.0", 0);
    run(
        &conn,
        "run-31",
        "31",
        &t31,
        DEFAULT_WORKFLOW,
        "completed",
        0,
        60,
    );
    agent(&conn, "run-31", "implement", 0, 20);
    let verify = script(&conn, "run-31", "verify", 10, 40);
    pool_wait(&conn, "run-31", Some(&verify), 20, 30);
    gate(&conn, "run-31", "human_review", 35, 50);
    let merge31 = merge_run(&conn, "31", &t31, 60, 62);
    merged(&conn, &item31, "run-31", &merge31);

    let (item32, t32) = ticket(&conn, "32", "2.0.0", 0);
    run(
        &conn,
        "run-32",
        "32",
        &t32,
        DEFAULT_WORKFLOW,
        "completed",
        0,
        40,
    );
    agent(&conn, "run-32", "implement", 0, 40);
    pool_wait(&conn, "run-32", None, 20, 30);
    let merge32 = merge_run(&conn, "32", &t32, 62, 64);
    merged(&conn, &item32, "run-32", &merge32);
    conn
}

#[test]
fn overlapping_steps_count_once_for_the_first_part() {
    let conn = overlapping();
    let got = alpha(&conn).milestones.remove(0);
    // `verify` under `implement` is agent; under the person's gate it is tests.
    assert_eq!(got.tickets[0].parts_ms, parts(20, 10, 0, 10, 10, 2));
}

#[test]
fn a_pool_wait_inside_verify_is_pool() {
    let conn = overlapping();
    let got = alpha(&conn).milestones.remove(0);
    assert_eq!(got.tickets[0].ticket, "31");
    assert_eq!(got.tickets[0].parts_ms.pool, minutes(10));
    assert_eq!(got.tickets[0].parts_ms.tests, minutes(10));
    // The wait isn't a part of the step's time either.
    assert_eq!(got.totals.steps_ms["verify"], minutes(20));
}

#[test]
fn two_tickets_that_wait_at_the_same_time_each_count_their_wait() {
    let conn = overlapping();
    let got = alpha(&conn).milestones.remove(0);
    assert_eq!(got.tickets[1].ticket, "32");
    // The run's own wait for a place is pool, not the time of its step.
    assert_eq!(got.tickets[1].parts_ms, parts(30, 0, 0, 10, 0, 2));
    assert_eq!(got.totals.parts_ms.pool, minutes(20));
    // The report counts no pool wait: some step of the milestone worked all along.
    let report = milestone_report(&conn, &Config::default(), "alpha", "2.0.0", now())
        .unwrap()
        .unwrap();
    assert_eq!(report.waits_ms.pool, Some(0));
}

#[test]
fn the_report_and_the_trends_give_the_same_pool_waits_for_a_ticket() {
    let conn = overlapping();
    // #31 also waits for `compute` after its gate, while no step of it works.
    insert_run_wait(
        &conn,
        "run-31",
        None,
        "pool",
        "compute",
        at(50),
        Some(at(60)),
    );
    let got = alpha(&conn).milestones.remove(0);
    let report = milestone_report(&conn, &Config::default(), "alpha", "2.0.0", now())
        .unwrap()
        .unwrap();
    assert_eq!(got.tickets.len(), 2);
    for ticket in &got.tickets {
        let reported = report.tickets.iter().find(|t| t.ticket == ticket.ticket);
        assert_eq!(
            Some(&ticket.pool_waits),
            reported.map(|t| &t.pool_waits),
            "#{}",
            ticket.ticket
        );
    }
    // #31's wait for `agent` is in a step, which doesn't work while it waits; #32's is under
    // its `implement`, so it took none of #32's time.
    let compute = PoolWaitTimes {
        pool: "compute".to_string(),
        waited_ms: minutes(10),
        longest_ms: minutes(10),
    };
    let both = Some(vec![agent_wait(10, 10), compute]);
    assert_eq!(got.tickets[0].pool_waits, both);
    assert_eq!(got.tickets[1].pool_waits, Some(Vec::new()));
    assert_eq!(got.totals.pool_waits, both);
    assert_eq!(report.pool_waits, got.totals.pool_waits);
}

#[test]
fn pool_waits_not_recorded_for_all_runs_are_null() {
    let conn = two_milestones();
    // After #11's run started, before its merge run.
    conn.execute(
        "UPDATE runkon_flow_schema_versions SET applied_at = ?1 WHERE version = 9",
        [at(20).format("%Y-%m-%d %H:%M:%S").to_string()],
    )
    .unwrap();
    let got = alpha(&conn);
    let (newest, oldest) = (&got.milestones[0], &got.milestones[1]);
    assert_eq!(oldest.pool_waits_recorded, PoolWaitsRecorded::Some);
    assert_eq!(oldest.totals.pool_waits, None);
    assert_eq!(oldest.tickets[0].pool_waits, None);
    assert_eq!(newest.totals.pool_waits, Some(Vec::new()));
    let json = serde_json::to_value(oldest).unwrap();
    assert!(json["totals"]["pool_waits"].is_null(), "{json}");
    assert!(json["tickets"][0]["pool_waits"].is_null(), "{json}");
}

#[test]
fn a_ticket_whose_run_stopped_and_was_replaced_has_the_cost_and_time_of_both() {
    let conn = db();
    let (item, t) = ticket(&conn, "41", "3.0.0", 0);
    // The first run stopped; the new one called a child run.
    run(
        &conn,
        "run-41a",
        "41",
        &t,
        DEFAULT_WORKFLOW,
        "stopped",
        0,
        20,
    );
    agent(&conn, "run-41a", "implement", 0, 20);
    run(
        &conn,
        "run-41b",
        "41",
        &t,
        DEFAULT_WORKFLOW,
        "completed",
        30,
        50,
    );
    agent(&conn, "run-41b", "implement", 30, 40);
    let call = row(&conn, "run-41b", "review", "workflow", 40, 50);
    insert_test_wf_run(&conn, "child-41", "review-pr", "completed", None);
    set_step_child_run(&conn, &call, "child-41");
    agent(&conn, "child-41", "review-rust", 40, 50);
    let merge = merge_run(&conn, "41", &t, 60, 65);
    spend(&conn, "run-41a", 1.0);
    spend(&conn, "run-41b", 2.0);
    link_child(&conn, "run-41b", "child-41");
    spend(&conn, "child-41", 0.5);
    spend(&conn, &merge, 0.25);
    merged(&conn, &item, "run-41b", &merge);

    let got = alpha(&conn).milestones.remove(0);
    let ticket = &got.tickets[0];
    assert_eq!(
        ticket.run_ids,
        vec!["run-41a".to_string(), "run-41b".to_string(), merge.clone()]
    );
    assert_eq!(ticket.cost_usd, 3.75);
    assert_eq!(ticket.parts_ms, parts(40, 0, 0, 0, 0, 5));
    assert_eq!(got.totals.steps_ms["implement"], minutes(30));
    assert_eq!(got.totals.steps_ms["review-rust"], minutes(10));
    assert!(!got.totals.steps_ms.contains_key("review"), "a call step");
}

#[test]
fn verify_acceptance_as_an_agent_is_agent_and_an_unknown_script_is_other() {
    let conn = db();
    let (item, t) = ticket(&conn, "51", "4.0.0", 0);
    run(
        &conn,
        "run-51",
        "51",
        &t,
        DEFAULT_WORKFLOW,
        "completed",
        0,
        25,
    );
    agent(&conn, "run-51", "verify-acceptance", 0, 10);
    script(&conn, "run-51", "frobnicate", 10, 15);
    script(&conn, "run-51", "wait-for-pr-checks", 15, 25);
    let merge = merge_run(&conn, "51", &t, 30, 32);
    merged(&conn, &item, "run-51", &merge);

    let got = alpha(&conn).milestones.remove(0);
    assert_eq!(got.tickets[0].parts_ms, parts(10, 0, 10, 0, 0, 7));
    assert_eq!(steps::class("verify-acceptance", "actor"), Part::Agent);
    assert_eq!(steps::class("frobnicate", "script"), Part::Other);
}

#[test]
fn a_milestone_is_listed_only_once_its_last_item_merged() {
    let conn = db();
    let (one, t1) = ticket(&conn, "61", "5.0.0", 0);
    run(
        &conn,
        "run-61",
        "61",
        &t1,
        DEFAULT_WORKFLOW,
        "completed",
        0,
        10,
    );
    agent(&conn, "run-61", "implement", 0, 10);
    let merge61 = merge_run(&conn, "61", &t1, 10, 12);
    merged(&conn, &one, "run-61", &merge61);
    assert_eq!(alpha(&conn).milestones.len(), 1);

    let (two, t2) = ticket(&conn, "62", "5.0.0", 20);
    let unlisted = |what: &str| {
        assert!(alpha(&conn).milestones.is_empty(), "{what}");
        assert!(trends(&conn, None, MAX_LIMIT).repos.is_empty(), "{what}");
    };
    unlisted("queued");
    set_state(&conn, &two, QueueState::Running, None).unwrap();
    unlisted("running");
    set_state(&conn, &two, QueueState::Merging, None).unwrap();
    unlisted("merging");
    park_item(&conn, &two, "it failed", ParkedFrom::Run, None, None, None).unwrap();
    unlisted("parked");
    set_state(&conn, &two, QueueState::Pending, None).unwrap();

    run(
        &conn,
        "run-62",
        "62",
        &t2,
        DEFAULT_WORKFLOW,
        "completed",
        20,
        30,
    );
    agent(&conn, "run-62", "implement", 20, 30);
    let merge62 = merge_run(&conn, "62", &t2, 30, 32);
    merged(&conn, &two, "run-62", &merge62);
    let got = alpha(&conn).milestones;
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].merged_tickets, 2);
    assert_eq!(got[0].last_merged_at, at(32).to_rfc3339());
}

/// A failed top-level run `id` of `alpha` for the ticket `label`, ended at `ended`, whose step
/// `step` with the role `role` failed with `error`.
#[allow(clippy::too_many_arguments)]
fn failed_run(
    conn: &Connection,
    id: &str,
    label: &str,
    step: &str,
    role: &str,
    error: &str,
    ended: DateTime<Utc>,
) -> String {
    let (_, t) = insert_item_on_base(conn, "r1", label, "main", at(0));
    let worktree = format!("wt-{label}");
    let started = ended - Duration::minutes(10);
    insert_queue_run(
        conn,
        id,
        &worktree,
        &t,
        DEFAULT_WORKFLOW,
        "failed",
        started,
        Some(ended),
    );
    set_run_end(conn, id, "r1", "failed", ended);
    failed_step(conn, id, step, role, started, error)
}

/// A failed row `<run>-<step>` of `run` with the error `error`.
fn failed_step(
    conn: &Connection,
    run: &str,
    step: &str,
    role: &str,
    started: DateTime<Utc>,
    error: &str,
) -> String {
    let id = format!("{run}-{step}");
    insert_timed_step(conn, &id, run, step, role, "failed", started, Some(started));
    set_step_error(conn, &id, Some(error), Some(error));
    id
}

#[test]
fn a_chain_of_three_failed_runs_gives_one_failure_for_the_step_at_its_end() {
    let conn = db();
    let ended = at(500);
    let started = ended - Duration::minutes(10);
    let call = failed_run(
        &conn,
        "root",
        "71",
        "review",
        "workflow",
        "Sub-workflow 'review-pr' failed",
        ended,
    );
    insert_test_wf_run(&conn, "child", "review-pr", "failed", None);
    set_step_child_run(&conn, &call, "child");
    let inner = failed_step(
        &conn,
        "child",
        "pipeline",
        "workflow",
        started,
        "Sub-workflow 'checks' failed",
    );
    insert_test_wf_run(&conn, "grandchild", "checks", "failed", None);
    set_step_child_run(&conn, &inner, "grandchild");
    failed_step(
        &conn,
        "grandchild",
        "verify",
        "script",
        started,
        "Script 'verify' exited with code 1\nlint failed\nsee the log",
    );

    let got = alpha(&conn).failures;
    assert_eq!(
        got,
        vec![StepFailures {
            step: "verify".to_string(),
            count: 1,
            last_at: ended.to_rfc3339(),
            last_error: Some("lint failed".to_string()),
            occurrences: vec![FailureOccurrence {
                run_id: "root".to_string(),
                ticket: Some("71".to_string()),
                at: ended.to_rfc3339(),
            }],
        }]
    );
}

#[test]
fn a_dry_run_a_cancel_a_shutdown_and_an_old_failure_give_no_failure() {
    let conn = db();
    let error = "Script 'lint' exited with code 1";
    failed_run(&conn, "dry", "81", "lint", "script", error, at(500));
    set_run_dry_run(&conn, "dry");
    let cancelled = failed_run(&conn, "cancelled", "82", "build", "script", "x", at(500));
    set_step_error(&conn, &cancelled, Some(STEP_ERROR_CANCELLED), None);
    let shutdown = failed_run(&conn, "shutdown", "83", "test", "script", "x", at(500));
    set_step_error(&conn, &shutdown, None, Some(RESULT_EXECUTOR_SHUTDOWN));
    let old = now() - Duration::days(FAILURE_DAYS) - Duration::minutes(1);
    failed_run(&conn, "old", "84", "old-step", "script", "it broke", old);
    assert_eq!(alpha(&conn).failures, vec![]);

    // The same failure within the 30 days counts.
    failed_run(
        &conn,
        "recent",
        "85",
        "old-step",
        "script",
        "it broke",
        at(500),
    );
    let got = alpha(&conn).failures;
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].step, "old-step");
    assert_eq!(got[0].occurrences[0].run_id, "recent");
}

#[test]
fn runkon_flows_cancel_and_shutdown_texts_are_pinned() {
    assert_eq!(STEP_ERROR_CANCELLED, "cancelled");
    assert_eq!(RESULT_EXECUTOR_SHUTDOWN, "executor shutdown requested");
}

#[test]
fn the_first_error_line_leaves_the_script_exit_line_out() {
    assert_eq!(
        error_line(
            Some("Script 'verify' exited with code 101\n\n  tests failed\nmore"),
            None
        ),
        Some("tests failed".to_string())
    );
    assert_eq!(
        error_line(Some("Script 'verify' exited with code 1"), None),
        Some("Script 'verify' exited with code 1".to_string())
    );
    assert_eq!(
        error_line(Some("timed out\nafter 10m"), Some("ignored")),
        Some("timed out".to_string())
    );
    assert_eq!(
        error_line(Some("  "), Some("Script 'x' exited with code -1\nkilled")),
        Some("killed".to_string())
    );
    assert_eq!(error_line(None, None), None);
}

/// Three finished milestones of `alpha`, merged at 12, 42 and 72, and one of `beta`.
fn three_milestones_and_beta() -> Connection {
    let conn = db();
    for (n, milestone) in [(0, "7.0.0"), (1, "7.1.0"), (2, "7.2.0")] {
        let label = format!("9{n}");
        let start = n * 30;
        let (item, t) = ticket(&conn, &label, milestone, start);
        let id = format!("run-{label}");
        run(
            &conn,
            &id,
            &label,
            &t,
            DEFAULT_WORKFLOW,
            "completed",
            start,
            start + 10,
        );
        agent(&conn, &id, "implement", start, start + 10);
        let merge = merge_run(&conn, &label, &t, start + 10, start + 12);
        merged(&conn, &item, &id, &merge);
    }
    insert_test_repo(&conn, "r2", "beta", "/nonexistent/beta");
    let (item, t) = insert_item_on_base(&conn, "r2", "b1", "release/1.0.0", at(0));
    run(
        &conn,
        "run-b1",
        "b1",
        &t,
        DEFAULT_WORKFLOW,
        "completed",
        0,
        10,
    );
    let merge = merge_run(&conn, "b1", &t, 10, 12);
    merged(&conn, &item, "run-b1", &merge);
    conn
}

#[test]
fn limit_gives_the_newest_milestones_of_each_repo() {
    let conn = three_milestones_and_beta();
    let got = trends(&conn, Some("alpha"), 2);
    let names: Vec<&str> = got.repos[0]
        .milestones
        .iter()
        .map(|m| m.milestone.as_str())
        .collect();
    assert_eq!(names, ["7.2.0", "7.1.0"]);
}

#[test]
fn limit_works_out_only_the_milestones_it_lists() {
    let conn = three_milestones_and_beta();
    let before = computed();
    let got = trends(&conn, Some("alpha"), 1);
    assert_eq!(got.repos[0].milestones.len(), 1);
    assert_eq!(computed() - before, 1);
}

#[test]
fn repo_gives_that_repo_and_without_it_every_repo_with_a_finished_milestone() {
    let conn = three_milestones_and_beta();
    insert_test_repo(&conn, "r3", "gamma", "/nonexistent/gamma");
    let all = trends(&conn, None, DEFAULT_LIMIT);
    let repos: Vec<&str> = all.repos.iter().map(|r| r.repo.as_str()).collect();
    assert_eq!(repos, ["alpha", "beta"]);
    assert_eq!(all.repos[0].milestones.len(), 3);

    let beta = trends(&conn, Some("beta"), DEFAULT_LIMIT);
    assert_eq!(beta.repos.len(), 1);
    assert_eq!(beta.repos[0].repo, "beta");
    assert_eq!(beta.repos[0].milestones[0].milestone, "1.0.0");

    // A repo asked for is listed without a finished milestone too.
    let gamma = trends(&conn, Some("gamma"), DEFAULT_LIMIT);
    assert_eq!(gamma.repos.len(), 1);
    assert!(gamma.repos[0].milestones.is_empty());
}

#[test]
fn an_unknown_repo_and_a_limit_out_of_range_are_refused() {
    let conn = three_milestones_and_beta();
    let unknown = queue_trends(&conn, &Config::default(), Some("nope"), 6, now()).unwrap_err();
    assert!(
        matches!(unknown, ConductorError::RepoNotFound { ref slug } if slug == "nope"),
        "{unknown}"
    );
    for limit in [0, MAX_LIMIT + 1] {
        let err = queue_trends(&conn, &Config::default(), None, limit, now()).unwrap_err();
        assert!(matches!(err, ConductorError::InvalidInput(_)), "{err}");
    }
    assert_eq!(trends(&conn, None, MAX_LIMIT).repos.len(), 2);
}

#[test]
fn a_second_request_reads_no_steps_and_a_new_item_or_run_works_a_milestone_out_again() {
    let conn = two_milestones();
    let first = alpha(&conn);
    assert_eq!(computed(), 2);

    let second = alpha(&conn);
    assert_eq!(computed(), 2, "both milestones were kept");
    assert_eq!(second, first);

    // A new item makes 1.1.0 unfinished; once it merged, only 1.1.0 is worked out again.
    let (item, t) = ticket(&conn, "12", "1.1.0", 95);
    assert_eq!(alpha(&conn).milestones.len(), 1);
    assert_eq!(computed(), 2, "1.2.0 was kept");
    run(
        &conn,
        "run-12",
        "12",
        &t,
        DEFAULT_WORKFLOW,
        "completed",
        95,
        99,
    );
    agent(&conn, "run-12", "implement", 95, 99);
    let merge = merge_run(&conn, "12", &t, 99, 100);
    merged(&conn, &item, "run-12", &merge);
    let third = alpha(&conn);
    assert_eq!(computed(), 3);
    assert_eq!(third.milestones[1].merged_tickets, 2);

    // A new run of a ticket of 1.2.0.
    let t21 = TicketSyncer::new(&conn)
        .get_by_source_id("r1", "21")
        .unwrap()
        .id;
    run(
        &conn,
        "again-21",
        "21",
        &t21,
        "iterate-pr",
        "completed",
        141,
        142,
    );
    let fourth = alpha(&conn);
    assert_eq!(computed(), 4);
    assert!(fourth.milestones[0].tickets[0]
        .run_ids
        .contains(&"again-21".to_string()));
    alpha(&conn);
    assert_eq!(computed(), 4);
}

#[test]
fn kept_figures_read_back_as_they_were_written() {
    let conn = two_milestones();
    let first = alpha(&conn).milestones.remove(1);
    assert_eq!(first.totals.pool_waits, Some(vec![agent_wait(5, 5)]));
    let items: Vec<cache::ItemKey> = Vec::new();
    let print = cache::fingerprint(&items, &[]);
    cache::write(&conn, "r1", "x", &print, &first, now()).unwrap();
    assert_eq!(cache::read(&conn, "r1", "x", &print).unwrap(), Some(first));
    assert_eq!(cache::read(&conn, "r1", "x", "another").unwrap(), None);
}

fn kinds(trends: &RepoTrends) -> Vec<(String, Option<TicketKind>)> {
    trends
        .milestones
        .iter()
        .flat_map(|m| m.tickets.iter())
        .map(|t| (t.ticket.clone(), t.kind))
        .collect()
}

fn label(conn: &Connection, number: &str, labels: &str) {
    let changed = conn
        .execute(
            "UPDATE tickets SET labels = ?1 WHERE repo_id = 'r1' AND source_id = ?2",
            [labels, number],
        )
        .unwrap();
    assert_eq!(changed, 1);
}

#[test]
fn each_ticket_has_the_kind_of_its_labels_as_they_are_now() {
    let conn = two_milestones();
    label(&conn, "21", r#"["bug","enhancement"]"#);
    label(&conn, "11", r#"["documentation"]"#);
    let first = alpha(&conn);
    assert_eq!(
        kinds(&first),
        vec![
            ("21".to_string(), Some(TicketKind::Bug)),
            ("22".to_string(), None),
            ("11".to_string(), Some(TicketKind::Upkeep)),
        ]
    );
    let json = serde_json::to_value(&first).unwrap();
    assert_eq!(json["milestones"][0]["tickets"][0]["kind"], "bug");
    assert!(json["milestones"][0]["tickets"][1]["kind"].is_null());

    // A label changed later: the figures come from the cache, the kind is the new one.
    label(&conn, "22", r#"["enhancement"]"#);
    let computed_before = computed();
    let again = alpha(&conn);
    assert_eq!(computed(), computed_before, "from the cache");
    assert_eq!(
        again.milestones[0].tickets[1].kind,
        Some(TicketKind::Feature)
    );
}

#[test]
fn a_cached_ticket_without_a_kind_still_reads() {
    let json = serde_json::json!({
        "ticket": "1", "title": null, "url": null, "cost_usd": 0.0, "run_ids": [],
        "parts_ms": { "agent": 0, "tests": 0, "ci": 0, "pool": 0, "person": 0, "other": 0 }
    });
    let ticket: TicketTrends = serde_json::from_value(json).unwrap();
    assert_eq!(ticket.kind, None);
    assert_eq!(ticket.pool_waits, None);
    let totals = serde_json::json!({
        "cost_usd": 0.0, "steps_ms": {},
        "parts_ms": { "agent": 0, "tests": 0, "ci": 0, "pool": 0, "person": 0, "other": 0 }
    });
    let totals: MilestoneTotals = serde_json::from_value(totals).unwrap();
    assert_eq!(totals.pool_waits, None);
}
