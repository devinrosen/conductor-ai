//! The plan of the open milestones (#4581): reading `After:` lines, the order, the states, the
//! warnings and the sync requests.

use chrono::TimeDelta;
use serde_json::json;

use super::*;
use crate::error::ConductorError;
use crate::milestones::test_support::{
    set_github, store_failed, store_synced, SeedBlocker, SeedMilestone, SeedTicket,
};
use crate::milestones::{repos_to_sync, MilestoneIssueState as S, SyncReason};
use crate::queue::test_setters;
use crate::queue::QueueState;
use crate::test_helpers::{create_test_conn, insert_test_repo};

fn now() -> DateTime<Utc> {
    "2027-01-04T18:14:00Z".parse().unwrap()
}

/// A minute before [`now`]: fresh data.
fn fresh() -> DateTime<Utc> {
    now() - TimeDelta::minutes(1)
}

/// Register `slug` as `id`, with its tickets from the GitHub repo `github`.
fn add(conn: &Connection, id: &str, slug: &str, github: &str) {
    insert_test_repo(conn, id, slug, &format!("/tmp/{slug}"));
    set_github(conn, id, github);
}

/// `my-app` (`r1`, `me/my-app`) and `my-lib` (`r2`, `me/my-lib`), never synced.
fn db() -> Connection {
    let conn = create_test_conn();
    add(&conn, "r1", "my-app", "me/my-app");
    add(&conn, "r2", "my-lib", "me/my-lib");
    conn
}

fn after(github: &str, number: u64) -> String {
    format!("After: https://github.com/{github}/milestone/{number}")
}

/// Milestone `number` of `me/my-app` with the description `lines`, one per line.
fn app(number: u64, title: &str, lines: &[String]) -> SeedMilestone {
    milestone("me/my-app", number, title, lines)
}

fn milestone(github: &str, number: u64, title: &str, lines: &[String]) -> SeedMilestone {
    let description = (!lines.is_empty()).then(|| lines.join("\n"));
    SeedMilestone::new(github, number, title, description.as_deref())
}

fn sync_app(conn: &Connection, milestones: &[SeedMilestone], tickets: &[SeedTicket]) {
    store_synced(conn, "r1", "me/my-app", milestones, tickets, fresh());
}

fn sync_lib(conn: &Connection, milestones: &[SeedMilestone], tickets: &[SeedTicket]) {
    store_synced(conn, "r2", "me/my-lib", milestones, tickets, fresh());
}

fn run(conn: &Connection) -> Plan {
    plan(conn, &Config::default(), &[], now()).unwrap()
}

fn run_for(conn: &Connection, repos: &[&str]) -> Result<Plan> {
    let repos: Vec<String> = repos.iter().map(|r| r.to_string()).collect();
    plan(conn, &Config::default(), &repos, now())
}

fn repo<'a>(plan: &'a Plan, slug: &str) -> &'a RepoPlan {
    plan.repos.iter().find(|r| r.repo == slug).unwrap()
}

fn milestones<'a>(plan: &'a Plan, slug: &str) -> &'a [PlannedMilestone] {
    repo(plan, slug).milestones.as_deref().unwrap()
}

fn order(plan: &Plan, slug: &str) -> Vec<u64> {
    milestones(plan, slug).iter().map(|m| m.number).collect()
}

fn planned<'a>(plan: &'a Plan, slug: &str, number: u64) -> &'a PlannedMilestone {
    let all = milestones(plan, slug);
    all.iter().find(|m| m.number == number).unwrap()
}

fn known(repo: &str, number: u64, title: &str) -> MilestoneRef {
    MilestoneRef {
        repo: repo.to_string(),
        number,
        title: Some(title.to_string()),
    }
}

fn address(github: &str, number: u64) -> AfterLine {
    AfterLine::Address {
        github_repo: github.to_string(),
        number,
        url: format!("https://github.com/{github}/milestone/{number}"),
    }
}

// Reading the line.

