use std::sync::Mutex;

use runkon_flow::types::WorkflowRunStep;
use runkon_stats::{run_set_times, EndedRuns, HistoryQuery, StatsError, WaitRecord};
use rusqlite::params;
use serde_json::json;

use super::*;
use crate::queue::actor::{record_action, ActionRecord};
use crate::queue::{
    edit_item, get_item, insert_attempt, insert_hold_log, insert_item_on_base, insert_queue_run,
    mark_fixing, park_item, ParkedFrom,
};
use crate::test_helpers::{at, create_test_conn, insert_test_repo, insert_test_wf_step};
use crate::waits::test_support::{gate, run};
use crate::waits::PersonRequestKind;
use crate::workflow::stats_history::MemoHistory;

/// The recap is made at 2026-12-25 08:00 UTC, of the 12 hours before.
const NOW: &str = "2026-12-25T08:00:00Z";
const SINCE: &str = "2026-12-24T20:00:00Z";

fn time(rfc3339: &str) -> String {
    at(rfc3339).to_rfc3339()
}

/// Give the ended run `id` its stored run-tree cost.
fn costs(conn: &Connection, id: &str, usd: f64) {
    conn.execute(
        "UPDATE workflow_runs SET figures_ended_at = ended_at, tree_cost_usd = ?2 WHERE id = ?1",
        params![id, usd],
    )
    .unwrap();
}

/// An agent run of the repo `repo_id` that cost `usd` from `from` to `to`.
fn spent(conn: &Connection, repo_id: &str, from: &str, to: &str, usd: f64) {
    conn.execute(
        "INSERT INTO agent_runs (id, worktree_id, prompt, status, started_at, ended_at, cost_usd, \
         repo_id) VALUES (?1, 'w', 'p', 'completed', ?2, ?3, ?4, ?5)",
        params![crate::new_id(), from, to, usd, repo_id],
    )
    .unwrap();
}

/// A gate step `id` of `run_id` that `by` answered at `answered`.
fn answered_gate(conn: &Connection, id: &str, run_id: &str, by: &str, answered: &str) {
    insert_test_wf_step(
        conn,
        id,
        run_id,
        id,
        "gate",
        "completed",
        5,
        answered,
        None,
        None,
    );
    conn.execute(
        "UPDATE workflow_run_steps SET gate_type = 'human_approval', gate_approved_by = ?2, \
         gate_approved_at = ?3, ended_at = ?3 WHERE id = ?1",
        params![id, by, answered],
    )
    .unwrap();
}

