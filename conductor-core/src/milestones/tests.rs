//! The milestone sync with scripted answers of GitHub, in place of `gh`.

use std::collections::VecDeque;

use serde_json::json;

use super::*;
use crate::test_helpers::{create_test_conn, make_ticket};
use crate::tickets::TicketSyncer;

/// Answers the queries in order, and keeps them.
#[derive(Default)]
struct GitHub {
    answers: VecDeque<Result<Value>>,
    queries: Vec<String>,
}

impl GitHub {
    fn new(answers: impl IntoIterator<Item = Value>) -> Self {
        GitHub {
            answers: answers.into_iter().map(Ok).collect(),
            queries: Vec::new(),
        }
    }

    fn sync(&mut self, conn: &Connection, repo_id: &str, now: DateTime<Utc>) -> bool {
        let changed = sync_repo_with(conn, repo_id, now, &mut |_, query| {
            self.queries.push(query.to_string());
            self.answers.pop_front().expect("no more queries")
        })
        .unwrap();
        assert!(self.answers.is_empty(), "left: {:?}", self.answers);
        changed
    }
}

/// A sync that asks once and fails with `message`.
fn failing_sync(conn: &Connection, now: DateTime<Utc>, message: &str) -> bool {
    let mut github = GitHub::default();
    let error = ConductorError::TicketSync(message.to_string());
    github.answers.push_back(Err(error));
    github.sync(conn, "r1", now)
}

fn at(minute: u32, second: u32) -> DateTime<Utc> {
    let time = format!("2026-12-24T12:{minute:02}:{second:02}Z");
    time.parse().unwrap()
}

/// Repos `r1` (`o/alpha`) and `r2` (`o/beta`), with their GitHub name as the slug.
fn db() -> Connection {
    let conn = create_test_conn();
    add_repo(&conn, "r1", "alpha", "https://github.com/o/alpha.git");
    add_repo(&conn, "r2", "beta", "git@github.com:o/beta.git");
    conn
}

fn add_repo(conn: &Connection, id: &str, slug: &str, remote: &str) {
    crate::test_helpers::insert_test_repo(conn, id, slug, &format!("/tmp/{slug}"));
    crate::repo::set_remote_url(conn, id, remote).unwrap();
}

fn connection(nodes: Vec<Value>, next: Option<&str>) -> Value {
    json!({
        "totalCount": nodes.len(),
        "pageInfo": {"hasNextPage": next.is_some(), "endCursor": next},
        "nodes": nodes,
    })
}

fn issue(number: u64, body: &str) -> Value {
    json!({
        "number": number, "title": format!("Issue {number}"), "body": body,
        "url": format!("https://github.com/o/alpha/issues/{number}"),
        "state": "OPEN", "stateReason": null,
        "labels": {"nodes": []},
        "blockedBy": connection(vec![], None),
    })
}

fn blocked_by(mut issue: Value, blockers: Value) -> Value {
    issue["blockedBy"] = blockers;
    issue
}

fn blocker(repo: &str, number: u64) -> Value {
    json!({
        "number": number, "title": format!("{repo} {number}"),
        "state": "CLOSED", "stateReason": "COMPLETED", "milestone": null,
        "repository": {"nameWithOwner": repo},
    })
}

fn milestone(number: u64, issues: Value) -> Value {
    json!({
        "number": number, "title": format!("{number}.0"), "description": null,
        "url": format!("https://github.com/o/alpha/milestone/{number}"), "issues": issues,
    })
}

/// The answer to one query: the fields of the repository `name` in order.
fn answer(name: &str, fields: Vec<Value>) -> Value {
    let mut repo = json!({"nameWithOwner": name});
    for (i, field) in fields.into_iter().enumerate() {
        repo[format!("p{i}")] = field;
    }
    json!({"data": {"repository": repo}})
}

/// The answer to a first query that has everything: one milestone with `issues`.
fn one_milestone(name: &str, issues: Vec<Value>) -> Value {
    let milestones = vec![milestone(1, connection(issues, None))];
    answer(name, vec![connection(milestones, None)])
}

fn repo_of(conn: &Connection, slug: &str) -> RepoMilestones {
    let repos = list_milestones(conn).unwrap().repos;
    repos.into_iter().find(|r| r.repo == slug).unwrap()
}

/// The tickets of alpha's only milestone.
fn tickets(conn: &Connection) -> Vec<MilestoneTicket> {
    let mut milestones = repo_of(conn, "alpha").milestones;
    assert_eq!(milestones.len(), 1);
    milestones.remove(0).tickets
}

fn references(ticket: &MilestoneTicket) -> Vec<&str> {
    let blockers = ticket.blockers.iter();
    blockers.map(|b| b.reference.as_str()).collect()
}

