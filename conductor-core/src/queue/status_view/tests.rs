use std::collections::HashMap;

use chrono::Duration;
use rusqlite::Connection;
use serde_json::Value;

use super::*;
use crate::queue::branch_suites::SuitesState;
use crate::queue::{self, QueueItem};
use crate::test_helpers::{create_test_conn, insert_test_repo, t0};
use crate::workflow::{RunningStep, WaitGateSummary};

/// Repos alpha and beta.
fn repos() -> (Connection, Config) {
    let conn = create_test_conn();
    insert_test_repo(&conn, "r1", "alpha", "/tmp/status-view-alpha");
    insert_test_repo(&conn, "r2", "beta", "/tmp/status-view-beta");
    (conn, Config::default())
}

/// The item `repo#n` onto `base` in `state`, with nothing it waits on.
fn entry(repo: &str, n: usize, base: &str, state: QueueState) -> StatusEntry {
    let mut e = StatusEntry {
        item: QueueItem {
            id: format!("item-{repo}-{n}"),
            repo_id: format!("id-{repo}"),
            repo_slug: repo.into(),
            ticket_id: format!("ticket-{repo}-{n}"),
            ticket_source_id: n.to_string(),
            ticket_title: format!("ticket {n}"),
            ticket_url: String::new(),
            base_branch: base.into(),
            workflow: "ticket-to-pr".into(),
            position: n as i64,
            state,
            workflow_run_id: None,
            worktree_id: None,
            pr_number: None,
            parked_reason: None,
            created_at: String::new(),
            updated_at: String::new(),
            merge_run_id: None,
            prepare_run_id: None,
            sign_off: None,
            parked_from: None,
            parked_on: None,
            resume_from_step: None,
            already_fixed: None,
            after: None,
            being_fixed: None,
            check: None,
            hold: None,
            hold_ended: None,
            transient_retry_at: None,
            fix_from_note: None,
            base_conflict: None,
            send_backs: Vec::new(),
            done_blockers: Vec::new(),
            handed_off: None,
            after_release: None,
            milestone_mismatch: None,
            finished_run: None,
            start_holds: Vec::new(),
        },
        waiting_on: vec![],
        blocker_warnings: vec![],
        waiting_gate: None,
        waiting_for_merge: None,
        waiting_for_slot: None,
        retry: None,
        waiting_after: None,
        person_request: None,
        wait: None,
        run_status: None,
        delayed_step: None,
        running_step: None,
        waiting_external: None,
        stuck_signs: Vec::new(),
        cost_usd: None,
        waiting_for_release: None,
        needs_conductor: None,
    };
    settle(&mut e);
    e
}

/// Work out the entry's person request from its item and gate, as a queue read does.
fn settle(e: &mut StatusEntry) {
    e.person_request = queue::person_request(
        &e.item,
        e.waiting_gate.as_ref(),
        None,
        e.retry.as_ref(),
        t0(),
    );
}

/// alpha and beta items on main and on release/1.0, each one open (pending) and one of every
/// finished state.
fn mixed() -> Vec<StatusEntry> {
    let mut entries = Vec::new();
    let mut n = 0;
    for repo in ["alpha", "beta"] {
        for base in ["main", "release/1.0"] {
            for state in [
                QueueState::Pending,
                QueueState::Merged,
                QueueState::Closed,
                QueueState::HandedOff,
                QueueState::Cancelled,
            ] {
                n += 1;
                entries.push(entry(repo, n, base, state));
            }
        }
    }
    entries
}

fn kept(conn: &Connection, config: &Config, filter: StatusFilter) -> Vec<(String, String, bool)> {
    let resolved = filter.resolve(conn, config).unwrap();
    let mut entries = mixed();
    let view = StatusView {
        filter: resolved,
        ..StatusView::default()
    };
    view.keep(&mut entries);
    entries
        .iter()
        .map(|e| {
            (
                e.item.repo_slug.clone(),
                e.item.base_branch.clone(),
                e.item.state.is_finished(),
            )
        })
        .collect()
}

fn filter(repos: &[&str], base: Option<&str>, open: bool) -> StatusFilter {
    StatusFilter {
        repos: repos.iter().map(|r| r.to_string()).collect(),
        base: base.map(str::to_string),
        open,
    }
}