/// The items and what happened to them, by number:
///
/// 1. merged in the window, with a failed start before, a gate answer from before migration 116
///    and an agent's gate answer since;
/// 2. merged before the window;
/// 3. failed, queued in the window: waits for a person;
/// 4. at a gate: waits for a person;
/// 5. failed and marked as being fixed by an agent: waits for nobody.
///
/// Returns the database and the items' IDs.
fn filled() -> (Connection, Vec<String>) {
    let conn = create_test_conn();
    insert_test_repo(&conn, "r1", "alpha", "/nonexistent/alpha");
    insert_test_repo(&conn, "r2", "beta", "/nonexistent/beta");
    // Migration 116 ran at midnight: who answered a gate is recorded since.
    conn.execute(
        "UPDATE _conductor_meta SET value = '2026-12-25T00:00:00.000Z' \
         WHERE key = 'queue_actions_since'",
        [],
    )
    .unwrap();

    let queued =
        |label: &str, rfc3339: &str| insert_item_on_base(&conn, "r1", label, "main", at(rfc3339));
    let (one, t1) = queued("1", "2026-12-24T18:00:00Z");
    let (two, t2) = queued("2", "2026-12-23T12:00:00Z");
    let (three, _) = queued("3", "2026-12-24T22:00:00Z");
    let (four, _) = queued("4", "2026-12-24T19:00:00Z");
    let (five, _) = queued("5", "2026-12-24T23:00:00Z");

    let queue_run = |id: &str, label: &str, ticket: &str, wf: &str, from: &str, to: &str| {
        let worktree = format!("wt-{label}");
        insert_queue_run(
            &conn,
            id,
            &worktree,
            ticket,
            wf,
            "completed",
            at(from),
            Some(at(to)),
        );
    };
    queue_run(
        "run-1",
        "1",
        &t1,
        "ticket-to-pr",
        "2026-12-24T18:10:00Z",
        "2026-12-24T21:00:00Z",
    );
    queue_run(
        "merge-1",
        "1",
        &t1,
        "verify-and-merge",
        "2026-12-24T21:00:00Z",
        "2026-12-24T21:30:00Z",
    );
    costs(&conn, "run-1", 3.0);
    costs(&conn, "merge-1", 0.5);
    queue_run(
        "run-2",
        "2",
        &t2,
        "ticket-to-pr",
        "2026-12-24T08:00:00Z",
        "2026-12-24T09:30:00Z",
    );
    queue_run(
        "merge-2",
        "2",
        &t2,
        "verify-and-merge",
        "2026-12-24T09:30:00Z",
        "2026-12-24T10:00:00Z",
    );
    costs(&conn, "run-2", 9.0);
    for (item, runs) in [(&one, ("run-1", "merge-1")), (&two, ("run-2", "merge-2"))] {
        edit_item(&conn, item, |item| {
            item.state = QueueState::Merged;
            item.pr_number = Some(41);
            item.workflow_run_id = Some(runs.0.to_string());
            item.merge_run_id = Some(runs.1.to_string());
        })
        .unwrap();
    }

    park_item(
        &conn,
        &three,
        "tests failed",
        ParkedFrom::Run,
        None,
        None,
        None,
    )
    .unwrap();

    run(&conn, "run-4", "wf", "waiting", None);
    conn.execute(
        "UPDATE workflow_runs SET started_at = '2026-12-25T06:00:00Z' WHERE id = 'run-4'",
        [],
    )
    .unwrap();
    gate(&conn, "gate-4", "run-4", "human_approval", "waiting");
    edit_item(&conn, &four, |item| {
        item.state = QueueState::Gated;
        item.workflow_run_id = Some("run-4".into());
    })
    .unwrap();

    park_item(
        &conn,
        &five,
        "flaky test",
        ParkedFrom::Run,
        None,
        None,
        None,
    )
    .unwrap();
    let marked_at = at("2026-12-25T07:00:00Z");
    mark_fixing(
        &conn,
        "alpha#5",
        "fixing the flaky test",
        None,
        marked_at,
        Actor::Agent,
    )
    .unwrap();

    // Who acted: an agent in the window, a person in it, and an agent before it.
    let on_one = ActionRecord {
        repo_id: Some("r1".into()),
        item_id: Some(one.clone()),
        ticket: Some("1".into()),
        ..ActionRecord::default()
    };
    let gate_answer = ActionRecord {
        run_id: Some("run-1".into()),
        step_id: Some("review".into()),
        step_name: Some("review".into()),
        ..on_one.clone()
    }
    .with_note(Some("looks good"));
    record_action(
        &conn,
        Actor::Agent,
        QueueActionKind::GateApprove,
        gate_answer,
        at("2026-12-25T01:00:00Z"),
    );
    let retry = on_one.clone().with_detail("resume");
    record_action(
        &conn,
        Actor::Person,
        QueueActionKind::Retry,
        retry.clone(),
        at("2026-12-25T02:00:00Z"),
    );
    record_action(
        &conn,
        Actor::Agent,
        QueueActionKind::Retry,
        retry,
        at("2026-12-24T10:00:00Z"),
    );
    // Gate answers with no row: one from before the migration in the window, one before the
    // window, and one the runner made since.
    answered_gate(&conn, "old-gate", "run-1", "devin", "2026-12-24T20:30:00Z");
    answered_gate(
        &conn,
        "older-gate",
        "run-1",
        "devin",
        "2026-12-24T12:00:00Z",
    );
    answered_gate(
        &conn,
        "auto-gate",
        "run-1",
        "pr_checks",
        "2026-12-25T03:00:00Z",
    );

    // Other events: a failed start of #1, which merged since, and one of #3, which is still
    // failed; a usage hold.
    insert_attempt(
        &conn,
        &one,
        at("2026-12-24T20:15:00Z"),
        Some("no\n  worktree"),
    );
    insert_attempt(
        &conn,
        &three,
        at("2026-12-24T22:30:00Z"),
        Some("no worktree"),
    );
    insert_hold_log(
        &conn,
        at("2026-12-25T04:00:00Z"),
        at("2026-12-25T05:00:00Z"),
    );

    // What agents spent: in the window, half in it, of another repo, and before it.
    spent(
        &conn,
        "r1",
        "2026-12-24T21:00:00Z",
        "2026-12-24T21:30:00Z",
        2.0,
    );
    spent(
        &conn,
        "r1",
        "2026-12-24T19:00:00Z",
        "2026-12-24T21:00:00Z",
        4.0,
    );
    spent(
        &conn,
        "r2",
        "2026-12-25T06:00:00Z",
        "2026-12-25T07:00:00Z",
        1.0,
    );
    spent(
        &conn,
        "r1",
        "2026-12-24T08:00:00Z",
        "2026-12-24T09:00:00Z",
        8.0,
    );

    (conn, vec![one, two, three, four, five])
}