#[test]
fn one_after_line_is_read() {
    let lines =
        parse_after_lines("Faster lists.\n\nAfter: https://github.com/me/my-app/milestone/12");
    assert_eq!(lines, [address("me/my-app", 12)]);
}

#[test]
fn several_after_lines_are_read_in_order_also_of_another_repo() {
    let description = format!(
        "{}\nSome text.\n{}",
        after("me/my-app", 12),
        after("them/other", 3)
    );
    assert_eq!(
        parse_after_lines(&description),
        [address("me/my-app", 12), address("them/other", 3)]
    );
}

#[test]
fn case_and_spaces_around_the_line_do_not_matter() {
    let lines = parse_after_lines("  AFTER :  https://GitHub.com/Me/My-App/Milestone/3/  \n\tafter:http://github.com/me/my-app/milestone/4");
    assert_eq!(
        lines,
        [
            AfterLine::Address {
                github_repo: "Me/My-App".to_string(),
                number: 3,
                url: "https://GitHub.com/Me/My-App/Milestone/3/".to_string(),
            },
            AfterLine::Address {
                github_repo: "me/my-app".to_string(),
                number: 4,
                url: "http://github.com/me/my-app/milestone/4".to_string(),
            },
        ]
    );
}

#[test]
fn a_line_inside_a_sentence_is_ignored() {
    let description = "This comes after: https://github.com/me/my-app/milestone/12\n\
                       - After: https://github.com/me/my-app/milestone/13\n\
                       Afterwards: https://github.com/me/my-app/milestone/14\n\
                       See After: https://github.com/me/my-app/milestone/15";
    assert!(parse_after_lines(description).is_empty());
}

#[test]
fn a_title_or_version_instead_of_an_address_is_a_warning() {
    let lines = parse_after_lines(
        "After: 1.5.0\nAfter: Keys and roles\nAfter: https://github.com/me/my-app/issues/3\nAfter:",
    );
    assert_eq!(
        lines,
        [
            AfterLine::NotAnAddress("1.5.0".to_string()),
            AfterLine::NotAnAddress("Keys and roles".to_string()),
            AfterLine::NotAnAddress("https://github.com/me/my-app/issues/3".to_string()),
            AfterLine::NotAnAddress(String::new()),
        ]
    );

    let conn = db();
    sync_app(&conn, &[app(9, "Old ideas", &["After: 1.5.0".into()])], &[]);
    let plan = run(&conn);
    assert_eq!(
        plan.warnings,
        [PlanWarning::NotAnAddress {
            repo: "my-app".to_string(),
            number: 9,
            text: "1.5.0".to_string(),
        }]
    );
    // A line that isn't an address gives no order.
    assert!(!planned(&plan, "my-app", 9).order_given);
}

#[test]
fn other_addresses_are_not_a_milestone() {
    for text in [
        "https://gitlab.com/me/my-app/milestone/3",
        "ftp://github.com/me/my-app/milestone/3",
        "https://github.com/me/my-app/milestone/three",
        "https://github.com/me/my-app/milestone/+3",
        "https://github.com/me/milestone/3",
        "https://github.com/me/my-app/milestone/3/extra",
        "github.com/me/my-app/milestone/3",
    ] {
        assert_eq!(parse_milestone_address(text), None, "{text}");
    }
}

// The order.

#[test]
fn a_chain_is_listed_in_its_order() {
    let conn = db();
    sync_app(
        &conn,
        &[
            app(11, "1.4.1", &[]),
            app(12, "Keys and roles", &[after("me/my-app", 11)]),
            app(14, "Faster lists", &[after("me/my-app", 12)]),
            app(10, "Later", &[after("me/my-app", 14)]),
        ],
        &[],
    );
    let plan = run(&conn);
    assert_eq!(order(&plan, "my-app"), [11, 12, 14, 10]);
    assert!(milestones(&plan, "my-app").iter().all(|m| m.order_given));
    assert!(planned(&plan, "my-app", 11).after.is_empty());
    assert_eq!(
        planned(&plan, "my-app", 12).after,
        [known("my-app", 11, "1.4.1")]
    );
    assert_eq!(
        planned(&plan, "my-app", 14).after,
        [known("my-app", 12, "Keys and roles")]
    );
    assert!(plan.warnings.is_empty());
}