#[test]
fn no_filter_keeps_every_item() {
    let (conn, config) = repos();
    assert_eq!(kept(&conn, &config, StatusFilter::default()).len(), 20);
}

#[test]
fn repo_keeps_only_that_repos_items_and_two_repos_keep_both() {
    let (conn, config) = repos();
    let alpha = kept(&conn, &config, filter(&["alpha"], None, false));
    assert_eq!(alpha.len(), 10);
    assert!(
        alpha.iter().all(|(repo, _, _)| repo == "alpha"),
        "{alpha:?}"
    );

    let both = kept(&conn, &config, filter(&["alpha", "beta"], None, false));
    assert_eq!(both.len(), 20);
    // Naming a repo twice keeps it once.
    let twice = kept(&conn, &config, filter(&["beta", "beta"], None, false));
    assert_eq!(twice.len(), 10);
    assert!(twice.iter().all(|(repo, _, _)| repo == "beta"), "{twice:?}");
}

#[test]
fn base_keeps_only_that_bases_items() {
    let (conn, config) = repos();
    let release = kept(&conn, &config, filter(&[], Some("release/1.0"), false));
    assert_eq!(release.len(), 10);
    assert!(
        release.iter().all(|(_, base, _)| base == "release/1.0"),
        "{release:?}"
    );
}

#[test]
fn open_leaves_out_merged_closed_handed_off_and_cancelled_items() {
    let (conn, config) = repos();
    let open = kept(&conn, &config, filter(&[], None, true));
    assert_eq!(open.len(), 4);
    assert!(open.iter().all(|(_, _, finished)| !finished), "{open:?}");
}

#[test]
fn repo_base_and_open_together_keep_only_what_all_three_keep() {
    let (conn, config) = repos();
    let together = kept(&conn, &config, filter(&["beta"], Some("main"), true));
    assert_eq!(together, [("beta".to_string(), "main".to_string(), false)]);
    // Two of them.
    let two = kept(&conn, &config, filter(&["alpha"], Some("main"), false));
    assert_eq!(two.len(), 5);
    assert!(two.iter().all(|(r, b, _)| r == "alpha" && b == "main"));
}

#[test]
fn an_unknown_repo_is_an_error() {
    let (conn, config) = repos();
    let err = filter(&["alpha", "nope"], None, false)
        .resolve(&conn, &config)
        .unwrap_err()
        .to_string();
    assert!(err.contains("nope"), "{err}");
}

fn parts_json(
    conn: &Connection,
    view: &StatusView,
    entries: Vec<StatusEntry>,
    runner: &RunnerStatus,
) -> Value {
    let mode = WatchModeStatus::off();
    let handling = HashMap::new();
    let parts = StatusParts {
        runner,
        watch_mode: &mode,
        handling: &handling,
        agent_may: &HashMap::new(),
    };
    view.json(conn, entries, &parts, t0()).unwrap()
}

#[test]
fn a_base_with_no_items_gives_an_empty_list() {
    let (conn, config) = repos();
    let view = StatusView {
        filter: filter(&[], Some("release/9.9"), false)
            .resolve(&conn, &config)
            .unwrap(),
        ..Default::default()
    };
    let json = parts_json(&conn, &view, mixed(), &RunnerStatus::default());
    assert_eq!(json["items"], serde_json::json!([]));
    assert_eq!(json["in_flight"], false);
    let brief = StatusView {
        brief: true,
        ..view
    };
    let json = parts_json(&conn, &brief, mixed(), &RunnerStatus::default());
    assert_eq!(json["items"], serde_json::json!([]));
}

#[test]
fn without_options_the_json_is_the_full_status_with_every_item() {
    let (conn, _) = repos();
    let runner = RunnerStatus::default();
    let json = parts_json(&conn, &StatusView::default(), mixed(), &runner);
    let mut before = status_json_with(
        &mixed(),
        &runner,
        &WatchModeStatus::off(),
        &HashMap::new(),
        &HashMap::new(),
    );
    branch_suites::add_to_status_json(&conn, &mut before).unwrap();
    assert_eq!(json, before);
    assert_eq!(json["items"].as_array().unwrap().len(), 20);
}

