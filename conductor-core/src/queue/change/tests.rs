use std::sync::{Arc, Mutex};

use runkon_ops::{ItemAction, ItemText, NoAdd, OpsHost, QueueOps, Refusal};
use runkon_queue::QueueItem as StoredQueueItem;

use super::*;
use crate::queue::ops::{runner_stores, StoredPayload};
use crate::queue::{insert_item, ParkedFrom};
use crate::test_helpers::{open_test_db_file, t0};

/// The numbers of the tickets in the queue, in its order.
fn order(conn: &Connection) -> Vec<String> {
    let items = list_items(conn).unwrap();
    items.into_iter().map(|i| i.ticket_source_id).collect()
}

/// A host that lets `write` change the queue between the read of an item and the removal.
struct Meanwhile<F>(F);

impl<F: Fn(&str) + Send + Sync> OpsHost<StoredPayload> for Meanwhile<F> {
    type ItemDetail = ();
    type AddRequest = NoAdd;

    fn item(&self, item: &StoredQueueItem<StoredPayload>) -> ItemText<()> {
        ItemText::new(item.id.to_string(), ())
    }

    fn may(
        &self,
        item: &StoredQueueItem<StoredPayload>,
        _: &ItemAction,
    ) -> std::result::Result<(), Refusal> {
        (self.0)(&item.id.to_string());
        Ok(())
    }
}

/// Remove `items` while `write` runs, and give the refusal's code.
fn remove_while(
    db: &std::path::Path,
    items: &[&str],
    write: impl Fn(&str) + Send + Sync,
) -> RefusalCode {
    let conn = Arc::new(Mutex::new(crate::db::open_database(db).unwrap()));
    let stores = runner_stores(&conn).unwrap();
    let ops = QueueOps::<StoredPayload, _>::new(stores, phases(), Meanwhile(write));
    let error = ops.remove(items, t0()).unwrap_err();
    error.refusal().unwrap().code
}

/// What was decided about an item holds only for the item as it was read.
#[test]
fn an_item_that_changed_since_it_was_read_keeps_the_others() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("conductor.db");
    let conn = open_test_db_file(&db);
    let one = insert_item(&conn, "r1", "1");
    let two = insert_item(&conn, "r1", "2");
    let both = [one.as_str(), two.as_str()];

    let code = remove_while(&db, &both, |id| {
        if id == two {
            let conn = crate::db::open_database(&db).unwrap();
            conn.execute(
                "UPDATE runkon_queue_items SET revision = revision + 1 WHERE id = ?1",
                [id],
            )
            .unwrap();
        }
    });
    assert_eq!(code, RefusalCode::ChangedMeanwhile);
    assert_eq!(order(&conn), ["1", "2"]);

    // A claim taken since isn't the one that was read, so it isn't ended.
    let code = remove_while(&db, &both, |id| {
        if id == one {
            let conn = crate::db::open_database(&db).unwrap();
            let stores = Stores::on(&conn).unwrap();
            let runner = runkon_queue::Claimant::agent("runner");
            let _claimed = runkon_queue::QueueStore::claim(
                &*stores.queue,
                &id.parse().unwrap(),
                &runner,
                chrono::Duration::hours(1),
                t0(),
            )
            .unwrap();
        }
    });
    assert_eq!(code, RefusalCode::ItemInFlight);
    assert_eq!(order(&conn), ["1", "2"]);
    let row = Stores::on(&conn).unwrap().row(&conn, &one).unwrap();
    assert!(row.unwrap().item.has_live_claim(t0()));
}

/// What the runner writes between the read and the retry isn't lost.
#[test]
fn a_retry_of_an_item_the_runner_wrote_since_is_refused() {
    let conn = crate::test_helpers::create_test_conn();
    let id = insert_item(&conn, "r1", "1");
    let from = ParkedFrom::Run;
    crate::queue::park_item(&conn, &id, "boom", from, None, None, None).unwrap();
    let seen = get_item(&conn, &id).unwrap();
    let later = t0() + chrono::Duration::seconds(1);
    crate::queue::edit_item_at(&conn, &id, later, |item| {
        item.parked_reason = Some("another reason".into());
    })
    .unwrap();
    let before = get_item(&conn, &id).unwrap();

    let error = retry_refusal(&conn, &seen);
    assert!(
        error.contains("changed while it was being retried"),
        "{error}"
    );
    assert_eq!(get_item(&conn, &id).unwrap(), before);
}

fn retry_refusal(conn: &Connection, seen: &QueueItem) -> String {
    struct NoClose;
    impl IssueCloser for NoClose {
        fn close_issue(&self, _: &str, _: &str, _: &str) -> Result<()> {
            panic!("closed an issue")
        }
    }
    retry_loaded(
        conn,
        seen,
        &RetryRequest::StartOver,
        &NoClose,
        Default::default(),
        chrono::Utc::now(),
        crate::queue::Actor::Person.into(),
    )
    .unwrap_err()
    .to_string()
}

#[test]
fn a_queued_ticket_is_skipped_and_an_unknown_anchor_adds_nothing() {
    let conn = crate::test_helpers::create_test_conn();
    insert_item(&conn, "r1", "1");
    let config = Config::default();
    let repo = find_repo(&conn, &config, "repo-r1").unwrap();
    let syncer = crate::tickets::TicketSyncer::new(&conn);
    syncer
        .upsert_tickets("r1", &[crate::test_helpers::make_ticket("2", "two")])
        .unwrap();
    let tickets: Vec<Ticket> = ["1", "2", "2"]
        .iter()
        .map(|n| syncer.get_by_source_id("r1", n).unwrap())
        .collect();

    let gone = QueuePlace::Anchor(crate::queue::QueueAnchor {
        item_id: crate::new_id(),
        label: "repo-r1#9".into(),
        placement: Placement::Before,
    });
    let error = add_items_at(&conn, &repo, &tickets, "main", "wf", true, Some(&gone));
    assert!(error.unwrap_err().to_string().contains("not found"));
    assert_eq!(order(&conn), ["1"]);

    let first = Some(&QueuePlace::First);
    let report = add_items_at(&conn, &repo, &tickets, "main", "wf", true, first).unwrap();
    assert_eq!(order(&conn), ["2", "1"]);
    assert_eq!(report.checking, ["repo-r1#2"]);
    let skipped: Vec<&str> = report.skipped.iter().map(|s| s.ticket.as_str()).collect();
    assert_eq!(skipped, ["repo-r1#1", "repo-r1#2"]);
}