fn sync_ticket(conn: &Connection, repo_id: &str, number: &str, body: &str) {
    let mut ticket = make_ticket(number, "synced");
    ticket.body = body.to_string();
    TicketSyncer::new(conn)
        .upsert_tickets(repo_id, &[ticket])
        .unwrap();
}

#[test]
fn every_page_of_milestones_issues_and_blockers_is_read() {
    let conn = db();
    let numbers = |from: u64, to: u64| (from..=to).map(|n| issue(n, "")).collect::<Vec<_>>();
    let blockers = |from: u64, to: u64, next: Option<&str>| {
        let nodes = (from..=to).map(|n| blocker("o/alpha", n)).collect();
        let mut page = connection(nodes, next);
        page["totalCount"] = json!(120);
        page
    };
    // Milestone 1 has 250 issues on three pages, and its first issue 120 blockers on three.
    let mut first = numbers(1, 100);
    first[0] = blocked_by(issue(1, ""), blockers(1001, 1050, Some("b1")));
    let mut github = GitHub::new([
        answer(
            "o/alpha",
            vec![connection(
                vec![milestone(1, connection(first, Some("i1")))],
                Some("m1"),
            )],
        ),
        answer(
            "o/alpha",
            vec![
                json!({"blockedBy": blockers(1051, 1100, Some("b2"))}),
                json!({"issues": connection(numbers(101, 200), Some("i2"))}),
                connection(
                    vec![milestone(2, connection(numbers(300, 301), None))],
                    None,
                ),
            ],
        ),
        answer(
            "o/alpha",
            vec![
                json!({"blockedBy": blockers(1101, 1120, None)}),
                json!({"issues": connection(numbers(201, 250), None)}),
            ],
        ),
    ]);

    assert!(github.sync(&conn, "r1", at(0, 0)));

    let alpha = repo_of(&conn, "alpha");
    assert_eq!(alpha.error, None);
    let numbers_of = |m: &OpenMilestone| m.tickets.iter().map(|t| t.number).collect::<Vec<_>>();
    assert_eq!(alpha.milestones.len(), 2);
    assert_eq!(
        numbers_of(&alpha.milestones[0]),
        (1..=250).collect::<Vec<_>>()
    );
    assert_eq!(numbers_of(&alpha.milestones[1]), [300, 301]);
    let blockers = &alpha.milestones[0].tickets[0].blockers;
    let found: Vec<_> = blockers.iter().filter_map(|b| b.number).collect();
    assert_eq!(found, (1001..=1120).collect::<Vec<_>>());

    let [first, second, third] = &github.queries[..] else {
        panic!("{:?}", github.queries);
    };
    assert!(first.contains("p0: milestones(states: OPEN, first:10, orderBy:"));
    assert!(second.contains("p0: issue(number:1) { blockedBy(first:50, after:\"b1\")"));
    assert!(second.contains("p1: milestone(number:1) { issues(first:100, after:\"i1\","));
    assert!(second.contains("p2: milestones(states: OPEN, first:10, after:\"m1\","));
    assert!(third.contains("after:\"b2\"") && third.contains("after:\"i2\""));
}

#[test]
fn one_query_takes_a_limited_number_of_pages() {
    let conn = db();
    let long = |n: u64| milestone(n, connection(vec![issue(n, "")], Some("next")));
    let rest = |from: u64, to: u64| {
        let page = |n| json!({"issues": connection(vec![issue(n + 100, "")], None)});
        answer("o/alpha", (from..=to).map(page).collect())
    };
    let mut github = GitHub::new([
        answer(
            "o/alpha",
            vec![connection((1..=25).map(long).collect(), None)],
        ),
        rest(1, 20),
        rest(21, 25),
    ]);

    github.sync(&conn, "r1", at(0, 0));

    let milestones = repo_of(&conn, "alpha").milestones;
    assert_eq!(milestones.len(), 25);
    assert!(milestones.iter().all(|m| m.tickets.len() == 2));
}

#[test]
fn an_incomplete_answer_fails_the_sync_and_keeps_what_is_stored() {
    let conn = db();
    let whole = one_milestone("o/alpha", vec![issue(1, "")]);
    assert!(GitHub::new([whole.clone()]).sync(&conn, "r1", at(0, 0)));
    let before = repo_of(&conn, "alpha");

    for (minute, gap) in [
        "",
        "/p0",
        "/p0/pageInfo",
        "/p0/nodes/0",
        "/p0/nodes/0/issues",
        "/p0/nodes/0/issues/nodes/0",
        "/p0/nodes/0/issues/nodes/0/blockedBy",
        "/p0/nodes/0/issues/nodes/0/state",
        "/p0/nodes/0/issues/nodes/0/labels",
    ]
    .into_iter()
    .enumerate()
    {
        let mut partial = whole.clone();
        let at_gap = partial.pointer_mut(&format!("/data/repository{gap}"));
        *at_gap.unwrap() = Value::Null;
        partial["errors"] = json!([{"message": format!("timeout {minute}")}]);
        let now = at(minute as u32 + 1, 0);
        assert!(GitHub::new([partial]).sync(&conn, "r1", now), "{gap}");

        let after = repo_of(&conn, "alpha");
        let error = after.error.as_deref().unwrap();
        assert!(error.starts_with(&format!("timeout {minute}: ")), "{error}");
        assert_eq!(after.milestones, before.milestones, "{gap}");
        assert_eq!(after.synced_at, before.synced_at, "{gap}");
    }
    assert_eq!(repo_of(&conn, "beta").error, None);
}