#[test]
fn the_runner_and_the_watch_mode_are_in_every_json_form() {
    let (conn, config) = repos();
    queue::seed_runner(&conn, 1, "test-build", Duration::hours(1));
    let runner = queue::runner::runner_status(&conn).unwrap();
    for brief in [false, true] {
        let view = StatusView {
            filter: filter(&["alpha"], Some("main"), true)
                .resolve(&conn, &config)
                .unwrap(),
            brief,
            count_hidden: false,
        };
        let json = parts_json(&conn, &view, mixed(), &runner);
        assert_eq!(json["runner"], serde_json::to_value(&runner).unwrap());
        assert_eq!(
            json["watch_mode"],
            serde_json::to_value(WatchModeStatus::off()).unwrap()
        );
        assert_eq!(json["items"].as_array().unwrap().len(), 1, "{json}");
    }
}

#[test]
fn three_hundred_finished_and_five_open_give_five_brief_items_under_ten_kb() {
    let (conn, _) = repos();
    queue::seed_runner(&conn, 1, "test-build", Duration::hours(1));
    let runner = queue::runner::runner_status(&conn).unwrap();
    let finished = [
        QueueState::Merged,
        QueueState::Closed,
        QueueState::HandedOff,
        QueueState::Cancelled,
    ];
    let mut entries: Vec<StatusEntry> = (0..300)
        .map(|n| entry("alpha", n, "main", finished[n % finished.len()]))
        .collect();
    for n in 300..305 {
        let mut open = entry("alpha", n, "release/1.0", QueueState::Parked);
        open.item.parked_from = Some(queue::ParkedFrom::Run);
        open.item.parked_reason = Some(format!("step implement failed: {}", "x".repeat(400)));
        open.item.workflow_run_id = Some(format!("01RUN{n:021}"));
        open.item.pr_number = Some(n as i64);
        settle(&mut open);
        entries.push(open);
    }
    let view = StatusView {
        brief: true,
        ..Default::default()
    };
    let json = parts_json(&conn, &view, entries, &runner);
    let items = json["items"].as_array().unwrap();
    assert_eq!(items.len(), 5, "{json}");
    let text = serde_json::to_string_pretty(&json).unwrap();
    assert!(text.len() < 10 * 1024, "{} bytes: {text}", text.len());
    // Each item has exactly the brief fields.
    let mut keys: Vec<&str> = items[0]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        [
            "base_branch",
            "cost_usd",
            "needs_person",
            "pr",
            "reason",
            "run_id",
            "state",
            "step",
            "step_secs",
            "ticket"
        ]
    );
    assert_eq!(items[0]["ticket"], "alpha#300");
    assert_eq!(items[0]["state"], "failed");
    assert_eq!(items[0]["needs_person"], true);
    assert_eq!(items[0]["pr"], 300);
    let mut top: Vec<&str> = json
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    top.sort_unstable();
    assert_eq!(top, ["in_flight", "items", "runner", "watch_mode"]);
}

#[test]
fn a_long_reason_is_one_line_cut_to_120_characters() {
    let mut parked = entry("alpha", 1, "main", QueueState::Parked);
    parked.item.parked_from = Some(queue::ParkedFrom::Run);
    parked.item.parked_reason = Some(format!("first line\n\n  second   line {}", "é".repeat(300)));
    settle(&mut parked);
    let brief = BriefItem::of(&parked, t0());
    let reason = brief.reason.unwrap();
    assert_eq!(reason.chars().count(), BRIEF_REASON_MAX_CHARS, "{reason}");
    assert!(!reason.contains('\n'), "{reason}");
    assert!(reason.contains("first line second line"), "{reason}");
    assert!(reason.ends_with('…'), "{reason}");

    assert_eq!(one_line("short\ttext\n", 120), "short text");
}