fn recap_of(conn: &Connection, repo: Option<&str>) -> QueueRecap {
    queue_recap(conn, &Config::default(), at(SINCE), repo, at(NOW)).unwrap()
}

#[test]
fn a_filled_database_gives_a_known_recap() {
    let (conn, ids) = filled();
    let recap = recap_of(&conn, None);
    let updated = |id: &str| get_item(&conn, id).unwrap().updated_at;
    let failed = PersonRequestKind::Failed.asks();
    let gate_asks = PersonRequestKind::Gate.asks();
    assert_eq!(
        serde_json::to_value(&recap).unwrap(),
        json!({
            "since": time(SINCE),
            "until": time(NOW),
            "repo": null,
            "merged": [{
                "item_id": ids[0],
                "repo": "alpha",
                "ticket": "1",
                "title": "1",
                "pr_number": 41,
                "merged_at": time("2026-12-24T21:30:00Z"),
                "ticket_run_cost_usd": 3.0,
                "prepare_run_cost_usd": null,
                "merge_run_cost_usd": 0.5,
                "cost_usd": 3.5,
            }],
            "waiting": [
                {
                    "item_id": ids[2],
                    "repo": "alpha",
                    "ticket": "3",
                    "title": "3",
                    "kind": "failed",
                    "reason": failed,
                    "detail": "tests failed",
                    "since": updated(&ids[2]),
                },
                {
                    "item_id": ids[3],
                    "repo": "alpha",
                    "ticket": "4",
                    "title": "4",
                    "kind": "gate",
                    "reason": gate_asks,
                    "detail": "human_approval",
                    "since": "2026-12-16T10:00:00Z",
                },
            ],
            "agent_actions": [
                {
                    "at": "2026-12-25T01:00:00.000Z",
                    "kind": "gate_approve",
                    "actor": "agent",
                    "repo": "alpha",
                    "ticket": "1",
                    "item_id": ids[0],
                    "run_id": "run-1",
                    "step_name": "review",
                    "detail": null,
                    "note": "looks good",
                },
                {
                    "at": "2026-12-25T07:00:00.000Z",
                    "kind": "fixing",
                    "actor": "agent",
                    "repo": "alpha",
                    "ticket": "5",
                    "item_id": ids[4],
                    "run_id": null,
                    "step_name": null,
                    "detail": null,
                    "note": "fixing the flaky test",
                },
            ],
            "not_recorded": [{
                "at": time("2026-12-24T20:30:00Z"),
                "kind": "gate_approve",
                "actor": "not_recorded",
                "repo": "alpha",
                "ticket": "1",
                "item_id": ids[0],
                "run_id": "run-1",
                "step_name": "old-gate",
                "detail": null,
                "note": null,
            }],
            "events": [
                {
                    "at": time("2026-12-24T20:15:00Z"),
                    "kind": "failure_fixed",
                    "repo": "alpha",
                    "ticket": "1",
                    "detail": "no worktree",
                },
                {
                    "at": time("2026-12-24T22:00:00Z"),
                    "kind": "added",
                    "repo": "alpha",
                    "ticket": "3",
                    "detail": null,
                },
                {
                    "at": time("2026-12-24T23:00:00Z"),
                    "kind": "added",
                    "repo": "alpha",
                    "ticket": "5",
                    "detail": null,
                },
                {
                    "at": time("2026-12-25T04:00:00Z"),
                    "kind": "usage_hold",
                    "repo": null,
                    "ticket": null,
                    "detail": format!("usage limit, until {}", time("2026-12-25T05:00:00Z")),
                },
            ],
            "totals": {
                "cost_usd": 5.0,
                // run-1 from 20:00 to 21:00, merge-1 to 21:30, run-4 from 06:00 to 08:00.
                "run_ms": 210 * 60_000,
                "merged": 1,
            },
        })
    );

    let text = format_recap(&recap);
    for line in [
        ": 1 merged, $5.00 spent",
        "alpha#1 PR #41 1",
        "$3.50",
        "alpha#3 failed: The work failed",
        "(tests failed)",
        "alpha#4 gate:",
        "agent: approved alpha#1 gate review: looks good",
        "agent: marked as being fixed alpha#5: fixing the flaky test",
        "not recorded: approved alpha#1 gate old-gate",
        "usage hold: usage limit",
        "added alpha#3",
    ] {
        assert!(text.contains(line), "{line:?} in:\n{text}");
    }
    assert!(
        !text.contains("alpha#2"),
        "merged before the window:\n{text}"
    );
}

