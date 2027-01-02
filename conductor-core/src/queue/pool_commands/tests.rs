use serde_json::json;

use super::*;
use crate::test_helpers::create_test_conn;

fn command(run: Option<&str>) -> PoolCommand {
    PoolCommand {
        program: "ui-test.sh".to_string(),
        purpose: None,
        run_id: run.map(str::to_string),
        step: run.map(|_| "implement".to_string()),
    }
}

fn now() -> DateTime<Utc> {
    "2027-01-01T10:00:00Z".parse().unwrap()
}

#[test]
fn only_a_process_gets_a_command_and_one_without_a_row_gets_null() {
    let conn = create_test_conn();
    record(&conn, "01KNOWN", &command(Some("run-1")), now()).unwrap();
    let mut list = json!({
        "pools": [
            {
                "key": "simulator",
                "holders": [
                    {"holder": {"kind": "process", "id": "01KNOWN", "label": "ui-test.sh"}},
                    {"holder": {"kind": "run", "run_id": "run-1", "step": "implement"}},
                ],
                "waiters": [
                    {"holder": {"kind": "process", "id": "01OLDER", "label": "ui-test.sh"}},
                    {"holder": {"kind": "queue_item", "item_id": "item-1", "phase": "run"}},
                ],
            },
            {"key": "empty"},
        ]
    });
    add_commands(&conn, &mut list).unwrap();
    let pool = &list["pools"][0];
    assert_eq!(
        pool["holders"][0]["command"],
        json!({"program": "ui-test.sh", "purpose": null, "run_id": "run-1", "step": "implement"})
    );
    assert!(pool["holders"][1].get("command").is_none(), "{pool}");
    assert_eq!(pool["waiters"][0].get("command"), Some(&Value::Null));
    assert!(pool["waiters"][1].get("command").is_none(), "{pool}");
}

#[test]
fn a_row_is_replaced_when_written_again_and_gone_when_forgotten() {
    let conn = create_test_conn();
    record(&conn, "01A", &command(None), now()).unwrap();
    record(&conn, "01A", &command(Some("run-1")), now()).unwrap();
    let found = commands_of(&conn, &["01A", "01B"]).unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(found["01A"], command(Some("run-1")));
    forget(&conn, "01A").unwrap();
    assert!(commands_of(&conn, &["01A"]).unwrap().is_empty());
    assert!(commands_of(&conn, &[]).unwrap().is_empty());
}

#[test]
fn a_database_without_the_table_has_no_commands() {
    let conn = Connection::open_in_memory().unwrap();
    assert!(commands_of(&conn, &["01A"]).unwrap().is_empty());
    let mut list = json!({"pools": [{"holders": [
        {"holder": {"kind": "process", "id": "01A", "label": "ui-test.sh"}},
    ]}]});
    add_commands(&conn, &mut list).unwrap();
    assert_eq!(list["pools"][0]["holders"][0]["command"], Value::Null);
}

#[test]
fn only_the_rows_of_holders_in_no_pool_and_older_than_the_lease_go() {
    let conn = create_test_conn();
    let old = now() - PLACE_LEASE - chrono::Duration::seconds(1);
    record(&conn, "01GONE", &command(None), old).unwrap();
    let fresh = now() - chrono::Duration::seconds(10);
    record(&conn, "01FRESH", &command(None), fresh).unwrap();
    assert_eq!(forget_gone(&conn, &[], now()).unwrap(), 1);
    assert!(commands_of(&conn, &["01GONE"]).unwrap().is_empty());
    assert_eq!(commands_of(&conn, &["01FRESH"]).unwrap().len(), 1);
}