#[test]
fn two_after_the_same_one_are_listed_by_number() {
    let conn = db();
    sync_app(
        &conn,
        &[
            app(20, "B", &[after("me/my-app", 5)]),
            app(10, "A", &[after("me/my-app", 5)]),
            app(5, "First", &[]),
        ],
        &[],
    );
    assert_eq!(order(&run(&conn), "my-app"), [5, 10, 20]);
}

#[test]
fn a_line_to_another_repo_orders_across_repos() {
    let conn = db();
    sync_app(
        &conn,
        &[
            app(1, "Uses pools", &[after("me/my-lib", 2)]),
            app(5, "Before pools", &[]),
            app(7, "Alone", &[]),
        ],
        &[],
    );
    sync_lib(
        &conn,
        &[milestone(
            "me/my-lib",
            2,
            "Pool types",
            &[after("me/my-app", 5)],
        )],
        &[],
    );
    let plan = run(&conn);
    // 1 comes after my-lib's 2, which comes after 5.
    assert_eq!(order(&plan, "my-app"), [5, 1, 7]);
    assert_eq!(order(&plan, "my-lib"), [2]);
    assert_eq!(
        planned(&plan, "my-app", 1).after,
        [known("my-lib", 2, "Pool types")]
    );
    // Shown alone, the repo keeps the order the other repo gives it.
    let alone = run_for(&conn, &["my-app"]).unwrap();
    assert_eq!(order(&alone, "my-app"), [5, 1, 7]);
    assert_eq!(alone.repos.len(), 1);
}

#[test]
fn a_circle_is_a_warning_and_its_milestones_are_listed_by_number() {
    let conn = db();
    sync_app(
        &conn,
        &[
            app(11, "1.4.1", &[]),
            app(
                12,
                "Keys and roles",
                &[after("me/my-app", 11), after("me/my-app", 14)],
            ),
            app(14, "Faster lists", &[after("me/my-app", 12)]),
            app(20, "Itself", &[after("me/my-app", 20)]),
        ],
        &[],
    );
    let plan = run(&conn);
    assert_eq!(
        plan.warnings,
        [
            PlanWarning::Circle {
                milestones: vec![
                    known("my-app", 12, "Keys and roles"),
                    known("my-app", 14, "Faster lists"),
                ],
            },
            PlanWarning::Circle {
                milestones: vec![known("my-app", 20, "Itself")],
            },
        ]
    );
    assert_eq!(order(&plan, "my-app"), [11, 12, 14, 20]);
    // The lines inside the circle aren't followed.
    assert_eq!(
        planned(&plan, "my-app", 12).after,
        [known("my-app", 11, "1.4.1")]
    );
    assert!(planned(&plan, "my-app", 14).after.is_empty());
    assert_eq!(planned(&plan, "my-app", 14).state, PlanState::Ready);
    assert!(planned(&plan, "my-app", 20).after.is_empty());
    assert!(planned(&plan, "my-app", 20).order_given);
}

#[test]
fn a_finished_milestone_holds_nothing() {
    let conn = db();
    // 9 isn't open any more after a sync that worked.
    sync_app(
        &conn,
        &[
            app(12, "Keys and roles", &[after("me/my-app", 9)]),
            app(3, "Unordered", &[]),
        ],
        &[],
    );
    let plan = run(&conn);
    let keys = planned(&plan, "my-app", 12);
    assert!(keys.after.is_empty());
    assert!(keys.order_given);
    assert_eq!(keys.state, PlanState::Ready);
    assert_eq!(order(&plan, "my-app"), [12, 3]);
    assert!(plan.warnings.is_empty());

    // Also when the last sync failed: the stored data is that of the one that worked.
    store_failed(&conn, "r1", "HTTP 502", fresh());
    let plan = run(&conn);
    assert!(planned(&plan, "my-app", 12).after.is_empty());
    assert_eq!(repo(&plan, "my-app").error.as_deref(), Some("HTTP 502"));
}