#[test]
fn step_and_step_secs_come_from_the_running_step_or_the_gate() {
    let now = t0() + Duration::seconds(754);
    let mut running = entry("alpha", 1, "main", QueueState::Running);
    running.item.workflow_run_id = Some("RUN1".into());
    running.running_step = Some(RunningStep {
        id: "step1".into(),
        run_id: "RUN1".into(),
        workflow: "ticket-to-pr".into(),
        repo: None,
        name: "implement".into(),
        role: "actor".into(),
        started_at: crate::test_helpers::T0.into(),
        child_run_id: None,
        progress: None,
        last_output_at: None,
    });
    let brief = BriefItem::of(&running, now);
    assert_eq!(brief.step.as_deref(), Some("implement"));
    assert_eq!(brief.step_secs, Some(754));
    assert_eq!(brief.state, "running");
    assert_eq!(brief.step_text(), "implement 12m34s");

    let mut gated = entry("alpha", 2, "main", QueueState::Gated);
    gated.item.workflow_run_id = Some("RUN2".into());
    gated.waiting_gate = Some(WaitGateSummary {
        run_id: "RUN2".into(),
        workflow_name: "ticket-to-pr".into(),
        step_id: "gate1".into(),
        step_name: "human_review".into(),
        gate_type: "human_review".into(),
        prompt: Some("Check it,\nthen approve.".into()),
        timeout: None,
        options: vec![],
        plan_path: None,
        context: None,
        waiting_since: Some(crate::test_helpers::T0.into()),
    });
    settle(&mut gated);
    let brief = BriefItem::of(&gated, now);
    assert_eq!(brief.step.as_deref(), Some("human_review"));
    assert_eq!(brief.step_secs, Some(754));
    assert!(brief.needs_person);
    assert_eq!(brief.reason.as_deref(), Some("Check it, then approve."));

    let pending = BriefItem::of(&entry("alpha", 3, "main", QueueState::Pending), now);
    assert_eq!((pending.step.as_deref(), pending.step_secs), (None, None));
    assert_eq!(pending.step_text(), "-");
}

#[test]
fn the_count_of_hidden_finished_items_follows_the_scope() {
    let (conn, config) = repos();
    let view = StatusView {
        filter: filter(&["alpha"], None, true)
            .resolve(&conn, &config)
            .unwrap(),
        brief: false,
        count_hidden: true,
    };
    let json = parts_json(&conn, &view, mixed(), &RunnerStatus::default());
    assert_eq!(json["finished_hidden"], 8);
    assert_eq!(json["items"].as_array().unwrap().len(), 2);
}

#[test]
fn keep_drops_finished_items_in_brief_and_counts_them() {
    let (conn, config) = repos();
    let resolved = StatusFilter::default().resolve(&conn, &config).unwrap();
    let all = mixed();
    let finished = all.iter().filter(|e| e.item.state.is_finished()).count();
    assert!(finished > 0);
    let brief = StatusView {
        filter: resolved.clone(),
        brief: true,
        count_hidden: true,
    };
    let mut entries = all.clone();
    assert_eq!(brief.keep(&mut entries), finished);
    assert_eq!(entries.len(), all.len() - finished);
    let mut entries = all.clone();
    let full = StatusView {
        filter: resolved,
        ..StatusView::default()
    };
    assert_eq!(full.keep(&mut entries), 0);
    assert_eq!(entries.len(), all.len());
}

/// Store a device-suites state of `repo_id`'s `base`, changed by `change` from one whose last run
/// passed.
fn seed_base(conn: &Connection, repo_id: &str, base: &str, change: impl Fn(&mut SuitesState)) {
    let mut state = SuitesState {
        repo_id: repo_id.into(),
        base_branch: base.into(),
        last_good_sha: Some("abc1234".into()),
        last_good_kind: Some("passed".into()),
        last_result: Some("passed".into()),
        ..SuitesState::default()
    };
    change(&mut state);
    queue::seed_suites_state(conn, &state);
}

/// alpha's main held and beta's release/1.0 with a run going on, both current, and alpha's
/// release/1.0 with nothing to do.
fn bases_on_record(conn: &Connection) {
    seed_base(conn, "r1", "main", |s| {
        s.held_at = Some("2026-06-01T12:00:00Z".into())
    });
    seed_base(conn, "r1", "release/1.0", |_| {});
    seed_base(conn, "r2", "release/1.0", |s| s.run_id = Some("run".into()));
}

/// `repo base` of each entry of `branch_suites`; `None` when the key is left out.
fn suite_bases(json: &Value) -> Option<Vec<String>> {
    json.get("branch_suites").map(|rows| {
        rows.as_array()
            .unwrap()
            .iter()
            .map(|row| {
                format!(
                    "{} {}",
                    row["repo"].as_str().unwrap(),
                    row["base_branch"].as_str().unwrap()
                )
            })
            .collect()
    })
}

