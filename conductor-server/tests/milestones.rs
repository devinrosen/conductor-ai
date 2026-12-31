//! `GET /api/milestones` and its background syncs, with a stubbed `gh` (#4323).
//!
//! A test binary of its own with a single test, not a module of `tests/all`, because it changes
//! `PATH` for the process: under plain `cargo test` the other tests there would see it.
#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use conductor_core::config::Config;
use conductor_core::milestones::request_sync;
use conductor_core::test_helpers::{insert_test_repo, make_ticket, TestDb};
use conductor_core::tickets::TicketSyncer;
use conductor_server::events::ConductorEvent;
use conductor_server::fallback::app_router;
use conductor_server::milestone_sync::sync_requested;
use conductor_server::state::AppState;
use http_body_util::BodyExt;
use rusqlite::Connection;
use serde_json::{json, Value};
use tokio::sync::broadcast::{error::TryRecvError, Receiver};
use tower::ServiceExt;

conductor_core::isolate_test_home!();

/// Logs which query it got, waits while the file `hold` is there, fails while `fail-<query>` is,
/// and else answers with `<query>.json`. A query of the milestones that doesn't ask for the open
/// ones also gets the closed one, from `<query>-all.json`.
const GH: &str = r#"#!/bin/sh
cd "$(dirname "$0")" || exit 1
case "$4" in
    *' r0: repository('*) query=lookup ;;
    *'repository(owner:"one", name:"alpha")'*) query=one ;;
    *'repository(owner:"two", name:"beta")'*) query=two ;;
    *) query=unexpected ;;
esac
echo "$query" >> gh.log
while [ -e hold ]; do sleep 0.02; done
if [ -e "fail-$query" ]; then
    echo "HTTP 502 from the stub" >&2
    exit 1
fi
case "$query $4" in
    lookup* | *'states: OPEN'*) cat "$query.json" ;;
    *) cat "$query-all.json" ;;
esac
"#;

fn list(nodes: Vec<Value>) -> Value {
    json!({
        "totalCount": nodes.len(),
        "pageInfo": {"hasNextPage": false, "endCursor": null},
        "nodes": nodes,
    })
}

fn issue(repo: &str, number: u64, state: (&str, Option<&str>), body: &str) -> Value {
    json!({
        "number": number, "title": format!("Ticket {number}"), "body": body,
        "url": format!("https://github.com/{repo}/issues/{number}"),
        "state": state.0, "stateReason": state.1,
        "labels": list(vec![]), "blockedBy": list(vec![]),
    })
}

fn milestone(repo: &str, number: u64, title: &str, issues: Vec<Value>) -> Value {
    json!({
        "number": number, "title": title, "description": format!("About {title}"),
        "url": format!("https://github.com/{repo}/milestone/{number}"),
        "issues": list(issues),
    })
}

fn answer(repo: &str, milestones: Vec<Value>) -> Value {
    json!({"data": {"repository": {"nameWithOwner": repo, "p0": list(milestones)}}})
}

const OPEN: (&str, Option<&str>) = ("OPEN", None);
const DONE: (&str, Option<&str>) = ("CLOSED", Some("COMPLETED"));
const NOT_PLANNED: (&str, Option<&str>) = ("CLOSED", Some("NOT_PLANNED"));

/// The open milestone of `one/alpha`, with every kind of ticket and blocker.
fn alphas_milestone() -> Value {
    let repo = "one/alpha";
    let mut labelled = issue(repo, 5, OPEN, "");
    labelled["labels"] = list(vec![json!({"name": "umbrella", "color": "ededed"})]);
    let mut blocked = issue(repo, 6, OPEN, "Depends on ext/lib#9 and ext/hidden#1.");
    blocked["blockedBy"] = list(vec![json!({
        "number": 11, "title": "Ticket 11", "state": "OPEN", "stateReason": null,
        "milestone": {"title": "2.0"}, "repository": {"nameWithOwner": "two/beta"},
    })]);
    let issues = vec![
        issue(repo, 1, OPEN, "The whole"),
        issue(repo, 2, DONE, "Part 1/2 of #1"),
        issue(repo, 3, OPEN, "Part 2/2 of #1. Depends on part 1."),
        issue(repo, 4, NOT_PLANNED, ""),
        labelled,
        blocked,
    ];
    milestone(repo, 3, "1.0", issues)
}