#[test]
fn a_milestone_of_a_repo_not_registered_here_is_a_warning() {
    let conn = db();
    sync_app(
        &conn,
        &[app(14, "Faster lists", &[after("them/other", 3)])],
        &[],
    );
    let plan = run(&conn);
    assert_eq!(
        plan.warnings,
        [PlanWarning::NotRegistered {
            repo: "my-app".to_string(),
            number: 14,
            url: "https://github.com/them/other/milestone/3".to_string(),
        }]
    );
    let faster = planned(&plan, "my-app", 14);
    assert!(faster.after.is_empty());
    assert!(faster.order_given);
    assert_eq!(faster.state, PlanState::Ready);
}

#[test]
fn milestones_with_no_line_come_last_by_number() {
    let conn = db();
    sync_app(
        &conn,
        &[
            app(3, "Three", &[]),
            app(9, "Old ideas", &[]),
            app(11, "1.4.1", &[]),
            app(12, "Keys and roles", &[after("me/my-app", 11)]),
        ],
        &[],
    );
    let plan = run(&conn);
    assert_eq!(order(&plan, "my-app"), [11, 12, 3, 9]);
    let given: Vec<bool> = milestones(&plan, "my-app")
        .iter()
        .map(|m| m.order_given)
        .collect();
    assert_eq!(given, [true, true, false, false]);
}

#[test]
fn a_milestone_of_a_repo_never_synced_is_not_known_yet() {
    let conn = db();
    sync_app(
        &conn,
        &[app(1, "Uses pools", &[after("me/my-lib", 4)])],
        &[],
    );
    let plan = run(&conn);
    let unknown = MilestoneRef {
        repo: "my-lib".to_string(),
        number: 4,
        title: None,
    };
    let uses = planned(&plan, "my-app", 1);
    assert_eq!(uses.after, std::slice::from_ref(&unknown));
    assert_eq!(
        uses.state,
        PlanState::Waits {
            waits_for: vec![WaitsFor::Milestone(unknown)],
        }
    );
    assert_eq!(repo(&plan, "my-lib").milestones, None);
    assert!(plan.warnings.is_empty());
}

// The states.

fn tickets_count(closed: usize, total: usize) -> TicketCount {
    TicketCount { closed, total }
}

#[test]
fn a_milestone_with_a_queued_unfinished_ticket_is_running() {
    let conn = db();
    sync_app(
        &conn,
        &[app(11, "1.4.1", &[])],
        &[
            SeedTicket::new(52, 11, S::Open),
            SeedTicket::new(53, 11, S::Done),
        ],
    );
    test_setters::insert_item(&conn, "r1", "52");
    let m = run(&conn);
    let m = planned(&m, "my-app", 11);
    assert_eq!(m.state, PlanState::Running);
    assert_eq!(m.tickets, tickets_count(1, 2));
}

#[test]
fn a_finished_queue_item_is_not_running() {
    let conn = db();
    sync_app(
        &conn,
        &[app(11, "1.4.1", &[])],
        &[SeedTicket::new(52, 11, S::Open)],
    );
    let item = test_setters::insert_item(&conn, "r1", "52");
    test_setters::set_state(&conn, &item, QueueState::Merged, None).unwrap();
    assert_eq!(planned(&run(&conn), "my-app", 11).state, PlanState::Ready);
}

#[test]
fn a_milestone_whose_tickets_are_all_closed_is_done() {
    let conn = db();
    sync_app(
        &conn,
        &[app(11, "1.4.1", &[]), app(12, "Umbrellas only", &[])],
        &[
            SeedTicket::new(1, 11, S::Done),
            SeedTicket::new(2, 11, S::NotPlanned),
            // An umbrella isn't counted, also when it is open.
            SeedTicket::new(3, 11, S::Open).umbrella(),
            SeedTicket::new(4, 12, S::Done).umbrella(),
        ],
    );
    let plan = run(&conn);
    let done = planned(&plan, "my-app", 11);
    assert_eq!(done.state, PlanState::Done);
    assert_eq!(done.tickets, tickets_count(2, 2));
    // A milestone with only umbrellas has no tickets, so it isn't done.
    let umbrellas = planned(&plan, "my-app", 12);
    assert_eq!(umbrellas.state, PlanState::Ready);
    assert_eq!(umbrellas.tickets, tickets_count(0, 0));
}

