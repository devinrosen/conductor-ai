//! The payload of each `queue.*` notification, compared with part 1's golden files (#4017),
//! which the live queue's are compared with too.
#![cfg(unix)]

use runkon_queue::SqliteQueueStore;

use super::*;
use crate::test_helpers::golden::Goldens;
use crate::test_helpers::queue_fixture as fx;

/// Part 1's fixture, copied into runkon's tables and announced by the host.
#[test]
fn the_notices_match_the_golden_payloads() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("conductor.db");
    let conn = open_test_db_file(&path);
    // The rows name runs and worktrees that don't exist.
    conn.pragma_update(None, "foreign_keys", "off").unwrap();
    let fixture = fx::seed(&conn);
    migrate_queue_to_runkon(&conn).unwrap();

    let hook = fx::HookCapture::new();
    let pools = InMemoryPoolStore::new(pool_specs(&hook.config.queue)).unwrap();
    let host = ConductorQueueHost::new(
        path.clone(),
        hook.config.clone(),
        Arc::new(SqliteQueueStore::open(&path).unwrap()),
        Arc::new(FakeLauncher {
            pools: Arc::new(pools),
            fake: Mutex::default(),
            base_check: Arc::default(),
        }),
        Box::new(FakeLookup(Arc::default())),
    );
    let view = |id: &str| {
        let item = host.get(&id.parse().unwrap()).unwrap().unwrap();
        host.view(&conn, &item).unwrap()
    };
    let mut goldens = Goldens::compare_only(env!("CARGO_MANIFEST_DIR"), "queue_contract");
    goldens.know(&fixture.names);

    for s in fx::park_scenarios(&conn, &fixture) {
        host.announce_park(
            &conn,
            &view(&s.item.id),
            s.reason(),
            s.run_id.as_deref(),
            s.failed_step,
            &s.dependents,
        );
        goldens.check(s.golden, "queue.item_parked from runkon", &hook.take());
    }
    let not_ready = view(fixture.item(fx::NOT_READY));
    host.announce_not_ready(&conn, &[not_ready], "key");
    goldens.check(
        "items-not-ready",
        "queue.items_not_ready from runkon",
        &hook.take(),
    );
    host.announce_empty(&conn, &fx::empty_summary());
    goldens.check("empty", "queue.empty from runkon", &hook.take());
    goldens.finish();
}

/// A park the runner makes says what the golden one does: the same fields, filled in from the
/// item and its run.
#[test]
fn a_park_the_runner_makes_names_its_run_step_pr_and_dependents() {
    let hook = fx::HookCapture::new();
    let mut config = hook.config.clone();
    config.queue.max_concurrent = 1;
    let f = Fixture::build(config);
    for n in ["1", "2", "3"] {
        f.add("alpha", n, "main", None);
    }
    f.block("alpha#1", "alpha#2");
    f.settle();
    let run = f.run_of(1);
    // alpha#3 starts then, so no notice of an empty queue follows.
    f.run_fails(1, "boom");

    let payload = hook.take();
    let field = |name: &str| payload[format!("RUNKON_NOTIFY_FIELD_{name}")].clone();
    assert_eq!(payload["RUNKON_NOTIFY_KIND"], "queue.item_parked");
    assert_eq!(field("KIND"), "failed");
    assert_eq!(field("REASON"), "failed at verify: boom");
    assert_eq!(field("FAILED_STEP"), "verify");
    assert_eq!(field("RUN_ID"), run.as_str());
    assert_eq!(field("PR_NUMBER"), "42");
    assert_eq!(field("DEPENDENTS"), "alpha#2");
    assert_eq!(field("SIGN_OFF_NEEDED"), "false");
}
