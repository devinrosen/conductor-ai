use std::sync::Mutex;

use super::*;
use crate::notify::{
    detect_workflow_terminal_transitions, fire_workflow_notification, NotificationCtx,
    WorkflowNotificationArgs,
};
use crate::queue::watch::watchers;
use crate::queue::watch::WatchModeTable;
use crate::queue::Actor;
use crate::test_helpers::{let_agents_act, setup_db, t0, TestDb};
use crate::waits::parse_since;
use crate::waits::test_support::{gate, queue_item, run};

/// The PID of the agent's `queue wait` in these tests, which is alive.
const WAIT_PID: u32 = 7;

fn alive(pid: u32) -> bool {
    pid == WAIT_PID
}

#[derive(Default)]
struct RecordingStore(Mutex<Vec<(String, String)>>);

impl DedupStore for RecordingStore {
    fn try_claim(&self, entity_id: &str, event_type: &str) -> runkon_notify::Result<bool> {
        let mut g = self.0.lock().unwrap();
        let k = (entity_id.to_string(), event_type.to_string());
        if g.contains(&k) {
            Ok(false)
        } else {
            g.push(k);
            Ok(true)
        }
    }
}

impl RecordingStore {
    fn types(&self) -> Vec<String> {
        self.0
            .lock()
            .unwrap()
            .iter()
            .map(|(_, t)| t.clone())
            .collect()
    }
}

/// Notifications on, and the mode `night` with `notify` when given.
fn config(notify: Option<NotifyMode>) -> Config {
    let mut config = Config::default();
    config.notifications.enabled = true;
    if let Some(notify) = notify {
        config.queue.watch_modes.insert(
            "night".into(),
            WatchModeTable {
                notify: Some(notify),
                ..WatchModeTable::default()
            },
        );
    }
    config
}

fn notifier() -> NeedsYouNotifier {
    NeedsYouNotifier::new().with_min_interval(Duration::zero())
}

/// A second request: a failed item of repo `r1`.
fn park_second_item(conn: &Connection) {
    let failed = crate::queue::insert_item(conn, "r1", "2");
    crate::queue::park_item(
        conn,
        &failed,
        "boom",
        crate::queue::ParkedFrom::Run,
        None,
        None,
        None,
    )
    .unwrap();
}

/// A queue item of repo `r1` that waits at ticket-to-pr's plan gate `g1-gate`, which `night` lets
/// an agent answer, in `night`. Returns the item's ID and when the gate began to wait.
fn gated_item(conn: &Connection, config: &Config) -> (String, DateTime<Utc>, tempfile::TempDir) {
    run(conn, "g1", "ticket-to-pr", "waiting", None);
    gate(conn, "g1-gate", "g1", "human_review", "waiting");
    let item = queue_item(conn, "1", "gated", Some("g1"), None);
    let checkout = tempfile::tempdir().unwrap();
    let_agents_act(conn, "r1", checkout.path());
    // `let_agents_act` sets the built-in `night`; set it again with this config's tables.
    crate::queue::watch::modes::store_mode(conn, &config.watch_modes(), "night", None, t0())
        .unwrap();
    let needs = crate::needs_you::needs_you_at(conn, config, t0(), &alive).unwrap();
    let entry = needs
        .requests
        .iter()
        .find(|e| e.request.subject == Subject::QueueItem { id: item.clone() })
        .expect("the gated item asks");
    let since = parse_since(&entry.request.since).unwrap();
    (item, since, checkout)
}

/// An agent's `queue wait` on every repo, from `at`, ignoring `ignored`.
fn agent_wait(conn: &Connection, at: DateTime<Utc>, ignored: &[String]) -> String {
    watchers::start(conn, Actor::Agent, WAIT_PID, &[], ignored, at).unwrap()
}

fn answer_gate(conn: &Connection) {
    crate::waits::test_support::answer_gate(conn, "g1-gate", "g1");
}

fn poll(
    n: &mut NeedsYouNotifier,
    conn: &Connection,
    config: &Config,
    store: &Arc<RecordingStore>,
    now: DateTime<Utc>,
) -> Vec<NeedsYouFired> {
    n.poll_with(
        conn,
        config,
        NotifyHooks::none(),
        store.clone(),
        now,
        &alive,
    )
}

fn minutes(at: DateTime<Utc>, n: i64) -> DateTime<Utc> {
    at + Duration::minutes(n)
}