#[test]
fn a_failed_lookup_of_a_named_issue_fails_the_sync() {
    let conn = db();
    let mut github = GitHub::new([one_milestone("o/alpha", vec![issue(1, "Blocked by x/y#2")])]);
    let error = ConductorError::TicketSync("HTTP 502\nmore".into());
    github.answers.push_back(Err(error));
    assert!(github.sync(&conn, "r1", at(0, 0)));
    let alpha = repo_of(&conn, "alpha");
    assert_eq!(alpha.error.as_deref(), Some("HTTP 502"));
    assert_eq!((alpha.synced_at, alpha.milestones), (None, vec![]));
}

#[test]
fn blockers_that_cant_be_read_are_listed_with_what_is_known() {
    let conn = db();
    let null_node = connection(vec![blocker("x/y", 1), Value::Null], None);
    let mut short = connection(vec![], None);
    short["totalCount"] = json!(1);
    let body = "Depends on x/private#7, #8 and #99999999999. Blocked by part 2.";
    let mut github = GitHub::new([
        one_milestone(
            "o/alpha",
            vec![
                blocked_by(issue(1, ""), null_node),
                blocked_by(issue(2, ""), short),
                issue(3, body),
            ],
        ),
        json!({
            "data": {
                "r0": {"nameWithOwner": "o/alpha", "issue": null},
                "r1": null,
            },
            "errors": [
                {"type": "FORBIDDEN", "path": ["r0", "issue"], "message": "SSO needed"},
                {"type": "NOT_FOUND", "path": ["r1"], "message": "no repo"},
            ],
        }),
    ]);
    github.sync(&conn, "r1", at(0, 0));

    let tickets = tickets(&conn);
    assert_eq!(references(&tickets[0]), ["x/y#1", "unreadable link"]);
    assert_eq!(references(&tickets[1]), ["unreadable link"]);
    let link = &tickets[1].blockers[0];
    assert_eq!((&link.repo, link.number), (&None, None));
    assert_eq!(link.state, MilestoneIssueState::Unknown);
    assert!(link.error.is_some());

    let named = &tickets[2].blockers;
    let known: Vec<_> = named
        .iter()
        .map(|b| (b.repo.as_deref(), b.number, b.reference.as_str()))
        .collect();
    assert_eq!(
        known,
        [
            (Some("x/private"), Some(7), "x/private#7"),
            (Some("alpha"), Some(8), "o/alpha#8"),
            (Some("alpha"), Some(99999999999), "o/alpha#99999999999"),
            (None, None, "part 2"),
        ]
    );
    assert!(named
        .iter()
        .all(|b| b.state == MilestoneIssueState::Unknown));
    assert_eq!(named[1].error.as_deref(), Some("SSO needed"));
    assert!(named.iter().all(|b| b.error.is_some()), "{named:?}");
    assert!(!github.queries[1].contains("99999999999"));
}

#[test]
fn a_number_no_database_holds_keeps_its_reference() {
    let conn = db();
    let body = "Blocked by #18446744073709551615";
    GitHub::new([one_milestone("o/alpha", vec![issue(1, body)])]).sync(&conn, "r1", at(0, 0));
    let blocker = &tickets(&conn)[0].blockers[0];
    assert_eq!(blocker.reference, "o/alpha#18446744073709551615");
    assert_eq!(blocker.number, None);
}

#[test]
fn a_part_is_found_among_the_milestones_and_then_the_synced_tickets() {
    let conn = db();
    sync_ticket(&conn, "r1", "40", "Part 1/3 of #10");
    // The issue of the open milestone wins over this one.
    sync_ticket(&conn, "r1", "41", "Part 2/3 of #10");
    let mut github = GitHub::new([
        one_milestone(
            "o/alpha",
            vec![
                issue(12, "Part 2/3 of #10. Depends on part 1."),
                issue(13, "Part 3/3 of o/alpha#10. Depends on parts 1-2."),
            ],
        ),
        json!({"data": {"r0": {
            "nameWithOwner": "o/alpha",
            "issue": {"state": "CLOSED", "stateReason": "COMPLETED", "title": "Forty",
                "milestone": {"title": "0.9"}},
        }}}),
    ]);
    github.sync(&conn, "r1", at(0, 0));

    let tickets = tickets(&conn);
    assert_eq!(references(&tickets[0]), ["o/alpha#40"]);
    let forty = &tickets[0].blockers[0];
    assert_eq!(forty.repo.as_deref(), Some("alpha"));
    assert_eq!(forty.title.as_deref(), Some("Forty"));
    assert_eq!(forty.state, MilestoneIssueState::Done);
    assert_eq!(forty.milestone.as_deref(), Some("0.9"));
    // `o/alpha#10` in full is the same umbrella.
    assert_eq!(references(&tickets[1]), ["o/alpha#40", "o/alpha#12"]);
    let twelve = &tickets[1].blockers[1];
    assert_eq!(twelve.milestone.as_deref(), Some("1.0"));
    assert_eq!(twelve.state, MilestoneIssueState::Open);
}

