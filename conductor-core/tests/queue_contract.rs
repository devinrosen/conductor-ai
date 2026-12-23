//! The payloads of the `queue.*` notifications, as a hook receives them (#4017), and the list of
//! the queue's pools (#4038), which the CLI, the MCP tool and the web API are also compared with.
//!
//! `conductor-cli`'s `queue_host` tests compare what the runner's host sends for the same
//! scenarios with the same golden files. See *Queue contract goldens* in `docs/development.md`.
#![cfg(unix)]

use std::path::Path;
use std::sync::Arc;

use conductor_core::config::Config;
use conductor_core::notify::{
    fire_queue_empty, fire_queue_item_parked, fire_queue_items_not_ready, NotReadyTicket,
    QueueEmptyArgs, QueueNotReadyArgs, QueueParkedArgs, SqliteDedupStore,
};
use conductor_core::queue::pools;
use conductor_core::test_helpers::golden::{assert_every_field_seen, Goldens};
use conductor_core::test_helpers::open_test_db_file;
use conductor_core::test_helpers::queue_fixture as fx;

conductor_core::isolate_test_home!();

fn dedup(db: &Path) -> Arc<SqliteDedupStore> {
    Arc::new(SqliteDedupStore::new(db.to_path_buf()))
}

#[test]
fn queue_notification_payloads() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("conductor.db");
    let conn = open_test_db_file(&db);
    let fixture = fx::seed(&conn);
    let hook = fx::HookCapture::new();
    let config = &hook.config;
    let mut goldens = Goldens::new(env!("CARGO_MANIFEST_DIR"), "queue_contract");
    goldens.know(&fixture.names);

    for s in fx::park_scenarios(&conn, &fixture) {
        fire_queue_item_parked(
            &conn,
            &config.notifications,
            config.notify_hooks(),
            dedup(&db),
            s.golden,
            &QueueParkedArgs {
                repo_slug: &s.item.repo_slug,
                ticket: &s.item.ticket_source_id,
                ticket_url: &s.item.ticket_url,
                pr_number: s.item.pr_number,
                pr_url: s.pr_url.as_deref(),
                reason: s.reason(),
                kind: &s.kind,
                merge_run_id: s.item.merge_run_id.as_deref(),
                run_id: s.run_id.as_deref(),
                failed_step: s.failed_step,
                dependents: &s.dependents,
            },
        );
        goldens.check(
            s.golden,
            &format!("queue.item_parked ({})", s.golden),
            &hook.take(),
        );
    }

    let tickets = [NotReadyTicket {
        label: "alpha#19".into(),
        url: "https://example.test/alpha/issues/19".into(),
        questions: "Which repos does this cover?\nIs a migration allowed?".into(),
    }];
    fire_queue_items_not_ready(
        &conn,
        &config.notifications,
        config.notify_hooks(),
        dedup(&db),
        "not-ready",
        &QueueNotReadyArgs { tickets: &tickets },
    );
    goldens.check("items-not-ready", "queue.items_not_ready", &hook.take());

    let summary = fx::empty_summary();
    fire_queue_empty(
        &conn,
        &config.notifications,
        config.notify_hooks(),
        dedup(&db),
        &summary.dedup_key,
        &QueueEmptyArgs {
            merged: summary.merged,
            closed: summary.closed,
            parked: summary.parked,
            cancelled: summary.cancelled,
            parked_tickets: &summary.parked_tickets,
            failed: &summary.buckets.failed,
            needs_sign_off: &summary.buckets.needs_sign_off,
            waiting: &summary.buckets.waiting,
            already_fixed: &summary.buckets.already_fixed,
        },
    );
    goldens.check("empty", "queue.empty", &hook.take());
    goldens.finish();
}

#[test]
fn queue_pools() {
    let dir = tempfile::tempdir().unwrap();
    let conn = open_test_db_file(&dir.path().join("conductor.db"));
    let fixture = fx::seed(&conn);
    fx::pools(&conn, &fixture);
    let mut goldens = Goldens::new(env!("CARGO_MANIFEST_DIR"), "queue_contract");
    goldens.know(&fixture.names);

    let ops = pools::open_pools_of(&conn).unwrap();
    let list = pools::list_pools(&ops, chrono::Utc::now()).unwrap();
    let mut list = serde_json::to_value(&list).unwrap();
    // The running steps in no pool (#4189) have tests of their own; the golden is runkon's list.
    let unpooled = list.as_object_mut().unwrap().remove("unpooled");
    assert_eq!(unpooled, Some(serde_json::json!([])));
    goldens.check("pools", "the queue's pools", &list);
    goldens.finish();
    assert_every_field_seen("the queue's pools", &[&list], &[]);
}

#[test]
fn pool_assignments() {
    let dir = tempfile::tempdir().unwrap();
    let conn = open_test_db_file(&dir.path().join("conductor.db"));
    let fixture = fx::seed(&conn);
    fx::pools(&conn, &fixture);
    fx::assignments(&conn);
    let mut goldens = Goldens::new(env!("CARGO_MANIFEST_DIR"), "queue_contract");

    let queue = Config::default().queue;
    let overview = pools::pool_overview(&conn, &queue, chrono::Utc::now()).unwrap();
    let mut overview = serde_json::to_value(&overview).unwrap();
    assert!(overview["pools"].is_array(), "the pools are beside them");
    assert!(overview["unpooled"].is_array(), "and the steps in no pool");
    assert!(
        overview["waiter_ranks"].is_array(),
        "and where each waiter stands"
    );
    overview.as_object_mut().unwrap().remove("pools");
    overview.as_object_mut().unwrap().remove("unpooled");
    overview.as_object_mut().unwrap().remove("waiter_ranks");
    goldens.check("pool-assignments", "the pools' workflows", &overview);
    goldens.finish();
    assert_every_field_seen("the pools' workflows", &[&overview], &[]);
}