fn waiting(key: &str, left_by_agent: bool) -> NeedsYouFired {
    NeedsYouFired {
        event: catalog::NEEDS_YOU_WAITING,
        key: key.into(),
        left_by_agent,
        count: None,
    }
}

fn done(key: &str, left_by_agent: bool) -> NeedsYouFired {
    NeedsYouFired {
        event: catalog::NEEDS_YOU_DONE,
        key: key.into(),
        left_by_agent,
        count: None,
    }
}

#[test]
fn a_gate_a_watching_agent_answers_in_time_fires_neither_event() {
    let conn = setup_db();
    let config = config(None);
    let (_, since, _checkout) = gated_item(&conn, &config);
    agent_wait(&conn, since, &[]);
    let store = Arc::new(RecordingStore::default());
    let mut n = notifier();
    for at in [1, 5, 10] {
        assert!(poll(&mut n, &conn, &config, &store, minutes(since, at)).is_empty());
    }
    answer_gate(&conn);
    for at in [11, 30] {
        assert!(poll(&mut n, &conn, &config, &store, minutes(since, at)).is_empty());
    }
    assert!(store.types().is_empty(), "{:?}", store.types());
}

#[test]
fn a_gate_the_agent_ignores_fires_waiting_once_with_left_by_agent() {
    let conn = setup_db();
    let config = config(None);
    let (item, since, _checkout) = gated_item(&conn, &config);
    agent_wait(&conn, since, &[item]);
    let store = Arc::new(RecordingStore::default());
    let mut n = notifier();
    assert_eq!(
        poll(&mut n, &conn, &config, &store, minutes(since, 1)),
        [waiting("gate|g1-gate", true)]
    );
    for at in [2, 20] {
        assert!(poll(&mut n, &conn, &config, &store, minutes(since, at)).is_empty());
    }
    assert_eq!(store.types(), [NEEDS_YOU_WAITING_EVENT_TYPE]);
}

#[test]
fn a_gate_the_agent_doesnt_answer_in_time_fires_waiting_once_with_left_by_agent() {
    let conn = setup_db();
    let config = config(None);
    let (_, since, _checkout) = gated_item(&conn, &config);
    agent_wait(&conn, since, &[]);
    let store = Arc::new(RecordingStore::default());
    let mut n = notifier();
    for at in [1, 14] {
        assert!(poll(&mut n, &conn, &config, &store, minutes(since, at)).is_empty());
    }
    assert_eq!(
        poll(&mut n, &conn, &config, &store, minutes(since, 15)),
        [waiting("gate|g1-gate", true)]
    );
    assert!(poll(&mut n, &conn, &config, &store, minutes(since, 16)).is_empty());
    // Answered: `needs_you.done`, once.
    answer_gate(&conn);
    assert_eq!(
        poll(&mut n, &conn, &config, &store, minutes(since, 17)),
        [done("gate|g1-gate", true)]
    );
    assert!(poll(&mut n, &conn, &config, &store, minutes(since, 18)).is_empty());
    assert_eq!(
        store.types(),
        [NEEDS_YOU_WAITING_EVENT_TYPE, NEEDS_YOU_DONE_EVENT_TYPE]
    );
}

#[test]
fn with_nobody_watching_the_gate_is_told_of_at_once_without_left_by_agent() {
    let conn = setup_db();
    let config = config(None);
    let (_, since, _checkout) = gated_item(&conn, &config);
    let store = Arc::new(RecordingStore::default());
    let mut n = notifier();
    assert_eq!(
        poll(&mut n, &conn, &config, &store, minutes(since, 1)),
        [waiting("gate|g1-gate", false)]
    );
}

