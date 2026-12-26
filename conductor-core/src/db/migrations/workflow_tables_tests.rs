//! Tests of migration 117 and of runkon-flow's migration after it (#4418).

use std::collections::BTreeMap;

use runkon_flow::traits::schema::FLOW_SCHEMA_VERSION;
use rusqlite::types::Value;
use rusqlite::Connection;

use super::*;
use crate::test_helpers::{database_of_0_46_1, TestDb};

/// runkon-flow's indexes, which migration 117 creates.
const RUNKON_INDEXES: [&str; 3] = [
    "idx_workflow_runs_status",
    "idx_workflow_runs_parent_workflow_run_id",
    "idx_steps_status_gate",
];

/// The rows of `table` by id, each as its columns by name.
fn rows(conn: &Connection, table: &str) -> BTreeMap<String, BTreeMap<String, Value>> {
    let mut stmt = conn.prepare(&format!("SELECT * FROM {table}")).unwrap();
    let names: Vec<String> = stmt.column_names().iter().map(|n| n.to_string()).collect();
    let rows = stmt
        .query_map([], |r| {
            let mut row = BTreeMap::new();
            for (i, name) in names.iter().enumerate() {
                row.insert(name.clone(), r.get::<_, Value>(i)?);
            }
            Ok(row)
        })
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    rows.into_iter()
        .map(|row| {
            let id = match &row["id"] {
                Value::Text(id) => id.clone(),
                other => panic!("{table}: id {other:?}"),
            };
            (id, row)
        })
        .collect()
}

/// The rows of every workflow table.
fn workflow_rows(conn: &Connection) -> Vec<BTreeMap<String, BTreeMap<String, Value>>> {
    WORKFLOW_TABLES.iter().map(|t| rows(conn, t)).collect()
}

