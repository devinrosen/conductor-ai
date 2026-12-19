//! What the host and the driver do when the queue can't be read, or a merge rule appears
//! between the driver's pass and the start.

use runkon_queue::QueueHost;

use super::*;

/// Make every read of a ticket's names fail, as a database that fails does.
fn break_tickets(conn: &Connection) {
    conn.execute_batch("ALTER TABLE tickets RENAME TO tickets_gone")
        .unwrap();
}

#[test]
fn a_database_failure_is_an_error_and_not_a_shorter_queue() {
    let f = Fixture::new(2);
    break_tickets(&f.conn);

    let failed = f.host.begin_poll(&f.conn, f.now.get());

    assert!(failed.is_err(), "{failed:?}");
}

#[test]
fn an_item_that_can_never_be_read_is_left_out() {
    let f = Fixture::new(2);
    f.edit(1, |p| p.ticket_id = "gone".into());

    f.host.begin_poll(&f.conn, f.now.get()).unwrap();

    let snapshot = f.host.snapshot(&f.conn).unwrap();
    let labels: Vec<String> = snapshot.views.iter().map(QueueItem::label).collect();
    assert_eq!(labels, ["alpha#2"]);
}

#[test]
fn merges_are_kept_for_base_checks_while_the_queue_cant_be_read() {
    let f = Fixture::new(1);
    let item = f.item(1);
    let id = f.id(1);
    f.host.state().merged.push(item);
    // What was read of the item is forgotten.
    f.host.saw(&QueueEvent::ItemDone {
        item: id,
        closed_by_person: false,
    });
    break_tickets(&f.conn);

    let failed = f.driver.borrow_mut().queue_merged(&f.conn);

    assert!(failed.is_err(), "{failed:?}");
    assert_eq!(f.host.state().merged.len(), 1);
}

/// The driver's pass hasn't flagged the item: only the runner polls.
#[test]
fn a_merge_a_rule_holds_never_starts_without_the_driver_flagging_it() {
    let f = Fixture::new(1);
    f.settle();
    f.pipeline_toml(HOLD_MAIN);
    f.finish_approved(1);

    for _ in 0..5 {
        f.free_ended_places();
        f.advance(1);
        f.driver
            .borrow()
            .runner()
            .poll_once(f.now.get())
            .unwrap();
    }

    assert_eq!(f.raw(1).payload.hold_merge, None);
    assert_eq!(f.state(1), QueueState::Approved);
    assert_eq!(f.merges(), Vec::<String>::new());

    // A rule that appears after `may_start` puts the start off.
    let phases = f.host.phases();
    let merge = phases.get(&super::super::item::MERGE_PHASE.into()).unwrap();
    let refused = f.host.prepare(&f.raw(1), merge);
    assert!(
        matches!(refused, Err(QueueError::Transient { .. })),
        "{refused:?}"
    );
}