#[test]
fn two_processes_and_a_restart_fire_each_event_once() {
    // The TUI and the server, each with its own connection.
    let (db, tui) = TestDb::open();
    let web = crate::db::open_database(db.path()).unwrap();
    crate::test_helpers::insert_test_repo(&tui, "r1", "test-repo", "/tmp/repo");
    let config = config(None);
    let (_, since, _checkout) = gated_item(&tui, &config);
    let store = Arc::new(RecordingStore::default());
    let (mut a, mut b) = (notifier(), notifier());
    let mut fired = Vec::new();
    for at in [1, 2, 3] {
        for (n, conn) in [(&mut a, &tui), (&mut b, &web)] {
            fired.extend(poll(n, conn, &config, &store, minutes(since, at)));
        }
    }
    assert_eq!(fired, [waiting("gate|g1-gate", false)]);
    // A process that starts again knows the notice from the database.
    let mut restarted = notifier();
    assert!(poll(&mut restarted, &web, &config, &store, minutes(since, 4)).is_empty());

    answer_gate(&tui);
    let mut fired = Vec::new();
    for at in [5, 6] {
        for (n, conn) in [(&mut a, &tui), (&mut b, &web), (&mut restarted, &web)] {
            fired.extend(poll(n, conn, &config, &store, minutes(since, at)));
        }
    }
    assert_eq!(fired, [done("gate|g1-gate", false)]);
    let mut again = notifier();
    assert!(poll(&mut again, &tui, &config, &store, minutes(since, 7)).is_empty());
    assert_eq!(
        store.types(),
        [NEEDS_YOU_WAITING_EVENT_TYPE, NEEDS_YOU_DONE_EVENT_TYPE]
    );
}

#[test]
fn notify_all_tells_of_a_request_in_an_agents_hands_at_once() {
    let conn = setup_db();
    let config = config(Some(NotifyMode::All));
    let (_, since, _checkout) = gated_item(&conn, &config);
    agent_wait(&conn, since, &[]);
    let needs = crate::needs_you::needs_you_at(&conn, &config, minutes(since, 1), &alive).unwrap();
    assert!(needs.requests.iter().any(|e| e.handling.in_agent_hands));
    let store = Arc::new(RecordingStore::default());
    let mut n = notifier();
    assert_eq!(
        poll(&mut n, &conn, &config, &store, minutes(since, 1)),
        [waiting("gate|g1-gate", false)]
    );
}

#[test]
fn notify_none_tells_of_nothing_and_its_end_gives_one_summary_with_the_count() {
    let conn = setup_db();
    let config = config(Some(NotifyMode::None));
    let (_, since, _checkout) = gated_item(&conn, &config);
    park_second_item(&conn);
    let store = Arc::new(RecordingStore::default());
    let mut n = notifier();
    // Nobody watches, so both are the person's, but `none` tells of nothing.
    for at in [1, 20, 60] {
        assert!(poll(&mut n, &conn, &config, &store, minutes(since, at)).is_empty());
    }
    // The mode ends.
    crate::queue::watch::modes::store_mode(
        &conn,
        &config.watch_modes(),
        "off",
        None,
        minutes(since, 61),
    )
    .unwrap();
    let mut other = notifier();
    let mut fired = poll(&mut n, &conn, &config, &store, minutes(since, 62));
    fired.extend(poll(&mut other, &conn, &config, &store, minutes(since, 62)));
    assert_eq!(
        fired,
        [NeedsYouFired {
            event: catalog::NEEDS_YOU_WAITING,
            key: "summary|night".into(),
            left_by_agent: false,
            count: Some(2),
        }]
    );
    // The requests it counted aren't told of again one by one.
    assert!(poll(&mut n, &conn, &config, &store, minutes(since, 63)).is_empty());
    assert_eq!(store.types(), [NEEDS_YOU_WAITING_EVENT_TYPE]);
    // Each gets its `needs_you.done`.
    answer_gate(&conn);
    assert_eq!(
        poll(&mut n, &conn, &config, &store, minutes(since, 64)),
        [done("gate|g1-gate", false)]
    );
}

#[test]
fn the_end_of_a_notify_none_mode_with_nothing_waiting_sends_nothing() {
    let conn = setup_db();
    let config = config(Some(NotifyMode::None));
    let modes = config.watch_modes();
    crate::queue::watch::modes::store_mode(&conn, &modes, "night", None, t0()).unwrap();
    let store = Arc::new(RecordingStore::default());
    let mut n = notifier();
    assert!(poll(&mut n, &conn, &config, &store, minutes(t0(), 1)).is_empty());
    crate::queue::watch::modes::store_mode(&conn, &modes, "off", None, minutes(t0(), 2)).unwrap();
    assert!(poll(&mut n, &conn, &config, &store, minutes(t0(), 3)).is_empty());
    assert!(store.types().is_empty());
}

#[test]
fn with_no_sink_nothing_is_read_or_fired() {
    let conn = setup_db();
    let mut config = config(None);
    let (_, since, _checkout) = gated_item(&conn, &config);
    config.notifications.enabled = false;
    let store = Arc::new(RecordingStore::default());
    let mut n = notifier();
    assert!(poll(&mut n, &conn, &config, &store, minutes(since, 1)).is_empty());
    let rows: i64 = conn
        .query_row("SELECT COUNT(*) FROM needs_you_notices", [], |r| r.get(0))
        .unwrap();
    assert_eq!(rows, 0);
}