#[test]
fn a_milestone_waits_for_the_ones_it_comes_after_then_its_tickets_blockers() {
    let conn = db();
    sync_app(
        &conn,
        &[
            app(12, "Keys and roles", &[]),
            app(14, "Faster lists", &[after("me/my-app", 12)]),
        ],
        &[
            SeedTicket::new(52, 14, S::Open)
                .blocked_by(SeedBlocker::new("me/my-lib", 18, S::Open))
                // Inside the milestone: it doesn't count.
                .blocked_by(SeedBlocker::new("me/my-app", 53, S::Open))
                // Closed or unknown: it doesn't count.
                .blocked_by(SeedBlocker::new("me/my-lib", 19, S::Done))
                .blocked_by(SeedBlocker::new("me/my-lib", 20, S::Unknown)),
            SeedTicket::new(53, 14, S::Open)
                // Of another milestone of the same repo: outside.
                .blocked_by(SeedBlocker::new("me/my-app", 60, S::Open))
                // Not of a registered repo.
                .blocked_by(SeedBlocker::new("them/other", 7, S::Open)),
            // The blockers of an umbrella or a closed ticket don't count.
            SeedTicket::new(54, 14, S::Open)
                .umbrella()
                .blocked_by(SeedBlocker::new("me/my-lib", 21, S::Open)),
            SeedTicket::new(55, 14, S::Done).blocked_by(SeedBlocker::new("me/my-lib", 22, S::Open)),
            SeedTicket::new(60, 12, S::Open),
        ],
    );
    let plan = run(&conn);
    let faster = planned(&plan, "my-app", 14);
    let ticket = |ticket: u64, blocker: &str, shown_as: &str| WaitsFor::Ticket {
        ticket,
        blocker: blocker.to_string(),
        shown_as: Some(shown_as.to_string()),
    };
    assert_eq!(
        faster.state,
        PlanState::Waits {
            waits_for: vec![
                WaitsFor::Milestone(known("my-app", 12, "Keys and roles")),
                ticket(52, "me/my-lib#18", "my-lib#18"),
                ticket(53, "me/my-app#60", "my-app#60"),
                ticket(53, "them/other#7", "them/other#7"),
            ],
        }
    );
    assert_eq!(faster.tickets, tickets_count(1, 3));
    assert_eq!(planned(&plan, "my-app", 12).state, PlanState::Ready);
}

#[test]
fn a_milestone_with_nothing_to_wait_for_is_ready() {
    let conn = db();
    sync_app(
        &conn,
        &[app(4, "Pool types", &[])],
        &[
            SeedTicket::new(1, 4, S::Open),
            SeedTicket::new(2, 4, S::Done),
        ],
    );
    let plan = run(&conn);
    let m = planned(&plan, "my-app", 4);
    assert_eq!(m.state, PlanState::Ready);
    assert_eq!(m.tickets, tickets_count(1, 2));
}

#[test]
fn running_wins_over_done_and_waits_and_done_wins_over_waits() {
    let conn = db();
    sync_app(
        &conn,
        &[
            app(1, "First", &[]),
            // Running and waits.
            app(2, "Running", &[after("me/my-app", 1)]),
            // Running and done.
            app(3, "Running done", &[]),
            // Done and waits.
            app(4, "Done", &[after("me/my-app", 1)]),
        ],
        &[
            SeedTicket::new(10, 1, S::Open),
            SeedTicket::new(20, 2, S::Open).blocked_by(SeedBlocker::new("me/my-lib", 18, S::Open)),
            SeedTicket::new(30, 3, S::Done),
            SeedTicket::new(40, 4, S::Done),
        ],
    );
    test_setters::insert_item(&conn, "r1", "20");
    test_setters::insert_item(&conn, "r1", "30");
    let plan = run(&conn);
    assert_eq!(planned(&plan, "my-app", 2).state, PlanState::Running);
    assert_eq!(planned(&plan, "my-app", 3).state, PlanState::Running);
    assert_eq!(planned(&plan, "my-app", 4).state, PlanState::Done);
}