fn view_of(conn: &Connection, config: &Config, f: StatusFilter, brief: bool) -> StatusView {
    StatusView {
        filter: f.resolve(conn, config).unwrap(),
        brief,
        count_hidden: false,
    }
}

#[test]
fn brief_and_open_json_list_only_the_current_bases() {
    let (conn, config) = repos();
    bases_on_record(&conn);
    let runner = RunnerStatus::default();
    for (open, brief) in [(false, true), (true, false), (true, true)] {
        let view = view_of(&conn, &config, filter(&[], None, open), brief);
        assert_eq!(view.suites_shown(), SuitesShown::Current);
        let json = parts_json(&conn, &view, mixed(), &runner);
        assert_eq!(
            suite_bases(&json).unwrap(),
            ["alpha main", "beta release/1.0"],
            "open {open}, brief {brief}"
        );
    }
}

#[test]
fn brief_and_open_json_have_no_branch_suites_key_when_no_base_is_current() {
    let (conn, config) = repos();
    seed_base(&conn, "r1", "release/1.0", |_| {});
    seed_base(&conn, "r2", "release/0.9", |_| {});
    let runner = RunnerStatus::default();
    for (open, brief) in [(false, true), (true, false)] {
        let view = view_of(&conn, &config, filter(&[], None, open), brief);
        let json = parts_json(&conn, &view, mixed(), &runner);
        assert!(json.get("branch_suites").is_none(), "{json}");
    }
    // The full JSON still lists both.
    let json = parts_json(&conn, &StatusView::default(), mixed(), &runner);
    assert_eq!(
        suite_bases(&json).unwrap(),
        ["alpha release/1.0", "beta release/0.9"]
    );
}

#[test]
fn the_full_json_lists_every_base_with_the_same_fields_as_before() {
    let (conn, _) = repos();
    bases_on_record(&conn);
    let runner = RunnerStatus::default();
    let view = StatusView::default();
    assert_eq!(view.suites_shown(), SuitesShown::All);
    let json = parts_json(&conn, &view, mixed(), &runner);
    let mut before = status_json_with(
        &mixed(),
        &runner,
        &WatchModeStatus::off(),
        &HashMap::new(),
        &HashMap::new(),
    );
    branch_suites::add_to_status_json(&conn, &mut before).unwrap();
    assert_eq!(json, before);
    assert_eq!(
        json["branch_suites"],
        serde_json::to_value(branch_suites::status_rows(&conn).unwrap()).unwrap()
    );
    assert_eq!(
        suite_bases(&json).unwrap(),
        ["alpha main", "alpha release/1.0", "beta release/1.0"]
    );
}

#[test]
fn repo_and_base_narrow_the_bases_in_each_form() {
    let (conn, config) = repos();
    bases_on_record(&conn);
    let runner = RunnerStatus::default();
    let bases = |f: StatusFilter, brief: bool| {
        let view = view_of(&conn, &config, f, brief);
        suite_bases(&parts_json(&conn, &view, mixed(), &runner))
    };
    // Every base: the full JSON.
    assert_eq!(
        bases(filter(&["alpha"], None, false), false).unwrap(),
        ["alpha main", "alpha release/1.0"]
    );
    assert_eq!(
        bases(filter(&[], Some("release/1.0"), false), false).unwrap(),
        ["alpha release/1.0", "beta release/1.0"]
    );
    // Only the current ones: brief and open.
    for (open, brief) in [(false, true), (true, false)] {
        assert_eq!(
            bases(filter(&["alpha"], None, open), brief).unwrap(),
            ["alpha main"]
        );
        assert_eq!(
            bases(filter(&[], Some("release/1.0"), open), brief).unwrap(),
            ["beta release/1.0"]
        );
        assert_eq!(
            bases(filter(&["alpha"], Some("release/1.0"), open), brief),
            None
        );
    }
    // The text form's rows and count follow the scope too.
    let scoped = filter(&["alpha"], None, false)
        .resolve(&conn, &config)
        .unwrap();
    let rows = scoped.suite_rows(&conn, SuitesShown::Current).unwrap();
    assert_eq!(rows.rows.len(), 1);
    assert_eq!(rows.left_out, 1);
    let rows = scoped.suite_rows(&conn, SuitesShown::All).unwrap();
    assert_eq!(rows.rows.len(), 2);
    assert_eq!(rows.left_out, 0);
}