#[test]
fn the_events_carry_the_requests_fields() {
    let entry = sample_entry("https://example.com/42", "run-1");
    let key = request_key(&entry);
    assert_eq!(key, "item|test-item-0000000000000000000|failed");
    let ev = needs_you_waiting_event(&entry, &key, "", t0());
    assert_eq!(ev.kind, "needs_you.waiting");
    assert_eq!(ev.fields["kind"], "failed");
    assert_eq!(ev.fields["label"], "test-repo#42");
    assert_eq!(ev.fields["repo"], "test-repo");
    assert_eq!(ev.fields["ticket"], "42");
    assert_eq!(ev.fields["run_id"], "run-1");
    assert_eq!(ev.fields["url"], "https://example.com/42");
    assert_eq!(ev.fields["left_by_agent"], "true");
    assert_eq!(ev.fields["title"], ev.title);
    assert!(ev.body.contains("An agent left it to you"), "{}", ev.body);
    let summary = needs_you_summary_event("night", 3, "", t0());
    assert_eq!(summary.fields["kind"], "summary");
    assert_eq!(summary.fields["count"], "3");
}

#[test]
fn a_notice_whose_stored_fields_cant_be_read_still_fires_done_with_its_key_and_kind() {
    let conn = setup_db();
    let config = config(None);
    let (_, since, _checkout) = gated_item(&conn, &config);
    let store = Arc::new(RecordingStore::default());
    let mut n = notifier();
    assert_eq!(
        poll(&mut n, &conn, &config, &store, minutes(since, 1)),
        [waiting("gate|g1-gate", false)]
    );
    conn.execute("UPDATE needs_you_notices SET fields = 'not json'", [])
        .unwrap();
    let open = open_notices(&conn).unwrap();
    assert_eq!(open.len(), 1);
    assert_eq!(open[0].fields["key"], "gate|g1-gate");
    assert_eq!(open[0].fields["kind"], open_kind(&conn));
    assert_eq!(open[0].fields["left_by_agent"], "false");
    answer_gate(&conn);
    assert_eq!(
        poll(&mut n, &conn, &config, &store, minutes(since, 2)),
        [done("gate|g1-gate", false)]
    );
}

fn open_kind(conn: &Connection) -> String {
    conn.query_row("SELECT kind FROM needs_you_notices", [], |r| r.get(0))
        .unwrap()
}

#[test]
fn the_last_mode_seen_is_kept_when_a_poll_fails_before_its_end_is_told_of() {
    let conn = setup_db();
    let config = config(Some(NotifyMode::None));
    let modes = config.watch_modes();
    crate::queue::watch::modes::store_mode(&conn, &modes, "night", None, t0()).unwrap();
    let store = Arc::new(RecordingStore::default());
    let mut n = notifier();
    assert!(poll(&mut n, &conn, &config, &store, minutes(t0(), 1)).is_empty());
    let before = read_last_mode(&conn).unwrap();
    crate::queue::watch::modes::store_mode(&conn, &modes, "off", None, minutes(t0(), 2)).unwrap();
    // The claim of the mode's end can't be written, so the poll fails.
    conn.execute_batch("ALTER TABLE notification_log RENAME TO notification_log_gone")
        .unwrap();
    assert!(poll(&mut n, &conn, &config, &store, minutes(t0(), 3)).is_empty());
    assert_eq!(read_last_mode(&conn).unwrap(), before);
    conn.execute_batch("ALTER TABLE notification_log_gone RENAME TO notification_log")
        .unwrap();
    // The next poll sees the mode end and records it.
    assert!(poll(&mut n, &conn, &config, &store, minutes(t0(), 4)).is_empty());
    assert_ne!(read_last_mode(&conn).unwrap(), before);
}