// The JSON.

#[test]
fn the_json_has_the_shapes_of_the_ticket() {
    assert_eq!(value(&PlanState::Running), json!({"kind": "running"}));
    assert_eq!(value(&PlanState::Done), json!({"kind": "done"}));
    assert_eq!(value(&PlanState::Ready), json!({"kind": "ready"}));
    assert_eq!(
        value(&PlanState::Waits {
            waits_for: vec![
                WaitsFor::Milestone(known("my-app", 12, "Keys and roles")),
                WaitsFor::Ticket {
                    ticket: 52,
                    blocker: "me/my-lib#18".to_string(),
                    shown_as: Some("my-lib#18".to_string()),
                },
            ],
        }),
        json!({"kind": "waits", "waits_for": [
            {"kind": "milestone", "repo": "my-app", "number": 12, "title": "Keys and roles"},
            {"kind": "ticket", "ticket": 52, "blocker": "me/my-lib#18"},
        ]})
    );
    assert_eq!(
        value(&PlanWarning::NotAnAddress {
            repo: "my-app".to_string(),
            number: 9,
            text: "1.5.0".to_string(),
        }),
        json!({"kind": "not_an_address", "repo": "my-app", "number": 9, "text": "1.5.0"})
    );
    assert_eq!(
        value(&PlanWarning::Circle {
            milestones: vec![
                known("my-app", 12, "Keys and roles"),
                known("my-app", 14, "Faster lists"),
            ],
        }),
        json!({"kind": "circle", "milestones": [
            {"repo": "my-app", "number": 12, "title": "Keys and roles"},
            {"repo": "my-app", "number": 14, "title": "Faster lists"},
        ]})
    );
    assert_eq!(
        value(&PlanWarning::NotRegistered {
            repo: "my-app".to_string(),
            number: 14,
            url: "https://github.com/them/other/milestone/3".to_string(),
        }),
        json!({"kind": "not_registered", "repo": "my-app", "number": 14,
               "url": "https://github.com/them/other/milestone/3"})
    );

    let conn = db();
    sync_app(
        &conn,
        &[app(11, "1.4.1", &[])],
        &[SeedTicket::new(1, 11, S::Open)],
    );
    let plan = serde_json::to_value(run(&conn)).unwrap();
    assert_eq!(
        plan,
        json!({
            "repos": [
                {
                    "repo": "my-app",
                    "synced_at": fresh().to_rfc3339(),
                    "error": null,
                    "sync_requested": false,
                    "milestones": [
                        {"number": 11, "title": "1.4.1",
                         "url": "https://github.com/me/my-app/milestone/11",
                         "order_given": false, "after": [],
                         "tickets": {"closed": 0, "total": 1},
                         "state": {"kind": "ready"}},
                    ],
                },
                {"repo": "my-lib", "synced_at": null, "error": null, "sync_requested": true,
                 "milestones": null},
            ],
            "warnings": [],
        })
    );
}

fn value(v: &impl Serialize) -> serde_json::Value {
    serde_json::to_value(v).unwrap()
}

// The sync requests.

#[test]
fn stale_data_requests_a_sync_and_fresh_data_does_not() {
    let conn = db();
    store_synced(
        &conn,
        "r1",
        "me/my-app",
        &[],
        &[],
        now() - TimeDelta::minutes(12),
    );
    sync_lib(&conn, &[], &[]);
    let plan = run(&conn);
    assert!(repo(&plan, "my-app").sync_requested);
    assert!(!repo(&plan, "my-lib").sync_requested);
    assert_eq!(repo(&plan, "my-app").milestones, Some(vec![]));
    let requested = repos_to_sync(&conn, SyncReason::Requested, now()).unwrap();
    assert_eq!(requested, ["r1"]);
}