#[test]
fn githubs_list_wins_over_the_body_and_a_ticket_never_blocks_itself() {
    let conn = db();
    let list = connection(vec![blocker("X/Y", 5), blocker("o/alpha", 1)], None);
    let ticket = blocked_by(issue(1, "Blocked by x/y#5, #1 and #2"), list);
    let mut github = GitHub::new([one_milestone("o/alpha", vec![ticket, issue(2, "")])]);
    github.sync(&conn, "r1", at(0, 0));

    let tickets = tickets(&conn);
    assert_eq!(references(&tickets[0]), ["x/y#5", "o/alpha#2"]);
    let first = &tickets[0].blockers[0];
    assert_eq!(first.repo.as_deref(), Some("X/Y"), "as GitHub writes it");
    assert_eq!(first.state, MilestoneIssueState::Done);
    assert_eq!(github.queries.len(), 1, "nothing to look up");
}

/// GitHub answers under the new name of a renamed repo, while conductor and some bodies still have
/// the old one.
#[test]
fn a_renamed_repo_is_still_the_same_one() {
    let conn = db();
    let list = connection(vec![blocker("new/name", 2)], None);
    let mut github = GitHub::new([
        one_milestone(
            "new/name",
            vec![
                blocked_by(issue(1, "Blocked by o/alpha#2 and o/alpha#1"), list),
                issue(2, ""),
                issue(3, "Part 1/1 of o/alpha#2"),
            ],
        ),
        json!({"data": {
            "r0": {"nameWithOwner": "new/name", "issue": {"state": "OPEN", "title": "1"}},
            "r1": {"nameWithOwner": "new/name", "issue": {"state": "OPEN", "title": "2"}},
        }}),
    ]);
    github.sync(&conn, "r1", at(0, 0));

    let found = tickets(&conn);
    assert_eq!(references(&found[0]), ["new/name#2"]);
    assert_eq!(found[0].blockers[0].repo.as_deref(), Some("alpha"));
    assert!(found[1].umbrella);

    // Beta names it by the new name, which only the sync knows.
    let list = connection(vec![blocker("new/name", 2)], None);
    let ticket = blocked_by(issue(1, ""), list);
    GitHub::new([one_milestone("o/beta", vec![ticket])]).sync(&conn, "r2", at(0, 0));
    let beta = repo_of(&conn, "beta");
    let blocker = &beta.milestones[0].tickets[0].blockers[0];
    assert_eq!(blocker.repo.as_deref(), Some("alpha"));
}

#[test]
fn a_blocker_gets_the_slug_once_its_repo_is_registered() {
    let conn = db();
    let ticket = blocked_by(issue(1, ""), connection(vec![blocker("X/Y", 5)], None));
    GitHub::new([one_milestone("o/alpha", vec![ticket])]).sync(&conn, "r1", at(0, 0));
    let repo = || tickets(&conn)[0].blockers[0].repo.clone().unwrap();
    assert_eq!(repo(), "X/Y");
    add_repo(&conn, "r3", "gamma", "https://github.com/x/y");
    assert_eq!(repo(), "gamma");
}

#[test]
fn an_umbrella_is_found_in_either_order_of_the_repos() {
    for order in [["r1", "r2"], ["r2", "r1"]] {
        let conn = db();
        for id in order {
            let answer = match id {
                "r1" => one_milestone("o/alpha", vec![issue(1, ""), issue(2, "")]),
                _ => one_milestone("o/beta", vec![issue(7, "Part 1/2 of o/alpha#1")]),
            };
            GitHub::new([answer]).sync(&conn, id, at(0, 0));
        }
        let umbrellas: Vec<bool> = tickets(&conn).iter().map(|t| t.umbrella).collect();
        assert_eq!(umbrellas, [true, false], "{order:?}");
    }
}