#[test]
fn a_claim_that_fails_partway_leaves_nothing_claimed_and_the_next_poll_fires_the_summary() {
    let conn = setup_db();
    let config = config(Some(NotifyMode::None));
    let (_, since, _checkout) = gated_item(&conn, &config);
    park_second_item(&conn);
    let store = Arc::new(RecordingStore::default());
    let mut n = notifier();
    assert!(poll(&mut n, &conn, &config, &store, minutes(since, 1)).is_empty());
    let before = read_last_mode(&conn).unwrap();
    crate::queue::watch::modes::store_mode(
        &conn,
        &config.watch_modes(),
        "off",
        None,
        minutes(since, 2),
    )
    .unwrap();
    // The claim of the gate's request can't be written, after the end and maybe another request
    // were claimed.
    conn.execute_batch(
        "CREATE TRIGGER no_gate_notice BEFORE INSERT ON needs_you_notices \
         WHEN NEW.key = 'gate|g1-gate' BEGIN SELECT RAISE(ABORT, 'no'); END",
    )
    .unwrap();
    assert!(poll(&mut n, &conn, &config, &store, minutes(since, 3)).is_empty());
    let count = |sql: &str| -> i64 { conn.query_row(sql, [], |r| r.get(0)).unwrap() };
    assert_eq!(count("SELECT COUNT(*) FROM needs_you_notices"), 0);
    assert_eq!(
        count(&format!(
            "SELECT COUNT(*) FROM notification_log WHERE event_type = '{MODE_END_CLAIM_TYPE}'"
        )),
        0
    );
    assert_eq!(read_last_mode(&conn).unwrap(), before);
    assert!(n.told.is_empty());
    assert!(store.types().is_empty());
    conn.execute_batch("DROP TRIGGER no_gate_notice").unwrap();
    // The next poll tells of the end, with the full count.
    assert_eq!(
        poll(&mut n, &conn, &config, &store, minutes(since, 4)),
        [NeedsYouFired {
            event: catalog::NEEDS_YOU_WAITING,
            key: "summary|night".into(),
            left_by_agent: false,
            count: Some(2),
        }]
    );
}

#[test]
fn kind_and_left_by_agent_are_kept_in_their_columns_only() {
    let conn = setup_db();
    let config = config(None);
    let (_, since, _checkout) = gated_item(&conn, &config);
    let store = Arc::new(RecordingStore::default());
    let mut n = notifier();
    assert_eq!(
        poll(&mut n, &conn, &config, &store, minutes(since, 1)),
        [waiting("gate|g1-gate", false)]
    );
    let stored: String = conn
        .query_row("SELECT fields FROM needs_you_notices", [], |r| r.get(0))
        .unwrap();
    let stored: BTreeMap<String, String> = serde_json::from_str(&stored).unwrap();
    for column in ["key", "kind", "left_by_agent"] {
        assert!(!stored.contains_key(column), "{column} is stored twice");
    }
    let open = open_notices(&conn).unwrap();
    assert_eq!(open[0].fields["kind"], open_kind(&conn));
    assert_eq!(open[0].fields["left_by_agent"], "false");
}

#[test]
fn a_held_base_branch_is_told_of_once_and_done_when_the_hold_ends() {
    let conn = setup_db();
    let config = config(None);
    // Two bases of one repo, each with its own notice (#4491).
    for base in ["main", "release/1"] {
        conn.execute(
            "INSERT INTO queue_branch_suites (repo_id, base_branch, held_at, held_sha) \
             VALUES ('r1', :base, :at, 'abc')",
            named_params! { ":base": base, ":at": rfc3339(t0()) },
        )
        .unwrap();
    }
    let store = Arc::new(RecordingStore::default());
    let mut n = notifier();
    let mut fired = poll(&mut n, &conn, &config, &store, minutes(t0(), 1));
    fired.sort_by(|a, b| a.key.cmp(&b.key));
    assert_eq!(
        fired,
        [
            waiting("branch|r1|main|branch_suites_failed", false),
            waiting("branch|r1|release/1|branch_suites_failed", false),
        ]
    );
    assert!(poll(&mut n, &conn, &config, &store, minutes(t0(), 2)).is_empty());
    conn.execute(
        "UPDATE queue_branch_suites SET held_at = NULL, held_sha = NULL WHERE base_branch = 'main'",
        [],
    )
    .unwrap();
    assert_eq!(
        poll(&mut n, &conn, &config, &store, minutes(t0(), 3)),
        [done("branch|r1|main|branch_suites_failed", false)]
    );
}

fn apns_only(config: &mut Config) {
    config.notifications.enabled = false;
    config.notifications.apns = Some(crate::config::ApnsConfig {
        key_path: "/nonexistent/AuthKey.p8".into(),
        key_id: "KEYID12345".into(),
        team_id: "TEAMID1234".into(),
        bundle_id: "com.example.conductor".into(),
    });
}