#[test]
fn a_failed_sync_request_is_a_warning_and_not_a_promise() {
    let conn = db();
    store_synced(
        &conn,
        "r1",
        "me/my-app",
        &[],
        &[],
        now() - TimeDelta::minutes(12),
    );
    for event in ["INSERT", "UPDATE"] {
        conn.execute_batch(&format!(
            "CREATE TRIGGER refuse_{event} BEFORE {event} ON milestone_syncs \
             BEGIN SELECT RAISE(ABORT, 'no requests'); END;"
        ))
        .unwrap();
    }
    let plan = run(&conn);
    assert!(!repo(&plan, "my-app").sync_requested);
    let warnings: Vec<_> = plan
        .warnings
        .iter()
        .filter_map(|w| match w {
            PlanWarning::SyncRequestFailed { repo, error } => Some((repo.as_str(), error)),
            _ => None,
        })
        .collect();
    assert_eq!(warnings.len(), 2, "{:?}", plan.warnings);
    assert!(warnings.iter().all(|(_, e)| e.contains("no requests")));
    assert_eq!(
        warnings.iter().map(|(r, _)| *r).collect::<Vec<_>>(),
        ["my-app", "my-lib"]
    );
    // Only the repos shown carry their warnings.
    let only = run_for(&conn, &["my-lib"]).unwrap();
    assert!(only.warnings.iter().all(|w| matches!(
        w,
        PlanWarning::SyncRequestFailed { repo, .. } if repo == "my-lib"
    )));
}

#[test]
fn a_repo_never_synced_gets_a_sync_request() {
    let conn = db();
    let plan = run(&conn);
    for slug in ["my-app", "my-lib"] {
        assert!(repo(&plan, slug).sync_requested, "{slug}");
        assert_eq!(repo(&plan, slug).milestones, None, "{slug}");
    }
    let requested = repos_to_sync(&conn, SyncReason::Requested, now()).unwrap();
    assert_eq!(requested, ["r1", "r2"]);
}

#[test]
fn only_the_repos_asked_for_are_shown_and_synced() {
    let conn = db();
    let plan = run_for(&conn, &["my-lib", "my-lib"]).unwrap();
    let shown: Vec<&str> = plan.repos.iter().map(|r| r.repo.as_str()).collect();
    assert_eq!(shown, ["my-lib"]);
    let requested = repos_to_sync(&conn, SyncReason::Requested, now()).unwrap();
    assert_eq!(requested, ["r2"]);
}

#[test]
fn the_warnings_of_repos_not_shown_are_left_out() {
    let conn = db();
    sync_app(&conn, &[app(9, "Old ideas", &["After: 1.5.0".into()])], &[]);
    sync_lib(&conn, &[], &[]);
    assert!(run_for(&conn, &["my-lib"]).unwrap().warnings.is_empty());
    assert_eq!(run_for(&conn, &["my-app"]).unwrap().warnings.len(), 1);
}

#[test]
fn an_unknown_repo_is_refused() {
    let conn = db();
    let err = run_for(&conn, &["nope"]).unwrap_err();
    assert!(
        matches!(&err, ConductorError::RepoNotFound { slug } if slug == "nope"),
        "{err}"
    );
}

#[test]
fn a_repo_whose_tickets_do_not_come_from_github_is_not_shown() {
    let conn = db();
    crate::issue_source::IssueSourceManager::new(&conn)
        .add(
            "r2",
            "jira",
            r#"{"jql": "project = X", "url": "https://x.example"}"#,
            "my-lib",
        )
        .unwrap();
    let plan = run(&conn);
    let shown: Vec<&str> = plan.repos.iter().map(|r| r.repo.as_str()).collect();
    assert_eq!(shown, ["my-app"]);
    // A line to it can't be read.
    sync_app(&conn, &[app(1, "Uses it", &[after("me/my-lib", 2)])], &[]);
    let plan = run(&conn);
    assert!(matches!(
        plan.warnings[..],
        [PlanWarning::NotRegistered { number: 1, .. }]
    ));
}