#[test]
fn an_umbrella_is_named_by_a_synced_ticket_or_a_label_but_not_by_itself() {
    let conn = db();
    sync_ticket(&conn, "r2", "9", "Part 1/2 of o/alpha#1");
    let mut labelled = issue(2, "");
    labelled["labels"] = json!({"nodes": [{"name": "Umbrella", "color": "ededed"}]});
    let itself = issue(3, "Part 1/2 of #3");
    let answer = one_milestone("o/alpha", vec![issue(1, ""), labelled, itself]);
    GitHub::new([answer]).sync(&conn, "r1", at(0, 0));
    let umbrellas: Vec<bool> = tickets(&conn).iter().map(|t| t.umbrella).collect();
    assert_eq!(umbrellas, [true, true, false]);
}

#[test]
fn a_sync_reports_a_change_only_when_something_changed() {
    let conn = db();
    let same = |title: &str| {
        let mut ticket = issue(1, "");
        ticket["title"] = json!(title);
        GitHub::new([one_milestone("o/alpha", vec![ticket])])
    };
    let empty = || GitHub::new([answer("o/beta", vec![connection(vec![], None)])]);
    assert!(same("a").sync(&conn, "r1", at(0, 0)));
    assert!(!same("a").sync(&conn, "r1", at(1, 0)));
    let synced = repo_of(&conn, "alpha").synced_at.unwrap();
    assert_eq!(synced.parse::<DateTime<Utc>>().unwrap(), at(1, 0));
    assert!(same("b").sync(&conn, "r1", at(2, 0)));
    // The first sync that works tells a client that the repo has none.
    assert!(empty().sync(&conn, "r2", at(2, 0)));
    assert!(!empty().sync(&conn, "r2", at(3, 0)));

    assert!(failing_sync(&conn, at(3, 0), "HTTP 502"));
    assert!(!failing_sync(&conn, at(4, 0), "HTTP 502"));
    assert!(failing_sync(&conn, at(5, 0), "HTTP 503"));
    assert!(same("b").sync(&conn, "r1", at(6, 0)), "the error went");
    assert_eq!(repo_of(&conn, "alpha").error, None);
}

#[test]
fn a_repo_is_due_after_five_minutes_and_a_minute_after_a_failure() {
    let conn = db();
    let due = |reason, now| repos_to_sync(&conn, reason, now).unwrap();
    let stale = |now| due(SyncReason::Stale, now).contains(&"r1".to_string());
    let answer = || GitHub::new([one_milestone("o/alpha", vec![])]);

    assert_eq!(due(SyncReason::Stale, at(0, 0)), ["r1", "r2"]);
    answer().sync(&conn, "r1", at(0, 0));
    assert!(!stale(at(4, 59)));
    assert!(stale(at(5, 0)));
    failing_sync(&conn, at(5, 0), "HTTP 502");
    assert!(!stale(at(5, 59)));
    assert!(stale(at(6, 0)));

    let requested = |now| due(SyncReason::Requested, now);
    assert_eq!(requested(at(6, 0)), Vec::<String>::new());
    store::request(&conn, "r1", at(6, 30)).unwrap();
    assert_eq!(requested(at(6, 30)), ["r1"]);
    // A sync that started before the request doesn't answer it.
    answer().sync(&conn, "r1", at(6, 20));
    assert_eq!(requested(at(6, 31)), ["r1"]);
    answer().sync(&conn, "r1", at(6, 32));
    assert_eq!(requested(at(6, 33)), Vec::<String>::new());
}

#[test]
fn only_repos_with_tickets_from_github_are_listed_and_synced() {
    let conn = db();
    add_repo(&conn, "r3", "elsewhere", "https://gitlab.com/o/z.git");
    let sources = IssueSourceManager::new(&conn);
    let jira = r#"{"jql": "project = X", "url": "https://x.example"}"#;
    sources.add("r2", "jira", jira, "beta").unwrap();
    add_repo(&conn, "r4", "broken", "https://github.com/o/broken.git");
    sources.add("r4", "github", "{}", "broken").unwrap();
    add_repo(&conn, "r5", "fork", "https://github.com/me/alpha.git");
    let upstream = r#"{"owner": "up", "repo": "stream"}"#;
    sources.add("r5", "github", upstream, "fork").unwrap();

    let repos = list_milestones(&conn).unwrap().repos;
    let slugs: Vec<_> = repos.iter().map(|r| r.repo.as_str()).collect();
    assert_eq!(slugs, ["alpha", "broken", "fork"]);
    let mut due = repos_to_sync(&conn, SyncReason::Stale, at(0, 0)).unwrap();
    due.sort();
    assert_eq!(due, ["r1", "r4", "r5"]);

    // A broken source is the repo's error, without a query.
    assert!(GitHub::default().sync(&conn, "r4", at(0, 0)));
    let error = repo_of(&conn, "broken").error.unwrap();
    assert!(error.contains("invalid github config"), "{error}");
    assert!(!GitHub::default().sync(&conn, "r2", at(0, 0)));
    let mut github = GitHub::new([one_milestone("up/stream", vec![])]);
    github.sync(&conn, "r5", at(0, 0));
    assert!(github.queries[0].contains("owner:\"up\", name:\"stream\""));
}

