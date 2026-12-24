//! The query plan check of conductor's SQL: what `runkon-sql-check` needs to know about
//! conductor (#4339, #4340, #4349). The crate explains every statement that a test run recorded
//! ([`super::record`]) and fails on a plan that reads all of a big table, or searches one by a
//! broad column although the statement gives ids.
//!
//! The `check-query-plans` binary runs it. It opens in-memory databases only, never conductor's
//! own. How to use it, and what it doesn't see: docs/development.md, "Query plan check".

#[cfg(test)]
mod tests;

use std::path::Path;

use runkon_sql_check::CheckConfig;
use rusqlite::Connection;

/// The tables that grow with every run.
const BIG_TABLES: [&str; 4] = [
    "workflow_runs",
    "workflow_run_steps",
    "agent_runs",
    "agent_run_events",
];

/// Columns with few different values: an index that starts with one can match most of a table.
const BROAD_COLUMNS: [&str; 4] = ["status", "gate_type", "runtime", "workflow_name"];

/// The check's configuration for the workspace at `root`.
pub fn config(root: &Path) -> CheckConfig {
    CheckConfig::new(|| {
        let conn = Connection::open_in_memory()?;
        super::migrations::run(&conn)?;
        Ok(conn)
    })
    .big_tables(BIG_TABLES)
    .broad_columns(BROAD_COLUMNS)
    // A child table's rows are also found by the id of their run.
    .id_columns("workflow_run_steps", ["id", "workflow_run_id"])
    .id_columns("agent_run_events", ["id", "run_id"])
    .exceptions(root.join("conductor-core/query-plan-exceptions.toml"))
    .sources(root)
    .test_attribute("#[cfg(any(test, feature = \"test-helpers\"))]")
    .record_var(super::record::DIR_VAR)
}