#[test]
fn the_recap_reads_the_same_twice_and_writes_nothing() {
    let (conn, _) = filled();
    let count = |table: &str| crate::test_helpers::count_rows(&conn, table);
    let before = (count("queue_actions"), count("runkon_queue_items"));
    let first = recap_of(&conn, None);
    assert_eq!(recap_of(&conn, None), first);
    assert_eq!(
        (count("queue_actions"), count("runkon_queue_items")),
        before
    );
}

#[test]
fn a_repo_has_only_its_own_items_actions_and_cost() {
    let (conn, _) = filled();
    let alpha = recap_of(&conn, Some("alpha"));
    let all = recap_of(&conn, None);
    assert_eq!(alpha.repo.as_deref(), Some("alpha"));
    assert_eq!(alpha.merged, all.merged);
    assert_eq!(alpha.waiting, all.waiting);
    assert_eq!(alpha.agent_actions, all.agent_actions);
    assert_eq!(alpha.not_recorded, all.not_recorded);
    assert_eq!(alpha.not_recorded.len(), 1);
    assert_eq!(alpha.totals.cost_usd, 4.0, "beta's agent run is left out");

    let beta = recap_of(&conn, Some("beta"));
    assert!(beta.merged.is_empty());
    assert!(beta.waiting.is_empty());
    assert!(beta.agent_actions.is_empty());
    assert!(beta.not_recorded.is_empty());
    assert_eq!(beta.totals.cost_usd, 1.0);
    assert_eq!(beta.totals.run_ms, 0);
    // A usage hold is the whole machine's.
    let kinds: Vec<RecapEventKind> = beta.events.iter().map(|e| e.kind).collect();
    assert_eq!(kinds, [RecapEventKind::UsageHold]);

    let unknown = queue_recap(&conn, &Config::default(), at(SINCE), Some("nope"), at(NOW));
    assert!(unknown.is_err());
}

#[test]
fn a_person_action_is_not_listed_and_a_recorded_answer_is_not_unrecorded() {
    let (conn, ids) = filled();
    let recap = recap_of(&conn, None);
    assert!(recap
        .agent_actions
        .iter()
        .all(|a| a.actor == RecapActor::Agent && a.kind != QueueActionKind::Retry));
    // An answer to `old-gate` recorded as a person's: it is neither listed nor not recorded.
    let record = ActionRecord {
        repo_id: Some("r1".into()),
        item_id: Some(ids[0].clone()),
        run_id: Some("run-1".into()),
        step_id: Some("old-gate".into()),
        ..ActionRecord::default()
    };
    record_action(
        &conn,
        Actor::Person,
        QueueActionKind::GateApprove,
        record,
        at("2026-12-24T20:30:00Z"),
    );
    let recap = recap_of(&conn, None);
    assert!(recap.not_recorded.is_empty());
    assert_eq!(recap.agent_actions.len(), 2);
}