/// Apple push follows the notices, so with `[notifications.apns]` as the only sink the requests
/// are still told of (#4045).
#[test]
fn with_apple_push_as_the_only_sink_the_notices_are_written() {
    let conn = setup_db();
    let mut config = config(None);
    let (_, since, _checkout) = gated_item(&conn, &config);
    apns_only(&mut config);
    let store = Arc::new(RecordingStore::default());
    let mut n = notifier();
    assert_eq!(
        poll(&mut n, &conn, &config, &store, minutes(since, 1)),
        [waiting("gate|g1-gate", false)]
    );
    let open = open_notices_for_push(&conn).unwrap();
    assert_eq!(open.len(), 1);
    assert_eq!(open[0].key, "gate|g1-gate");
    assert_eq!(open[0].fields["kind"], open[0].kind);
    assert_eq!(open[0].fields["run_id"], "g1");
    assert!(open[0].fields.contains_key("title"));
    assert_eq!(open[0].done_at, None);
    assert!(has_notice(&conn, "gate|g1-gate").unwrap());
    assert!(!has_notice(&conn, "gate|other").unwrap());
}

#[test]
fn a_done_notice_is_read_for_push_once_it_is_done() {
    let conn = setup_db();
    let mut config = config(None);
    let (_, since, _checkout) = gated_item(&conn, &config);
    apns_only(&mut config);
    let store = Arc::new(RecordingStore::default());
    let mut n = notifier();
    poll(&mut n, &conn, &config, &store, minutes(since, 1));
    assert!(done_notices_since(&conn, since).unwrap().is_empty());
    answer_gate(&conn);
    assert_eq!(
        poll(&mut n, &conn, &config, &store, minutes(since, 2)),
        [done("gate|g1-gate", false)]
    );
    assert!(open_notices_for_push(&conn).unwrap().is_empty());
    let finished = done_notices_since(&conn, since).unwrap();
    assert_eq!(finished.len(), 1);
    assert_eq!(finished[0].key, "gate|g1-gate");
    assert!(finished[0].done_at.is_some());
    assert!(done_notices_since(&conn, minutes(since, 3))
        .unwrap()
        .is_empty());
}

#[test]
fn app_targets_name_the_request() {
    assert_eq!(
        app_target("item|Q1|failed", None),
        "conductor://queue/items/Q1"
    );
    assert_eq!(
        app_target("gate|S1", Some("R1")),
        "conductor://runs/R1/gates/S1"
    );
    assert_eq!(app_target("gate|S1", Some("")), APP_QUEUE_TARGET);
    assert_eq!(app_target("run|R1|failed", None), "conductor://runs/R1");
    assert_eq!(app_target("question|A1", None), "conductor://agent-runs/A1");
    assert_eq!(
        app_target("agent_run|A1|failed", None),
        "conductor://agent-runs/A1"
    );
    assert_eq!(
        app_target("script_wait|R1|2026-12-31T18:02:11Z", None),
        "conductor://runs/R1"
    );
    assert_eq!(app_target("summary|night", None), APP_QUEUE_TARGET);
    assert_eq!(app_target("", None), APP_QUEUE_TARGET);
}

/// A running queue item of repo `r1` whose run `q1` has the script step `s` that waits for a
/// person with `message`, since `since`.
fn script_waiting_item(conn: &Connection, message: &str, since: &str) -> String {
    run(conn, "q1", "ticket-to-pr", "running", None);
    let item = queue_item(conn, "1", "running", Some("q1"), None);
    crate::test_helpers::insert_test_wf_step(
        conn,
        "s",
        "q1",
        "verify",
        "script",
        "running",
        0,
        "2026-12-31T18:00:00Z",
        None,
        None,
    );
    set_script_wait(conn, message, since);
    item
}

/// Script step `s` waits for a person with `message`, as runkon writes it: the same wait sent
/// again keeps its `since`.
fn set_script_wait(conn: &Connection, message: &str, since: &str) {
    let wait = serde_json::json!({"kind": "person", "message": message, "since_at": since});
    conn.execute(
        "UPDATE workflow_run_steps SET script_wait = ?1 WHERE id = 's'",
        [wait.to_string()],
    )
    .unwrap();
}