/// The names of the indexes and triggers on `table` that have SQL, sorted.
fn dependents(conn: &Connection, table: &str, kind: &str) -> Vec<(String, String)> {
    let mut stmt = conn
        .prepare(
            "SELECT name, sql FROM sqlite_master WHERE tbl_name = ?1 AND type = ?2 \
             AND sql IS NOT NULL ORDER BY name",
        )
        .unwrap();
    stmt.query_map([table, kind], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

/// Every row of `sqlite_master`, sorted.
fn whole_schema(conn: &Connection) -> Vec<(String, String, Option<String>)> {
    let mut stmt = conn
        .prepare("SELECT type, name, sql FROM sqlite_master ORDER BY type, name")
        .unwrap();
    stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

fn flow_version(conn: &Connection) -> i64 {
    conn.query_row(
        "SELECT MAX(version) FROM runkon_flow_schema_versions",
        [],
        |r| r.get(0),
    )
    .unwrap()
}

fn fk_violations(conn: &Connection) -> i64 {
    conn.query_row("SELECT COUNT(*) FROM pragma_foreign_key_check", [], |r| {
        r.get(0)
    })
    .unwrap()
}

/// A trigger on each rebuilt table, as a host may have added.
const TEST_TRIGGERS: &str = "
    CREATE TRIGGER conductor_test_run_touched AFTER UPDATE OF status ON workflow_runs
    BEGIN SELECT 1; END;
    CREATE TRIGGER conductor_test_step_touched AFTER UPDATE OF status ON workflow_run_steps
    BEGIN SELECT 1; END;";

#[test]
fn a_database_of_0_46_1_keeps_its_rows_columns_triggers_and_indexes() {
    let db = TestDb::new();
    let (rows_before, columns_before, indexes_before, triggers_before) = {
        let conn = database_of_0_46_1(db.path());
        conn.execute_batch(TEST_TRIGGERS).unwrap();
        assert_eq!(read_schema_version(&conn).unwrap(), 116);
        let columns: Vec<Vec<String>> = WORKFLOW_TABLES
            .iter()
            .map(|t| column_names(&conn, t).unwrap())
            .collect();
        let indexes: Vec<_> = WORKFLOW_TABLES
            .iter()
            .flat_map(|t| dependents(&conn, t, "index"))
            .collect();
        let triggers: Vec<_> = WORKFLOW_TABLES
            .iter()
            .flat_map(|t| dependents(&conn, t, "trigger"))
            .collect();
        (workflow_rows(&conn), columns, indexes, triggers)
    };
    assert!(
        rows_before.iter().all(|r| !r.is_empty()),
        "the fixture has rows in every table"
    );
    assert_eq!(triggers_before.len(), 2);

    let conn = crate::db::open_database(db.path()).unwrap();

    assert_eq!(
        read_schema_version(&conn).unwrap(),
        i64::from(LATEST_SCHEMA_VERSION)
    );
    assert_eq!(flow_version(&conn), FLOW_SCHEMA_VERSION);
    // Every row, with every column it had, is unchanged.
    assert_eq!(workflow_rows(&conn), rows_before);
    for (table, before) in WORKFLOW_TABLES.iter().zip(&columns_before) {
        let after = column_names(&conn, table).unwrap();
        for column in before {
            assert!(after.contains(column), "{table}.{column} is gone");
        }
    }
    // The triggers and the indexes are kept, but for the two that runkon-flow's replace.
    let triggers_after: Vec<_> = WORKFLOW_TABLES
        .iter()
        .flat_map(|t| dependents(&conn, t, "trigger"))
        .collect();
    assert_eq!(triggers_after, triggers_before);
    let indexes_after: Vec<_> = WORKFLOW_TABLES
        .iter()
        .flat_map(|t| dependents(&conn, t, "index"))
        .collect();
    for (name, sql) in &indexes_before {
        if DUPLICATE_INDEXES.contains(&name.as_str()) {
            assert!(
                !indexes_after.iter().any(|(n, _)| n == name),
                "{name} stays"
            );
        } else {
            assert!(
                indexes_after.contains(&(name.clone(), sql.clone())),
                "{name} is gone"
            );
        }
    }
    for name in RUNKON_INDEXES {
        assert!(indexes_after.iter().any(|(n, _)| n == name), "no {name}");
    }
    assert_eq!(fk_violations(&conn), 0);
    // The CASCADE stays: deleting a run deletes its steps.
    conn.execute(
        "DELETE FROM workflow_runs WHERE id = '01MAPFIXTURECHILDRUN000001'",
        [],
    )
    .unwrap();
    let steps: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM workflow_run_steps \
             WHERE workflow_run_id = '01MAPFIXTURECHILDRUN000001'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(steps, 0);
}

/// The columns, foreign keys, whitespace-normalized table SQL (and so its `CHECK`s), indexes and
/// triggers of each workflow table.
#[allow(clippy::type_complexity)]
fn workflow_schema(
    conn: &Connection,
) -> Vec<(
    Vec<(String, String, bool, Option<String>, i64)>,
    Vec<(String, String, String, String)>,
    String,
    Vec<(String, String)>,
    Vec<(String, String)>,
)> {
    WORKFLOW_TABLES
        .iter()
        .map(|table| {
            let mut stmt = conn
                .prepare(
                    "SELECT name, type, \"notnull\", dflt_value, pk FROM pragma_table_xinfo(?1) \
                     ORDER BY cid",
                )
                .unwrap();
            let columns = stmt
                .query_map([table], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
                })
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap();
            let mut stmt = conn
                .prepare(
                    "SELECT \"table\", \"from\", \"to\", on_delete FROM pragma_foreign_key_list(?1) \
                     ORDER BY \"from\"",
                )
                .unwrap();
            let fks = stmt
                .query_map([table], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap();
            let sql: String = conn
                .query_row(
                    "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = ?1",
                    [table],
                    |r| r.get(0),
                )
                .unwrap();
            let sql = sql.split_whitespace().collect::<Vec<_>>().join(" ");
            (
                columns,
                fks,
                sql,
                dependents(conn, table, "index"),
                dependents(conn, table, "trigger"),
            )
        })
        .collect()
}

#[test]
fn a_new_and_an_upgraded_database_have_the_same_workflow_tables() {
    let new = Connection::open_in_memory().unwrap();
    run(&new).unwrap();
    let db = TestDb::new();
    drop(database_of_0_46_1(db.path()));
    let upgraded = crate::db::open_database(db.path()).unwrap();

    let new_schema = workflow_schema(&new);
    let upgraded_schema = workflow_schema(&upgraded);
    for (i, table) in WORKFLOW_TABLES.iter().enumerate() {
        assert_eq!(new_schema[i], upgraded_schema[i], "{table}");
    }
    // The rebuilt tables have runkon-flow's CHECKs and none on `trigger`.
    let runs = &new_schema[0].2;
    assert!(runs.contains("'cancelling','stopped')"), "{runs}");
    assert!(!runs.contains("CHECK (trigger"), "{runs}");
    let steps = &new_schema[1].2;
    assert!(steps.contains("'foreach','agent','loop')"), "{steps}");
}

/// What a runkon-flow with a newer schema than this build's might do: run the migration, add a
/// column and record the next version.
fn newer_flow(conn: &Connection) -> Result<()> {
    migrate_runkon_flow(conn)?;
    conn.execute_batch(&format!(
        "ALTER TABLE workflow_runs ADD COLUMN flow_only_col TEXT;
         INSERT INTO runkon_flow_schema_versions (version, description, applied_at)
             VALUES ({}, 'flow_only_col', '2031-01-01T00:00:00Z');",
        FLOW_SCHEMA_VERSION + 1
    ))?;
    Ok(())
}

const NEWER_FLOW: FlowStep = FlowStep {
    version: FLOW_SCHEMA_VERSION + 1,
    migrate: newer_flow,
};

/// A later conductor migration that needs the column only the newer runkon-flow adds.
fn index_flow_only_col(tx: &Connection) -> Result<()> {
    tx.execute_batch("CREATE INDEX conductor_idx_flow_only ON workflow_runs(flow_only_col);")?;
    Ok(())
}

const LATER: &[LaterMigration] = &[(LATEST_SCHEMA_VERSION + 1, index_flow_only_col)];

fn assert_migrated_in_order(conn: &Connection, what: &str) {
    assert_eq!(
        read_schema_version(conn).unwrap(),
        i64::from(LATEST_SCHEMA_VERSION + 1),
        "{what}"
    );
    assert_eq!(flow_version(conn), FLOW_SCHEMA_VERSION + 1, "{what}");
    assert!(
        column_exists(conn, "workflow_runs", "flow_only_col").unwrap(),
        "{what}"
    );
    let indexed: bool = conn
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE name = 'conductor_idx_flow_only')",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(indexed, "{what}");
}

#[test]
fn runkon_flow_migrates_after_117_and_before_a_later_conductor_migration() {
    let new = Connection::open_in_memory().unwrap();
    run_own_with(&new, &NEWER_FLOW, LATER).expect("a new database");
    assert_migrated_in_order(&new, "a new database");

    let db = TestDb::new();
    let upgraded = database_of_0_46_1(db.path());
    run_own_with(&upgraded, &NEWER_FLOW, LATER).expect("a database of 0.46.1");
    assert_migrated_in_order(&upgraded, "a database of 0.46.1");

    // A database already at 117 gets runkon-flow's migration before the later one.
    let at_117 = Connection::open_in_memory().unwrap();
    run_own_with(&at_117, &RUNKON_FLOW, &[]).unwrap();
    assert_eq!(read_schema_version(&at_117).unwrap(), 117);
    assert_eq!(flow_version(&at_117), FLOW_SCHEMA_VERSION);
    run_own_with(&at_117, &NEWER_FLOW, LATER).expect("a database at 117");
    assert_migrated_in_order(&at_117, "a database at 117");
}

#[test]
fn two_connections_that_open_an_old_database_at_once_migrate_it_once() {
    let db = TestDb::new();
    {
        let conn = database_of_0_46_1(db.path());
        conn.pragma_update(None, "journal_mode", "wal").unwrap();
    }
    let key = crate::db::connection_db_path(&Connection::open(db.path()).unwrap()).unwrap();
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
    let handles: Vec<_> = (0..2)
        .map(|_| {
            let path = db.path().to_path_buf();
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                barrier.wait();
                crate::db::open_database(&path).map(drop)
            })
        })
        .collect();
    for handle in handles {
        handle.join().unwrap().expect("each connection opens");
    }

    let conn = crate::db::open_database(db.path()).unwrap();
    assert_eq!(
        read_schema_version(&conn).unwrap(),
        i64::from(LATEST_SCHEMA_VERSION)
    );
    assert_eq!(flow_version(&conn), FLOW_SCHEMA_VERSION);
    assert_eq!(WORKFLOW_TABLE_REBUILDS.lock().unwrap().get(&key), Some(&1));
}