#[test]
fn an_action_with_a_key_names_it_beside_the_actor_and_a_persons_is_still_not_listed() {
    let (conn, ids) = filled();
    let key = RecordedKey {
        id: "01MB0A7Q2M".into(),
        name: "iPhone".into(),
    };
    let on_one = ActionRecord {
        repo_id: Some("r1".into()),
        item_id: Some(ids[0].clone()),
        ticket: Some("1".into()),
        ..ActionRecord::default()
    };
    let by = |actor| crate::queue::Caller::from(actor).with_key(key.clone());
    record_action(
        &conn,
        by(Actor::Agent),
        QueueActionKind::Recheck,
        on_one.clone().with_detail("ready"),
        at("2026-12-25T04:00:00Z"),
    );
    record_action(
        &conn,
        by(Actor::Person),
        QueueActionKind::Move,
        on_one,
        at("2026-12-25T05:00:00Z"),
    );
    let recap = recap_of(&conn, None);
    assert_eq!(
        recap.agent_actions.len(),
        3,
        "the person's move isn't listed"
    );
    let keyed = &recap.agent_actions[1];
    assert_eq!(keyed.kind, QueueActionKind::Recheck);
    assert_eq!(keyed.key.as_ref(), Some(&key));
    let json = serde_json::to_value(keyed).unwrap();
    assert_eq!(json["key"], json!({"id": "01MB0A7Q2M", "name": "iPhone"}));
    let unkeyed = serde_json::to_value(&recap.agent_actions[0]).unwrap();
    assert!(unkeyed.get("key").is_none(), "{unkeyed}");
    let text = format_recap(&recap);
    assert!(
        text.contains("agent (iPhone): rechecked alpha#1 (ready)"),
        "{text}"
    );
    assert!(
        text.contains("agent: approved alpha#1 gate review: looks good"),
        "{text}"
    );
}

#[test]
fn since_takes_a_duration_or_a_time() {
    let now = at(NOW);
    let back = |value: Option<&str>| parse_recap_since(value, now);
    assert_eq!(back(None).unwrap(), at(SINCE), "12 hours by default");
    assert_eq!(back(Some(" ")).unwrap(), at(SINCE));
    assert_eq!(back(Some("8h")).unwrap(), at("2026-12-25T00:00:00Z"));
    assert_eq!(back(Some("30m")).unwrap(), at("2026-12-25T07:30:00Z"));
    assert_eq!(back(Some("2d")).unwrap(), at("2026-12-23T08:00:00Z"));
    assert_eq!(
        back(Some("2026-12-24T22:00:00+01:00")).unwrap(),
        at("2026-12-24T21:00:00Z")
    );
    for refused in ["soon", "8", "8x", "0h", "-2d", "2026-12-26T00:00:00Z"] {
        let err = back(Some(refused)).unwrap_err().to_string();
        assert!(err.contains("RFC 3339"), "{refused}: {err}");
        assert!(err.contains(refused), "{refused}: {err}");
    }
}

/// An item `label` of the repo `r1` with one run, `run-<label>`, from `from` to `to`: merged when
/// the run ended, running when it is still going (`to` is `None`).
fn queued_run(conn: &Connection, label: &str, from: DateTime<Utc>, to: Option<DateTime<Utc>>) {
    let (item, ticket) = insert_item_on_base(conn, "r1", label, "main", from);
    let run_id = format!("run-{label}");
    let status = if to.is_some() { "completed" } else { "running" };
    insert_queue_run(
        conn,
        &run_id,
        &format!("wt-{label}"),
        &ticket,
        "ticket-to-pr",
        status,
        from,
        to,
    );
    edit_item(conn, &item, |item| {
        item.state = if to.is_some() {
            QueueState::Merged
        } else {
            QueueState::Running
        };
        item.workflow_run_id = Some(run_id.clone());
    })
    .unwrap();
}

/// A database with the repo `r1` and no items.
fn bare() -> Connection {
    let conn = create_test_conn();
    insert_test_repo(&conn, "r1", "alpha", "/nonexistent/alpha");
    conn
}

#[test]
fn a_run_that_no_longer_exists_has_no_run_time() {
    let conn = bare();
    queued_run(
        &conn,
        "real",
        at("2026-12-24T21:00:00Z"),
        Some(at("2026-12-24T22:00:00Z")),
    );
    queued_run(
        &conn,
        "gone",
        at("2026-12-24T22:00:00Z"),
        Some(at("2026-12-24T23:00:00Z")),
    );
    conn.execute_batch("PRAGMA foreign_keys = OFF;").unwrap();
    conn.execute("DELETE FROM workflow_runs WHERE id = 'run-gone'", [])
        .unwrap();
    let recap = recap_of(&conn, None);
    assert_eq!(recap.totals.run_ms, 60 * 60_000, "only the run that exists");
}