fn clear_script_wait(conn: &Connection) {
    conn.execute(
        "UPDATE workflow_run_steps SET script_wait = NULL WHERE id = 's'",
        [],
    )
    .unwrap();
}

const FIRST_WAIT: &str = "2026-12-31T18:02:11Z";
const SECOND_WAIT: &str = "2026-12-31T18:05:00Z";

/// The `needs_you` events of a script wait in the polls at `at`: once for a wait, not again when
/// it is sent again, again for a new message, and done when it is cleared.
fn script_wait_events(conn: &Connection, config: &Config, at: DateTime<Utc>) {
    let store = Arc::new(RecordingStore::default());
    let mut n = notifier();
    let first = format!("script_wait|q1|{FIRST_WAIT}");
    let second = format!("script_wait|q1|{SECOND_WAIT}");
    assert_eq!(
        poll(&mut n, conn, config, &store, minutes(at, 1)),
        [waiting(&first, false)]
    );
    // The same wait sent again keeps its start.
    set_script_wait(conn, "Allow access in the dialog on this Mac", FIRST_WAIT);
    assert!(poll(&mut n, conn, config, &store, minutes(at, 2)).is_empty());
    assert!(poll(&mut n, conn, config, &store, minutes(at, 20)).is_empty());
    // A new message is a new wait.
    set_script_wait(conn, "Enter the password in the dialog", SECOND_WAIT);
    let fired = poll(&mut n, conn, config, &store, minutes(at, 21));
    assert_eq!(fired.len(), 2, "{fired:?}");
    assert!(fired.contains(&waiting(&second, false)), "{fired:?}");
    assert!(fired.contains(&done(&first, false)), "{fired:?}");
    // Over once the script clears it.
    clear_script_wait(conn);
    assert_eq!(
        poll(&mut n, conn, config, &store, minutes(at, 22)),
        [done(&second, false)]
    );
    assert!(poll(&mut n, conn, config, &store, minutes(at, 23)).is_empty());
}

#[test]
fn a_script_wait_fires_waiting_once_for_each_wait_and_done_when_it_is_over() {
    let conn = setup_db();
    let config = config(None);
    script_waiting_item(&conn, "Allow access in the dialog on this Mac", FIRST_WAIT);
    script_wait_events(&conn, &config, t0());
}

#[test]
fn a_script_wait_is_the_persons_at_once_also_when_agents_may_answer_gates() {
    let conn = setup_db();
    let config = config(None);
    script_waiting_item(&conn, "Allow access in the dialog on this Mac", FIRST_WAIT);
    // `night` lets an agent answer gates and retry, and an agent watches the queue.
    let checkout = tempfile::tempdir().unwrap();
    let_agents_act(&conn, "r1", checkout.path());
    crate::queue::watch::modes::store_mode(&conn, &config.watch_modes(), "night", None, t0())
        .unwrap();
    agent_wait(&conn, t0(), &[]);
    let needs = crate::needs_you::needs_you_at(&conn, &config, t0(), &alive).unwrap();
    let entry = needs
        .requests
        .iter()
        .find(|e| e.request.kind == PersonRequestKind::ScriptWait)
        .expect("the script wait asks");
    assert!(!entry.handling.in_agent_hands, "{:?}", entry.handling);
    script_wait_events(&conn, &config, t0());
}

#[test]
fn a_session_permission_fires_waiting_and_done_with_the_kind_permission() {
    let conn = setup_db();
    let config = config(None);
    let (run_id, _) = crate::test_helpers::make_session_permission_request(
        &conn,
        "s1",
        "/tmp/ws/feat-test",
        &t0().to_rfc3339(),
    );
    let key = format!("question|{run_id}");
    let store = Arc::new(RecordingStore::default());
    let mut n = notifier();
    assert_eq!(
        poll(&mut n, &conn, &config, &store, minutes(t0(), 1)),
        [waiting(&key, false)]
    );
    assert_eq!(open_kind(&conn), "permission");
    let open = open_notices(&conn).unwrap();
    assert_eq!(open[0].fields["kind"], "permission");
    assert_eq!(open[0].fields["key"], key);

    // The person allows the tool where the session runs, and the hook closes the request.
    let post = serde_json::json!({
        "hook_event_name": "PostToolUse",
        "session_id": "s1",
        "cwd": "/tmp/ws/feat-test",
        "tool_name": "Bash",
    });
    let env = crate::session::hook::HookEnv {
        attended: true,
        claude_pid: None,
        tmux_pane: None,
    };
    crate::session::hook::apply_hook_event(
        &conn,
        &crate::session::hook::HookEvent::from_payload(&post, env, minutes(t0(), 2).to_rfc3339()),
    )
    .unwrap();
    assert_eq!(
        poll(&mut n, &conn, &config, &store, minutes(t0(), 3)),
        [done(&key, false)]
    );
    let done_notices = done_notices_since(&conn, t0()).unwrap();
    assert_eq!(done_notices.len(), 1);
    assert_eq!(done_notices[0].kind, "permission");
}