fn betas_answer(title: &str) -> Value {
    let mut ticket = issue("two/beta", 11, OPEN, "");
    ticket["title"] = json!(title);
    answer(
        "two/beta",
        vec![milestone("two/beta", 7, "2.0", vec![ticket])],
    )
}

struct Fixture {
    dir: PathBuf,
    conn: Connection,
    app: Router,
    events: Receiver<ConductorEvent>,
}

impl Fixture {
    fn write(&self, file: &str, content: &Value) {
        std::fs::write(self.dir.join(file), content.to_string()).unwrap();
    }

    fn touch(&self, file: &str) {
        std::fs::write(self.dir.join(file), "").unwrap();
    }

    fn remove(&self, file: &str) {
        std::fs::remove_file(self.dir.join(file)).unwrap();
    }

    /// The queries since the last call, sorted.
    fn queries(&self) -> Vec<String> {
        let log = self.dir.join("gh.log");
        let text = std::fs::read_to_string(&log).unwrap_or_default();
        let _ = std::fs::remove_file(log);
        let mut queries: Vec<String> = text.lines().map(str::to_string).collect();
        queries.sort();
        queries
    }

    async fn get(&self, path: &str) -> (StatusCode, Value) {
        let request = Request::get(path).body(Body::empty()).unwrap();
        let response = self.app.clone().oneshot(request);
        let response = tokio::time::timeout(Duration::from_secs(20), response);
        let response = response.await.expect("an answer in time").unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    /// The `repos` of `GET /api/milestones`.
    async fn repos(&self) -> Value {
        let (status, body) = self.get("/api/milestones").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body["repos"].clone()
    }

    /// Make the data of every repo older than 5 minutes.
    fn age(&self) {
        let sql = "UPDATE milestone_syncs SET synced_at = ?1, attempted_at = ?1";
        assert_eq!(self.conn.execute(sql, [LONG_AGO]).unwrap(), 2);
    }

    /// Wait until every repo in `ids` was synced since [`Fixture::age`].
    async fn synced(&self, ids: &[&str]) {
        for id in ids {
            let sql = "SELECT synced_at FROM milestone_syncs WHERE repo_id = ?1";
            let synced = || self.conn.query_row(sql, [id], |r| r.get::<_, String>(0));
            for _ in 0..500 {
                if synced().unwrap() != LONG_AGO {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            assert_ne!(synced().unwrap(), LONG_AGO, "{id} wasn't synced");
        }
    }

    /// The next event must be `milestones_changed`.
    async fn changed(&mut self) {
        let event = tokio::time::timeout(Duration::from_secs(20), self.events.recv());
        let event = event.await.expect("an event in time").unwrap();
        assert_eq!(event.event_name(), "milestones_changed");
    }

    /// No event comes, also not a little later.
    async fn nothing_changed(&mut self) {
        tokio::time::sleep(Duration::from_millis(300)).await;
        let event = self.events.try_recv();
        assert!(matches!(event, Err(TryRecvError::Empty)), "{event:?}");
    }
}

const LONG_AGO: &str = "2020-01-01T00:00:00+00:00";

#[test]
fn milestones_are_synced_in_the_background_and_served_from_the_database() {
    let dir = tempfile::tempdir().unwrap();
    let gh = dir.path().join("gh");
    std::fs::write(&gh, GH).unwrap();
    std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut paths = vec![dir.path().to_path_buf()];
    paths.extend(std::env::split_paths(
        &std::env::var_os("PATH").unwrap_or_default(),
    ));
    // Before the runtime below starts any thread.
    std::env::set_var("PATH", std::env::join_paths(paths).unwrap());

    let (db, conn) = TestDb::open();
    for (id, slug, remote) in [
        ("r1", "alpha", "https://github.com/one/alpha.git"),
        ("r2", "beta", "git@github.com:two/beta.git"),
    ] {
        insert_test_repo(&conn, id, slug, &format!("/tmp/milestones-{slug}"));
        let sql = "UPDATE repos SET remote_url = ?1 WHERE id = ?2";
        conn.execute(sql, [remote, id]).unwrap();
    }
    TicketSyncer::new(&conn)
        .upsert_tickets("r1", &[make_ticket("3", "synced")])
        .unwrap();

    let runtime = tokio::runtime::Runtime::new().unwrap();
    let state = AppState::new(
        conductor_core::db::open_database(db.path()).unwrap(),
        Config::default(),
        db.path().to_path_buf(),
        16,
    );
    let mut f = Fixture {
        dir: dir.path().to_path_buf(),
        conn,
        app: app_router().with_state(state.clone()),
        events: state.events.subscribe(),
    };
    let closed = milestone(
        "one/alpha",
        2,
        "0.9",
        vec![issue("one/alpha", 90, DONE, "")],
    );
    f.write("one.json", &answer("one/alpha", vec![alphas_milestone()]));
    f.write(
        "one-all.json",
        &answer("one/alpha", vec![closed, alphas_milestone()]),
    );
    f.write("two.json", &betas_answer("Ticket 11"));
    f.write("two-all.json", &betas_answer("Ticket 11"));
    f.write(
        "lookup.json",
        &json!({
            "data": {
                "r0": null,
                "r1": {"nameWithOwner": "Ext/Lib", "issue": {
                    "state": "CLOSED", "stateReason": "COMPLETED", "title": "Nine",
                    "milestone": {"title": "9.0"},
                }},
            },
            "errors": [{"type": "NOT_FOUND", "path": ["r0"], "message": "no repo"}],
        }),
    );
    runtime.block_on(async {
        requests_dont_wait_and_start_one_sync_per_repo(&mut f).await;
        the_response_has_every_case(&f).await;
        a_failed_sync_keeps_the_data(&mut f).await;
        an_event_comes_only_after_a_change(&mut f).await;
        a_requested_sync_runs_though_the_data_is_fresh(&mut f, state).await;
        one_ticket_has_its_body(&f).await;
    });
}

async fn requests_dont_wait_and_start_one_sync_per_repo(f: &mut Fixture) {
    let request = Request::get("/api/events").body(Body::empty()).unwrap();
    let mut stream = f.app.clone().oneshot(request).await.unwrap().into_body();

    // `gh` doesn't answer while the file is there, so these requests can't have waited for it.
    f.touch("hold");
    let never_synced = json!([
        {"repo": "alpha", "synced_at": null, "error": null, "milestones": []},
        {"repo": "beta", "synced_at": null, "error": null, "milestones": []},
    ]);
    assert_eq!(f.repos().await, never_synced);
    assert_eq!(f.repos().await, never_synced);
    f.nothing_changed().await;
    f.remove("hold");
    f.changed().await;
    f.changed().await;

    // The data is fresh now, so another request starts none either.
    f.repos().await;
    f.nothing_changed().await;
    assert_eq!(f.queries(), ["lookup", "one", "two"]);

    let frame = tokio::time::timeout(Duration::from_secs(20), stream.frame());
    let frame = frame.await.unwrap().unwrap().unwrap();
    let text = String::from_utf8(frame.into_data().unwrap().to_vec()).unwrap();
    assert!(text.contains("event: milestones_changed"), "{text}");
}

async fn the_response_has_every_case(f: &Fixture) {
    let repos = f.repos().await;
    let (alpha, beta) = (&repos[0], &repos[1]);
    assert_eq!(repos.as_array().unwrap().len(), 2);
    assert_eq!(
        (&alpha["repo"], &beta["repo"]),
        (&json!("alpha"), &json!("beta"))
    );
    for repo in [alpha, beta] {
        assert!(repo["synced_at"].is_string(), "{repo}");
        assert_eq!(repo["error"], Value::Null);
        // The closed milestone is left out.
        assert_eq!(repo["milestones"].as_array().unwrap().len(), 1, "{repo}");
    }
    let milestone = &alpha["milestones"][0];
    assert_eq!(milestone["number"], 3);
    assert_eq!(milestone["title"], "1.0");
    assert_eq!(milestone["description"], "About 1.0");
    assert_eq!(milestone["url"], "https://github.com/one/alpha/milestone/3");

    let tickets = milestone["tickets"].as_array().unwrap();
    let column = |field: &str| tickets.iter().map(|t| t[field].clone()).collect::<Vec<_>>();
    assert_eq!(column("number"), [1, 2, 3, 4, 5, 6]);
    assert_eq!(
        column("state"),
        ["open", "done", "open", "not_planned", "open", "open"]
    );
    // #1 by the headers of #2 and #3, #5 by its label.
    assert_eq!(column("umbrella"), [true, false, false, false, true, false]);
    assert_eq!(
        tickets[4]["labels"],
        json!([{"name": "umbrella", "color": "ededed"}])
    );
    assert_eq!(tickets[5]["title"], "Ticket 6");
    assert_eq!(tickets[5]["url"], "https://github.com/one/alpha/issues/6");

    let id = TicketSyncer::new(&f.conn).get_by_source_id("r1", "3");
    assert_eq!(tickets[2]["ticket_id"], id.unwrap().id);
    assert_eq!(tickets[5]["ticket_id"], Value::Null);
    assert_eq!(
        tickets[2]["blockers"],
        json!([{
            "repo": "alpha", "number": 2, "reference": "one/alpha#2", "title": "Ticket 2",
            "state": "done", "milestone": "1.0", "error": null,
        }])
    );
    let error = tickets[5]["blockers"][2]["error"].clone();
    assert!(error.is_string());
    assert_eq!(
        tickets[5]["blockers"],
        json!([
            {
                "repo": "beta", "number": 11, "reference": "two/beta#11", "title": "Ticket 11",
                "state": "open", "milestone": "2.0", "error": null,
            },
            {
                "repo": "Ext/Lib", "number": 9, "reference": "ext/lib#9", "title": "Nine",
                "state": "done", "milestone": "9.0", "error": null,
            },
            {
                "repo": "ext/hidden", "number": 1, "reference": "ext/hidden#1", "title": null,
                "state": "unknown", "milestone": null, "error": error,
            },
        ])
    );
}

async fn a_failed_sync_keeps_the_data(f: &mut Fixture) {
    let before = f.repos().await;
    f.touch("fail-one");
    f.age();
    f.repos().await;
    f.changed().await;
    f.synced(&["r2"]).await;

    let after = f.repos().await;
    assert_eq!(after[0]["error"], "HTTP 502 from the stub");
    assert_eq!(after[0]["synced_at"], LONG_AGO);
    assert_eq!(after[0]["milestones"], before[0]["milestones"]);
    assert_eq!(after[1]["error"], Value::Null);
    assert_eq!(after[1]["milestones"], before[1]["milestones"]);
    // Beta's sync found the same, and a repo that just failed isn't tried again at once.
    f.nothing_changed().await;
    assert_eq!(f.queries(), ["one", "two"]);

    f.remove("fail-one");
    f.age();
    f.repos().await;
    f.changed().await;
    f.synced(&["r1", "r2"]).await;
    assert_eq!(f.repos().await[0]["error"], Value::Null);
    f.nothing_changed().await;
    f.queries();
}

async fn an_event_comes_only_after_a_change(f: &mut Fixture) {
    f.age();
    f.repos().await;
    f.synced(&["r1", "r2"]).await;
    f.nothing_changed().await;
    assert_eq!(f.queries(), ["lookup", "one", "two"]);

    f.write("two.json", &betas_answer("Renamed"));
    f.age();
    f.repos().await;
    f.changed().await;
    f.synced(&["r1", "r2"]).await;
    f.nothing_changed().await;
    let title = f.repos().await[1]["milestones"][0]["tickets"][0]["title"].clone();
    assert_eq!(title, "Renamed");
    f.queries();
}

async fn a_requested_sync_runs_though_the_data_is_fresh(f: &mut Fixture, state: AppState) {
    let watch = tokio::spawn(sync_requested(state));
    f.write("two.json", &betas_answer("Merged"));
    // As the queue does after it merged a ticket of beta.
    request_sync(&f.conn, "r2").unwrap();
    f.changed().await;
    watch.abort();
    assert_eq!(f.queries(), ["two"]);
    let title = f.repos().await[1]["milestones"][0]["tickets"][0]["title"].clone();
    assert_eq!(title, "Merged");
}

async fn one_ticket_has_its_body(f: &Fixture) {
    let (status, ticket) = f.get("/api/milestones/ticket?repo=alpha&number=6").await;
    assert_eq!(status, StatusCode::OK);
    let mut expected = f.repos().await[0]["milestones"][0]["tickets"][5].clone();
    expected["repo"] = json!("alpha");
    expected["milestone"] = json!("1.0");
    expected["body"] = json!("Depends on ext/lib#9 and ext/hidden#1.");
    assert_eq!(ticket, expected);

    // 90 is only in the closed milestone.
    for query in ["repo=alpha&number=90", "repo=nope&number=1"] {
        let (status, body) = f.get(&format!("/api/milestones/ticket?{query}")).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{query}");
        assert!(body["error"].is_string(), "{body}");
    }
    let (status, _) = f.get("/api/milestones/ticket?repo=alpha").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}