#[test]
fn old_runs_outside_the_window_are_not_read() {
    let conn = bare();
    let long_ago = at("2026-12-23T00:00:00Z");
    for i in 0..250 {
        let from = long_ago + Duration::minutes(i);
        queued_run(
            &conn,
            &format!("old-{i}"),
            from,
            Some(from + Duration::minutes(30)),
        );
    }
    queued_run(
        &conn,
        "new-1",
        at("2026-12-24T21:00:00Z"),
        Some(at("2026-12-24T22:00:00Z")),
    );
    queued_run(
        &conn,
        "new-2",
        at("2026-12-24T23:00:00Z"),
        Some(at("2026-12-24T23:30:00Z")),
    );
    let recap = recap_of(&conn, None);
    assert_eq!(recap.totals.run_ms, 90 * 60_000, "only the 2 in the window");
}

#[test]
fn a_window_with_more_runs_than_the_limit_counts_overlaps_once() {
    let conn = bare();
    let since = at(SINCE);
    for i in 0..250 {
        let from = since + Duration::minutes(i);
        queued_run(
            &conn,
            &format!("busy-{i}"),
            from,
            Some(from + Duration::minutes(60)),
        );
    }
    let recap = recap_of(&conn, None);
    // From 20:00 to the end of the last run, 249 + 60 minutes later; not 250 hours.
    assert_eq!(recap.totals.run_ms, (249 + 60) * 60_000);
}

#[test]
fn runs_across_the_window_edges_count_their_part_in_it() {
    let conn = bare();
    queued_run(
        &conn,
        "before",
        at("2026-12-24T18:00:00Z"),
        Some(at("2026-12-24T21:00:00Z")),
    );
    queued_run(&conn, "going", at("2026-12-25T07:00:00Z"), None);
    let recap = recap_of(&conn, None);
    // 20:00 to 21:00, and 07:00 to now, 08:00.
    assert_eq!(recap.totals.run_ms, 120 * 60_000);
}

#[test]
fn under_the_limit_the_recap_is_unchanged() {
    let (conn, _) = filled();
    let recap = recap_of(&conn, None);
    // The calculation before the window filter: every item's runs in one call, cut to the window.
    let stores = Stores::on(&conn).unwrap();
    let runs: Vec<String> = stores
        .rows(&conn)
        .unwrap()
        .iter()
        .flat_map(|row| row.view.run_ids())
        .collect();
    assert!(runs.len() < StatsOptions::default().max_set_roots);
    let set = run_set_times(
        &history(&stores).unwrap(),
        &runs,
        &StatsOptions::default(),
        at(NOW),
    )
    .unwrap();
    let before: i64 = interval::clip(&set.running, Interval::new(at(SINCE), at(NOW)))
        .iter()
        .map(|span| span.duration().num_milliseconds())
        .sum();
    assert_eq!(recap.totals.run_ms, before);
    assert_eq!(recap.totals.run_ms, 210 * 60_000);
}

/// A database with an item in every queue state (`queue_fixture::seed_at`) and merged items of
/// `zeta` in every shape the recap reads ([`crate::queue::insert_recap_history`]), at [`NOW`].
fn every_state() -> Connection {
    let conn = create_test_conn();
    crate::test_helpers::queue_fixture::seed_at(&conn, at(NOW));
    insert_test_repo(&conn, "r-zeta", "zeta", "/nonexistent/zeta");
    crate::queue::insert_recap_history(&conn, "r-zeta", at(NOW));
    conn
}

