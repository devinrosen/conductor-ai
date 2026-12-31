//! `conductor-base`'s migrations. The tests here are those that need the workflows' own part in
//! the migrations; the others are beside the migrations.

pub use conductor_base::db_base::migrations::*;

#[cfg(test)]
mod tests {
    use rusqlite::{params, Connection};

    use crate::db::migrations::{
        column_exists, read_schema_version, run, table_exists, LATEST_SCHEMA_VERSION,
    };

    fn table_sql(conn: &Connection, table: &str) -> String {
        conn.query_row(
            "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = ?1",
            [table],
            |r| r.get(0),
        )
        .unwrap()
    }

    const FIGURE_COLUMNS: [&str; 5] = [
        "tree_cost_usd",
        "active_duration_ms",
        "cost_percentile",
        "duration_percentile",
        "figures_ended_at",
    ];

    /// A database as version 103 left it.
    fn fixture_103() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        run(&conn).unwrap();
        conn.execute_batch(
            "DROP INDEX idx_workflow_runs_figures;
             DROP TABLE workflow_run_waits;
             DROP TABLE conductor_usage_waits;
             UPDATE _conductor_meta SET value = '103' WHERE key = 'schema_version';",
        )
        .unwrap();
        for column in FIGURE_COLUMNS {
            conn.execute_batch(&format!("ALTER TABLE workflow_runs DROP COLUMN {column}"))
                .unwrap();
        }
        conn
    }

    fn assert_schema_104(conn: &Connection) {
        for column in FIGURE_COLUMNS {
            assert!(
                column_exists(conn, "workflow_runs", column).unwrap(),
                "{column}"
            );
        }
        assert!(table_exists(conn, "workflow_run_waits").unwrap());
        assert_eq!(
            read_schema_version(conn).unwrap(),
            LATEST_SCHEMA_VERSION as i64
        );
    }

    #[test]
    fn test_migration_104_finishes_a_half_applied_run_and_is_idempotent() {
        const { assert!(LATEST_SCHEMA_VERSION >= 104) };
        let conn = fixture_103();
        conn.execute_batch("ALTER TABLE workflow_runs ADD COLUMN tree_cost_usd REAL;")
            .unwrap();
        run(&conn).expect("104 must add what is missing");
        assert_schema_104(&conn);

        let sql_before = table_sql(&conn, "workflow_runs");
        conn.execute(
            "UPDATE _conductor_meta SET value = '103' WHERE key = 'schema_version'",
            [],
        )
        .unwrap();
        run(&conn).expect("104 must tolerate the existing columns, table and indexes");
        assert_eq!(table_sql(&conn, "workflow_runs"), sql_before);
        assert_schema_104(&conn);
    }

    #[test]
    fn test_migration_104_fills_in_the_runs_of_the_last_30_days() {
        use crate::test_helpers::{insert_test_wf_run, insert_test_wf_step};
        let conn = fixture_103();
        // The real clock (#4448): the migration's backfill reads it to find the last 30 days.
        // The runs are days from that limit, so a clock set back by seconds changes nothing.
        let now = chrono::Utc::now();
        // A run that started `days` ago and took `minutes`.
        let add = |id: &str, days: i64, minutes: i64| {
            let start = now - chrono::Duration::days(days);
            let end = start + chrono::Duration::minutes(minutes);
            insert_test_wf_run(&conn, id, "wf", "completed", None);
            conn.execute(
                "UPDATE workflow_runs SET started_at = ?2, ended_at = ?3, \
                 parent_run_id = 'agent-' || id WHERE id = ?1",
                params![id, start.to_rfc3339(), end.to_rfc3339()],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO agent_runs (id, prompt, status, started_at, parent_run_id, \
                 cost_usd) VALUES ('a-' || ?1, 'p', 'completed', ?2, 'agent-' || ?1, ?3)",
                params![id, start.to_rfc3339(), minutes as f64],
            )
            .unwrap();
            start
        };
        // Older than 30 days, but the recent run is compared with them.
        for i in 1..=20 {
            add(&format!("old{i}"), 40, i);
        }
        // 70 minutes, an hour of them at a gate.
        let start = add("recent", 15, 70);
        insert_test_wf_step(
            &conn,
            "gate",
            "recent",
            "human_approval",
            "gate",
            "completed",
            0,
            &start.to_rfc3339(),
            None,
            None,
        );
        conn.execute(
            "UPDATE workflow_run_steps SET ended_at = ?1 WHERE id = 'gate'",
            [(start + chrono::Duration::hours(1)).to_rfc3339()],
        )
        .unwrap();
        add("ancient", 200, 5);
        // A row nobody can compute doesn't stop the migration.
        add("broken", 2, 5);
        conn.execute(
            "UPDATE workflow_runs SET ended_at = 'garbage' WHERE id = 'broken'",
            [],
        )
        .unwrap();

        run(&conn).unwrap();
        assert_schema_104(&conn);
        type Figures = (Option<f64>, Option<i64>, Option<f64>, Option<f64>);
        let figures = |id: &str| -> Figures {
            conn.query_row(
                "SELECT tree_cost_usd, active_duration_ms, cost_percentile, \
                        duration_percentile FROM workflow_runs WHERE id = ?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap()
        };
        // It cost more than all twenty. Nine of them took less than its 10 working minutes, and
        // the one that took as long counts half: 47.5, rounded.
        assert_eq!(
            figures("recent"),
            (Some(70.0), Some(10 * 60_000), Some(100.0), Some(48.0))
        );
        assert_eq!(figures("old3"), (Some(3.0), Some(3 * 60_000), None, None));
        assert_eq!(figures("ancient"), (None, None, None, None));
        assert_eq!(figures("broken").1, None);
    }
}