#[test]
fn an_error_in_the_rebuild_leaves_the_database_as_it_was() {
    let db = TestDb::new();
    let conn = database_of_0_46_1(db.path());
    conn.execute_batch(TEST_TRIGGERS).unwrap();
    conn.pragma_update(None, "foreign_keys", "on").unwrap();
    let schema_before = whole_schema(&conn);
    let rows_before = workflow_rows(&conn);

    let failing = format!(
        "{}\nINSERT INTO no_such_table VALUES (1);\n",
        include_str!("117_workflow_tables_runkon_shape.sql")
    );
    rebuild_workflow_tables_to(&conn, &failing).expect_err("the rebuild fails");

    assert_eq!(read_schema_version(&conn).unwrap(), 116);
    assert_eq!(whole_schema(&conn), schema_before);
    assert_eq!(workflow_rows(&conn), rows_before);
    for table in REBUILT_WORKFLOW_TABLES {
        assert!(!table_exists(&conn, &format!("{table}_new")).unwrap());
    }
    let fk: i64 = conn
        .pragma_query_value(None, "foreign_keys", |r| r.get(0))
        .unwrap();
    assert_eq!(fk, 1, "foreign keys are on again");
    let legacy: bool = conn
        .query_row("PRAGMA legacy_alter_table", [], |r| r.get(0))
        .unwrap();
    assert!(!legacy, "legacy_alter_table is off again");

    // Without the error the same database migrates.
    rebuild_workflow_tables(&conn).unwrap();
    assert_eq!(read_schema_version(&conn).unwrap(), 117);
    assert_eq!(workflow_rows(&conn), rows_before);
}

#[test]
fn a_step_with_the_role_agent_is_stored() {
    let conn = crate::test_helpers::create_test_conn();
    // No CHECK on `trigger` any more, and `parent_run_id` may be NULL.
    conn.execute(
        "INSERT INTO workflow_runs (id, workflow_name, trigger) VALUES ('w1', 'flow', 'runkon')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO workflow_run_steps (id, workflow_run_id, step_name, role, position) \
         VALUES ('s1', 'w1', 'implement', 'agent', 0)",
        [],
    )
    .expect("the role agent is stored");
    // The role a step gets without one is `agent`, as in runkon-flow's schema.
    conn.execute(
        "INSERT INTO workflow_run_steps (id, workflow_run_id) VALUES ('s2', 'w1')",
        [],
    )
    .expect("a step without a role is stored");
    let roles: Vec<String> = conn
        .prepare("SELECT role FROM workflow_run_steps ORDER BY id")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(roles, ["agent", "agent"]);
    assert!(conn
        .execute(
            "INSERT INTO workflow_run_steps (id, workflow_run_id, role) VALUES ('s3', 'w1', 'bogus')",
            [],
        )
        .is_err());
}