/// The items that wait for a person are read for all of them at once (#4562), with the answer of
/// each read on its own: a gate and a failed item are listed, and the item of a paused run isn't.
#[test]
fn the_batched_reading_gives_the_waiting_items_of_the_one_by_one_reading() {
    use crate::test_helpers::queue_fixture as fx;
    let conn = create_test_conn();
    let fixture = fx::seed_at(&conn, at(NOW));
    let config = Config::default();
    let (since, now) = (at(SINCE), at(NOW));
    let recap = |conn: &Connection| {
        let recap = queue_recap(conn, &config, since, None, now).unwrap();
        let before = queue_recap_before(conn, &config, since, None, now).unwrap();
        assert_eq!(recap, before);
        recap
    };
    let kind_of = |recap: &QueueRecap, label: &str| {
        let id = fixture.item(label);
        recap
            .waiting
            .iter()
            .find(|w| w.item_id == id)
            .map(|w| w.kind)
    };

    let unpaused = recap(&conn);
    assert_eq!(kind_of(&unpaused, fx::GATED), Some(WaitingKind::Gate));
    assert_eq!(kind_of(&unpaused, fx::FAILED), Some(WaitingKind::Failed));
    assert_eq!(kind_of(&unpaused, fx::RUNNING), None, "nobody is asked");

    let gated = get_item(&conn, fixture.item(fx::GATED)).unwrap();
    let run = gated.own_run_id().unwrap().to_string();
    let pause = crate::test_helpers::paused_by(&run, "devin", "review", "2026-12-16T09:00:00Z");
    conn.execute(
        "UPDATE workflow_runs SET status = 'waiting', blocked_on = ?2 WHERE id = ?1",
        [run.as_str(), pause.as_str()],
    )
    .unwrap();
    let paused = recap(&conn);
    assert_eq!(kind_of(&paused, fx::GATED), None, "its run is paused");
    assert_eq!(kind_of(&paused, fx::FAILED), Some(WaitingKind::Failed));
}

#[test]
fn the_batched_reading_gives_the_recap_of_the_one_by_one_reading() {
    let conn = every_state();
    let config = Config::default();
    let now = at(NOW);
    for since in [at(SINCE), now - Duration::hours(4)] {
        for repo in [None, Some("zeta"), Some("alpha")] {
            let recap = queue_recap(&conn, &config, since, repo, now).unwrap();
            let before = queue_recap_before(&conn, &config, since, repo, now).unwrap();
            assert_eq!(recap, before, "since {since}, repo {repo:?}");
            assert_eq!(
                serde_json::to_value(&recap).unwrap(),
                serde_json::to_value(&before).unwrap(),
                "since {since}, repo {repo:?}"
            );
        }
    }
    // The comparison covers what it should: every shape of merged item and of old answer.
    let recap = queue_recap(&conn, &config, at(SINCE), Some("zeta"), now).unwrap();
    let tickets: Vec<&str> = recap.merged.iter().map(|m| m.ticket.as_str()).collect();
    assert_eq!(
        tickets.len(),
        8,
        "rc-1 to rc-9 but rc-7, before the window: {tickets:?}"
    );
    assert!(!tickets.contains(&"rc-7"), "{tickets:?}");
    let rc = |ticket: &str| recap.merged.iter().find(|m| m.ticket == ticket).unwrap();
    assert_eq!(rc("rc-1").prepare_run_cost_usd, Some(0.5));
    assert_eq!(rc("rc-2").merge_run_cost_usd, None);
    assert_eq!(
        rc("rc-4").merge_run_cost_usd,
        Some(0.0),
        "a gone run costs 0"
    );
    assert_eq!(rc("rc-5").ticket_run_cost_usd, Some(1.3), "live-summed");
    assert_eq!(rc("rc-6").cost_usd, 0.0);
    let old: Vec<&str> = recap
        .not_recorded
        .iter()
        .filter_map(|a| a.run_id.as_deref())
        .collect();
    assert_eq!(
        old,
        ["grand-rc-1", "child-rc-5"],
        "{:?}",
        recap.not_recorded
    );
    assert!(recap
        .not_recorded
        .iter()
        .all(|a| a.item_id.is_some() && a.repo.as_deref() == Some("zeta")));
    let every = queue_recap(&conn, &config, at(SINCE), None, now).unwrap();
    assert!(
        every
            .not_recorded
            .iter()
            .any(|a| a.run_id.as_deref() == Some("lone-run") && a.item_id.is_none()),
        "{:?}",
        every.not_recorded
    );
    assert!(!every.waiting.is_empty(), "the fixture's items wait");
}

/// The recap's history, counting each run id that `run` or `runs` is asked for. Every method
/// forwards to the history, so none falls back to a default body.
struct CountingHistory {
    inner: MemoHistory,
    asked: Mutex<HashMap<String, usize>>,
}