/// Tell of every run that ended since the last call, as the TUI's and the server's pollers do.
fn tell_of_ended_runs(
    conn: &Connection,
    config: &Config,
    store: &Arc<RecordingStore>,
    seen: &mut std::collections::HashMap<String, crate::workflow::WorkflowRunStatus>,
    initialized: &mut bool,
) {
    let run = crate::workflow::get_workflow_run(conn, "release")
        .unwrap()
        .unwrap();
    let ctx = NotificationCtx {
        conn,
        config: &config.notifications,
        hooks: NotifyHooks::none(),
        dedup_store: store.clone(),
    };
    for t in detect_workflow_terminal_transitions(std::iter::once(&run), seen, initialized) {
        fire_workflow_notification(
            &ctx,
            &WorkflowNotificationArgs {
                run_id: &t.run_id,
                workflow_name: &t.workflow_name,
                target_label: t.target_label.as_deref(),
                succeeded: t.succeeded,
                parent_workflow_run_id: t.parent_workflow_run_id.as_deref(),
                repo_slug: &t.repo_slug,
                branch: &t.branch,
                duration_ms: t.duration_ms,
                ticket_url: None,
                error: t.error.as_deref(),
                repo_id: t.repo_id.as_deref(),
                worktree_id: t.worktree_id.as_deref(),
            },
        );
    }
}

/// A run that failed outside the queue is listed (#4637), but only `workflow_run.failed` tells of
/// it, once: no `needs_you.waiting`, no `needs_you.done`, and no place in a summary's count.
#[test]
fn a_failed_run_outside_the_queue_sends_workflow_run_failed_only() {
    let conn = setup_db();
    let config = config(Some(NotifyMode::None));
    let (_, since, _checkout) = gated_item(&conn, &config);
    run(&conn, "release", "release", "running", None);
    let store = Arc::new(RecordingStore::default());
    let mut n = notifier();
    let (mut seen, mut initialized) = (std::collections::HashMap::new(), false);
    tell_of_ended_runs(&conn, &config, &store, &mut seen, &mut initialized);
    assert!(poll(&mut n, &conn, &config, &store, minutes(since, 1)).is_empty());

    conn.execute(
        "UPDATE workflow_runs SET status = 'failed', error = 'boom' WHERE id = 'release'",
        [],
    )
    .unwrap();
    let ended = rfc3339(minutes(since, 2));
    crate::test_helpers::set_test_wf_run_times(&conn, "release", &ended, Some(&ended));
    let listed = |now: DateTime<Utc>| {
        crate::needs_you::needs_you_at(&conn, &config, now, &alive)
            .unwrap()
            .requests
            .iter()
            .any(is_failed_run)
    };
    assert!(listed(minutes(since, 3)));
    for at in [3, 4] {
        tell_of_ended_runs(&conn, &config, &store, &mut seen, &mut initialized);
        assert!(poll(&mut n, &conn, &config, &store, minutes(since, at)).is_empty());
    }
    assert_eq!(store.types(), ["failed"]);

    // The mode that tells of nothing ends: the summary counts the gate only.
    let table = config.watch_modes();
    crate::queue::watch::modes::store_mode(&conn, &table, "off", None, minutes(since, 5)).unwrap();
    let fired = poll(&mut n, &conn, &config, &store, minutes(since, 6));
    assert_eq!(fired.len(), 1, "{fired:?}");
    assert_eq!(fired[0].count, Some(1));

    // Dismissed, it is gone from the list, and nothing says so.
    crate::workflow::dismiss_run(&conn, "release", true).unwrap();
    assert!(!listed(minutes(since, 7)));
    assert!(poll(&mut n, &conn, &config, &store, minutes(since, 7)).is_empty());
    assert_eq!(store.types(), ["failed", NEEDS_YOU_WAITING_EVENT_TYPE]);
}