#[test]
fn a_full_ticket_sync_asks_only_for_the_repos_with_tickets_from_github() {
    let conn = db();
    let sources = IssueSourceManager::new(&conn);
    let jira = r#"{"jql": "project = X", "url": "https://x.example"}"#;
    sources.add("r2", "jira", jira, "beta").unwrap();
    add_repo(&conn, "r3", "elsewhere", "https://gitlab.com/o/z.git");
    add_repo(&conn, "r5", "fork", "https://github.com/me/alpha.git");
    let upstream = r#"{"owner": "up", "repo": "stream"}"#;
    sources.add("r5", "github", upstream, "fork").unwrap();

    // r1: no sources and a GitHub remote. r5: a GitHub source.
    assert!(request_sync_if_github(&conn, "r1").unwrap());
    assert!(request_sync_if_github(&conn, "r5").unwrap());
    // r2: only a Jira source. r3: no sources and a remote that isn't on GitHub.
    assert!(!request_sync_if_github(&conn, "r2").unwrap());
    assert!(!request_sync_if_github(&conn, "r3").unwrap());
    assert!(!request_sync_if_github(&conn, "missing").unwrap());

    let mut due = repos_to_sync(&conn, SyncReason::Requested, Utc::now()).unwrap();
    due.sort();
    assert_eq!(due, ["r1", "r5"]);
}

#[test]
fn a_ticket_is_read_with_its_body_and_conductors_id() {
    let conn = db();
    sync_ticket(&conn, "r1", "1", "old text");
    let answer = one_milestone("o/alpha", vec![issue(1, "Blocked by #2"), issue(2, "")]);
    GitHub::new([answer]).sync(&conn, "r1", at(0, 0));
    let id = TicketSyncer::new(&conn)
        .get_by_source_id("r1", "1")
        .unwrap()
        .id;

    let detail = milestone_ticket(&conn, "alpha", 1).unwrap();
    assert_eq!(detail.repo, "alpha");
    assert_eq!(detail.milestone, "1.0");
    assert_eq!(detail.body, "Blocked by #2");
    assert_eq!(detail.ticket, tickets(&conn)[0]);
    assert_eq!(detail.ticket.ticket_id, Some(id));
    assert_eq!(tickets(&conn)[1].ticket_id, None);

    let missing = milestone_ticket(&conn, "alpha", 3).unwrap_err();
    assert!(matches!(missing, ConductorError::TicketNotFound { .. }));
    let missing = milestone_ticket(&conn, "nope", 1).unwrap_err();
    assert!(matches!(missing, ConductorError::RepoNotFound { .. }));
}

#[test]
fn only_the_bodies_that_are_asked_for_are_read() {
    let conn = db();
    let answer = one_milestone("o/alpha", vec![issue(1, "one"), issue(2, "two")]);
    GitHub::new([answer]).sync(&conn, "r1", at(0, 0));
    let bodies = |which| {
        let read = store::contents(&conn, "r1", which).unwrap();
        read.tickets.into_iter().map(|t| t.body).collect::<Vec<_>>()
    };
    assert_eq!(bodies(Some(store::Bodies::All)), ["one", "two"]);
    assert_eq!(bodies(Some(store::Bodies::Of(2))), ["", "two"]);
    assert_eq!(bodies(None), ["", ""]);
}

/// Rows of the milestone tables for `repo`, as a sync stores them, with `tickets` numbered from
/// `first`: each in milestone 1 or 2, with two labels, a blocker in another repo and one with an
/// error, and every third one a part of the umbrella `o/beta#1`.
fn store_rows(conn: &Connection, repo: &str, first: u64, tickets: u64) {
    for number in [1u64, 2] {
        conn.execute(
            "INSERT INTO milestones (repo_id, number, title, description, url) \
             VALUES (?1, ?2, ?3, 'About it', ?4)",
            rusqlite::params![
                repo,
                number,
                format!("1.{number}.0"),
                format!("https://github.com/{repo}/milestone/{number}")
            ],
        )
        .unwrap();
    }
    for number in first..first + tickets {
        let labels = r#"[{"name":"bug","color":"d73a4a"},{"name":"umbrella","color":null}]"#;
        let part_of = (number % 3 == 0).then_some("o/beta#1");
        conn.execute(
            "INSERT INTO milestone_tickets (repo_id, number, milestone_number, title, body, url, \
             state, labels, umbrella, part_of) \
             VALUES (?1, ?2, ?3, ?4, 'The body', ?5, ?6, ?7, ?8, ?9)",
            rusqlite::params![
                repo,
                number,
                1 + number % 2,
                format!("Ticket {number}"),
                format!("https://github.com/{repo}/issues/{number}"),
                ["open", "done", "not_planned"][(number % 3) as usize],
                labels,
                number % 5 == 0,
                part_of,
            ],
        )
        .unwrap();
        let blockers = [
            (format!("o/beta#{}", number + 1), "open", None),
            ("unreadable link".to_string(), "unknown", Some("no access")),
        ];
        for (position, (reference, state, error)) in blockers.into_iter().enumerate() {
            conn.execute(
                "INSERT INTO milestone_ticket_blockers (repo_id, ticket_number, reference, \
                 position, github_repo, number, title, state, milestone, error) \
                 VALUES (?1, ?2, ?3, ?4, 'o/beta', ?5, 'A blocker', ?6, '1.1.0', ?7)",
                rusqlite::params![repo, number, reference, position, number + 1, state, error],
            )
            .unwrap();
        }
    }
}