impl CountingHistory {
    fn new(inner: MemoHistory) -> Self {
        CountingHistory {
            inner,
            asked: Mutex::new(HashMap::new()),
        }
    }

    fn count(&self, ids: &[String]) {
        let mut asked = self.asked.lock().unwrap();
        for id in ids {
            *asked.entry(id.clone()).or_default() += 1;
        }
    }

    fn asked(&self, id: &str) -> usize {
        self.asked.lock().unwrap().get(id).copied().unwrap_or(0)
    }
}

impl HistorySource for CountingHistory {
    fn ended_runs(&self, q: &HistoryQuery) -> std::result::Result<EndedRuns, StatsError> {
        self.inner.ended_runs(q)
    }

    fn run(&self, run_id: &str) -> std::result::Result<Option<RunSummary>, StatsError> {
        self.count(&[run_id.to_string()]);
        self.inner.run(run_id)
    }

    fn runs(
        &self,
        run_ids: &[String],
    ) -> std::result::Result<HashMap<String, RunSummary>, StatsError> {
        self.count(run_ids);
        self.inner.runs(run_ids)
    }

    fn steps(&self, run_id: &str) -> std::result::Result<Vec<WorkflowRunStep>, StatsError> {
        self.inner.steps(run_id)
    }

    fn children(&self, run_id: &str) -> std::result::Result<Vec<RunSummary>, StatsError> {
        self.inner.children(run_id)
    }

    fn children_of(
        &self,
        run_ids: &[String],
    ) -> std::result::Result<HashMap<String, Vec<RunSummary>>, StatsError> {
        self.inner.children_of(run_ids)
    }

    fn steps_of(
        &self,
        run_ids: &[String],
    ) -> std::result::Result<HashMap<String, Vec<WorkflowRunStep>>, StatsError> {
        self.inner.steps_of(run_ids)
    }

    fn waits(&self, run_ids: &[String]) -> std::result::Result<Vec<WaitRecord>, StatsError> {
        self.inner.waits(run_ids)
    }

    fn records_waits(&self) -> bool {
        self.inner.records_waits()
    }

    fn costs(&self, run_ids: &[String]) -> std::result::Result<HashMap<String, f64>, StatsError> {
        self.inner.costs(run_ids)
    }

    fn usage_holds(
        &self,
        pool: &PoolKey,
        span: Interval,
    ) -> std::result::Result<Vec<Interval>, StatsError> {
        self.inner.usage_holds(pool, span)
    }

    fn records_usage_holds(&self) -> bool {
        self.inner.records_usage_holds()
    }
}

#[test]
fn run_time_reads_each_runs_summary_once() {
    let conn = bare();
    queued_run(
        &conn,
        "inside",
        at("2026-12-24T21:00:00Z"),
        Some(at("2026-12-24T22:00:00Z")),
    );
    queued_run(
        &conn,
        "edge",
        at("2026-12-24T19:00:00Z"),
        Some(at("2026-12-24T20:30:00Z")),
    );
    queued_run(
        &conn,
        "old",
        at("2026-12-23T00:00:00Z"),
        Some(at("2026-12-23T01:00:00Z")),
    );
    queued_run(
        &conn,
        "gone",
        at("2026-12-24T22:00:00Z"),
        Some(at("2026-12-24T23:00:00Z")),
    );
    conn.execute_batch("PRAGMA foreign_keys = OFF;").unwrap();
    conn.execute("DELETE FROM workflow_runs WHERE id = 'run-gone'", [])
        .unwrap();

    let stores = Stores::on(&conn).unwrap();
    let rows = stores.rows(&conn).unwrap();
    let counting = CountingHistory::new(history(&stores).unwrap());
    let run_ms = run_time(&counting, &rows, Interval::new(at(SINCE), at(NOW)), at(NOW)).unwrap();

    for id in ["run-inside", "run-edge"] {
        assert_eq!(counting.asked(id), 1, "the summary of {id} is read once");
    }
    // 21:00 to 22:00, and 20:00 to 20:30.
    assert_eq!(run_ms, 90 * 60_000);
    assert_eq!(
        run_ms,
        recap_of(&conn, None).totals.run_ms,
        "the same answer"
    );
}