#[test]
fn what_is_read_for_every_repo_at_once_is_what_is_read_for_each_repo() {
    let conn = db();
    add_repo(&conn, "r3", "gamma", "https://github.com/o/gamma.git");
    add_repo(&conn, "r4", "jira", "https://example.com/x.git");
    let sources = IssueSourceManager::new(&conn);
    let jira = r#"{"jql": "project = X", "url": "https://x.example"}"#;
    // Two sources of one repo, added between those of others, keep their order.
    sources.add("r4", "jira", jira, "jira").unwrap();
    sources.add("r2", "jira", jira, "beta").unwrap();
    sources
        .add(
            "r3",
            "github",
            r#"{"owner": "o", "repo": "gamma"}"#,
            "gamma",
        )
        .unwrap();
    sources
        .add("r2", "github", r#"{"owner": "o", "repo": "beta"}"#, "beta")
        .unwrap();
    // Rows of two repos added in turns, and tickets the ticket sync knows.
    store_rows(&conn, "r2", 1, 4);
    store_rows(&conn, "r1", 10, 3);
    store_rows(&conn, "r3", 20, 2);
    for (repo, number) in [("r1", "10"), ("r1", "12"), ("r2", "3"), ("r3", "21")] {
        sync_ticket(&conn, repo, number, "");
    }
    store::start(&conn, "r1", at(0, 0)).unwrap();
    store::request(&conn, "r2", at(1, 0)).unwrap();
    store::fail(&conn, "r2", "HTTP 502").unwrap();

    let mut contents = store::all_contents(&conn).unwrap();
    let mut ids = store::all_ticket_ids(&conn).unwrap();
    let mut syncs = store::sync_rows(&conn).unwrap();
    let mut by_repo = sources.list_all().unwrap();
    for repo in ["r1", "r2", "r3", "r4"] {
        let one = store::contents(&conn, repo, None).unwrap();
        assert_eq!(contents.remove(repo).unwrap_or_default(), one, "{repo}");
        let one = store::ticket_ids(&conn, repo).unwrap();
        assert_eq!(ids.remove(repo).unwrap_or_default(), one, "{repo}");
        let one = store::sync_row(&conn, repo).unwrap();
        let all = syncs.remove(repo).unwrap_or_default();
        assert_eq!(format!("{all:?}"), format!("{one:?}"), "{repo}");
        let one: Vec<String> = sources
            .list(repo)
            .unwrap()
            .into_iter()
            .map(|s| s.id)
            .collect();
        let all: Vec<String> = by_repo
            .remove(repo)
            .unwrap_or_default()
            .into_iter()
            .map(|s| s.id)
            .collect();
        assert_eq!(all, one, "{repo}");
    }
    assert!(contents.is_empty() && ids.is_empty() && syncs.is_empty() && by_repo.is_empty());

    let repos = list_milestones(&conn).unwrap().repos;
    let slugs: Vec<&str> = repos.iter().map(|r| r.repo.as_str()).collect();
    assert_eq!(slugs, ["alpha", "beta", "gamma"]);
    let beta = &repos[1];
    assert_eq!(beta.milestones.len(), 2);
    let tickets: usize = beta.milestones.iter().map(|m| m.tickets.len()).sum();
    assert_eq!(tickets, 4);
}

/// `worked_here` of a milestone (#4716): whether this server's queue started one of its tickets.
mod worked_here {
    use super::*;
    use crate::milestones::test_support::{store_synced, SeedMilestone, SeedTicket};
    use crate::queue::{
        edit_item, insert_item, park_item, remove_item, CheckState, ItemCheck, ParkedFrom,
        QueueItem, QueueState,
    };

    /// alpha (`r1`) with milestones 1 (ticket 1) and 2 (ticket 2).
    fn two_milestones() -> Connection {
        let conn = db();
        let milestones = [
            SeedMilestone::new("o/alpha", 1, "1.0", None),
            SeedMilestone::new("o/alpha", 2, "2.0", None),
        ];
        let tickets = [
            SeedTicket::new(1, 1, MilestoneIssueState::Open),
            SeedTicket::new(2, 2, MilestoneIssueState::Done),
        ];
        store_synced(&conn, "r1", "o/alpha", &milestones, &tickets, at(0, 0));
        conn
    }

    /// Queue ticket 1 of alpha and make its item what `change` says. Returns its ID.
    fn queue_ticket_1(conn: &Connection, change: impl Fn(&mut QueueItem)) -> String {
        let id = insert_item(conn, "r1", "1");
        edit_item(conn, &id, change).unwrap();
        id
    }

    /// `(number, worked_here)` of alpha's milestones.
    fn worked(conn: &Connection) -> Vec<(u64, bool)> {
        let milestones = repo_of(conn, "alpha").milestones;
        milestones
            .iter()
            .map(|m| (m.number, m.worked_here))
            .collect()
    }

    #[test]
    fn a_merged_ticket_counts() {
        let conn = two_milestones();
        queue_ticket_1(&conn, |item| item.state = QueueState::Merged);
        assert_eq!(worked(&conn), [(1, true), (2, false)]);
    }

    #[test]
    fn a_started_ticket_counts() {
        let conn = two_milestones();
        queue_ticket_1(&conn, |item| {
            item.state = QueueState::Running;
            item.workflow_run_id = Some("run-1".into());
        });
        assert_eq!(worked(&conn), [(1, true), (2, false)]);
    }

    #[test]
    fn a_ticket_that_only_waits_in_the_queue_doesnt_count() {
        let conn = two_milestones();
        insert_item(&conn, "r1", "1");
        assert_eq!(worked(&conn), [(1, false), (2, false)]);
    }

    #[test]
    fn a_ticket_that_failed_after_its_run_began_counts() {
        let conn = two_milestones();
        let id = queue_ticket_1(&conn, |item| {
            item.state = QueueState::Running;
            item.workflow_run_id = Some("run-1".into());
        });
        park_item(&conn, &id, "run failed", ParkedFrom::Run, None, None, None).unwrap();
        assert_eq!(
            crate::queue::get_item(&conn, &id).unwrap().state,
            QueueState::Parked
        );
        assert_eq!(worked(&conn), [(1, true), (2, false)]);
    }

    #[test]
    fn a_ticket_cancelled_before_it_had_a_run_doesnt_count() {
        // Cancelling an item removes it: runkon-queue has no cancelled state to store.
        let conn = two_milestones();
        let id = queue_ticket_1(&conn, |_| {});
        let removed = remove_item(&conn, &id).unwrap();
        assert!(removed.run_ids().is_empty());
        assert_eq!(worked(&conn), [(1, false), (2, false)]);
    }

    #[test]
    fn a_ticket_held_by_its_ready_check_doesnt_count() {
        let conn = two_milestones();
        let id = queue_ticket_1(&conn, |item| {
            item.state = QueueState::Parked;
            item.parked_from = Some(ParkedFrom::Run);
            item.parked_reason = Some(crate::queue::check::not_ready_reason("which one?"));
            item.check = Some(ItemCheck {
                run_id: Some("check-run".into()),
                ..crate::test_helpers::queue_fixture::check(CheckState::Held)
            });
        });
        let item = crate::queue::get_item(&conn, &id).unwrap();
        assert_eq!(item.check_state(), Some(CheckState::Held));
        let check_run = item.check.as_ref().and_then(|c| c.run_id.as_deref());
        assert_eq!(check_run, Some("check-run"));
        assert!(item.run_ids().is_empty(), "{:?}", item.run_ids());
        assert_eq!(worked(&conn), [(1, false), (2, false)]);
    }

    #[test]
    fn no_queue_items_is_false_everywhere() {
        let conn = two_milestones();
        assert_eq!(worked(&conn), [(1, false), (2, false)]);
    }

    #[test]
    fn a_merged_ticket_whose_item_was_cleared_doesnt_count() {
        let conn = two_milestones();
        let id = queue_ticket_1(&conn, |item| item.state = QueueState::Merged);
        assert_eq!(worked(&conn), [(1, true), (2, false)]);
        remove_item(&conn, &id).unwrap();
        assert_eq!(worked(&conn), [(1, false), (2, false)]);
    }

    #[test]
    fn an_unreadable_item_leaves_the_other_tickets_right() {
        let conn = two_milestones();
        queue_ticket_1(&conn, |item| item.state = QueueState::Merged);
        let bad = insert_item(&conn, "r1", "2");
        conn.execute(
            "UPDATE runkon_queue_items SET payload = '{}' WHERE id = ?1",
            [&bad],
        )
        .unwrap();
        assert_eq!(worked(&conn), [(1, true), (2, false)]);
    }

    #[test]
    fn a_ticket_of_another_repo_with_the_same_number_doesnt_count() {
        let conn = two_milestones();
        let id = insert_item(&conn, "r2", "1");
        edit_item(&conn, &id, |item| item.state = QueueState::Merged).unwrap();
        assert_eq!(worked(&conn), [(1, false), (2, false)]);
    }
}
