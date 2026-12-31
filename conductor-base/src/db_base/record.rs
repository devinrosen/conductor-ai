//! Opt-in record of the SQL this process runs, for the query plan check (`db::query_plan`).
//!
//! Set `CONDUCTOR_SQL_RECORD_DIR=<absolute folder>` for a test run. Each process then creates one
//! file in that folder, at its first statement, and writes each distinct statement to it once, as
//! a line holding one JSON string. The SQL has its placeholders, never the bound values. When the
//! variable is unset or empty, no file is made. `runkon-sql-check` does the recording.
//!
//! Only builds with the `test-helpers` feature record. The `conductor` binary that the CLI's tests
//! start is one, so its SQL is recorded too; an installed one ignores the variable. How to run the
//! check: docs/development.md, "Query plan check".

use rusqlite::Connection;

/// The variable that names the folder.
#[cfg(feature = "test-helpers")]
pub(crate) const DIR_VAR: &str = "CONDUCTOR_SQL_RECORD_DIR";

/// Record what `conn` runs from now on, when `CONDUCTOR_SQL_RECORD_DIR` is set. Call it after the
/// migrations, so that their SQL isn't recorded.
///
/// rusqlite has one profile callback per connection, so this one also calls the statement count's,
/// which calls the trace's (a no-op when it is off).
#[cfg(feature = "test-helpers")]
pub(crate) fn install(conn: &mut Connection) {
    runkon_sql_check::record_beside(conn, DIR_VAR, super::statements::on_profile);
}

/// Without `test-helpers` nothing is recorded.
#[cfg(not(feature = "test-helpers"))]
pub(crate) fn install(_conn: &mut Connection) {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_helpers;
    use std::path::{Path, PathBuf};

    const CHILD: &str = "CONDUCTOR_TEST_SQL_RECORD_CHILD";

    /// Runs in the child processes of the tests below: the variable is read once per process.
    #[test]
    fn child_runs_statements() {
        if std::env::var_os(CHILD).is_none() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("conductor.db");
        let count = |conn: &Connection, sql: &str| -> i64 {
            conn.query_row(sql, [], |r| r.get(0)).unwrap()
        };
        let migrated = crate::db::open_database(&path).unwrap();
        count(&migrated, "SELECT COUNT(*) FROM repos WHERE slug = 'open'");
        count(&migrated, "SELECT COUNT(*) FROM repos WHERE slug = 'open'");
        let compat = crate::db::open_database_compat(&path).unwrap();
        count(&compat, "SELECT COUNT(*) FROM repos WHERE slug = 'compat'");
        let read_only = crate::db::open_database_read_only(&path).unwrap().unwrap();
        count(
            &read_only,
            "SELECT COUNT(*) FROM repos WHERE slug = 'read only'",
        );
        let memory = test_helpers::create_test_conn();
        count(&memory, "SELECT COUNT(*) FROM repos WHERE slug = 'memory'");
        // The same statement on another connection is still written once.
        count(&memory, "SELECT COUNT(*) FROM repos WHERE slug = 'open'");
        let (_db, file) = test_helpers::create_file_test_db();
        count(&file, "SELECT COUNT(*) FROM repos WHERE slug = 'file'");
    }

    /// Run [`child_runs_statements`] in a process of its own, with `cwd` as its folder and the
    /// variable set to `record_dir`.
    fn run_child(cwd: &Path, record_dir: Option<&Path>) {
        let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
        cmd.args(["--exact", "db_base::record::tests::child_runs_statements"])
            .env(CHILD, "1")
            .current_dir(cwd);
        match record_dir {
            Some(dir) => cmd.env(DIR_VAR, dir),
            None => cmd.env_remove(DIR_VAR),
        };
        let out = cmd.output().unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success() && stdout.contains("1 passed"),
            "stdout: {stdout}\nstderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn files(dir: &Path) -> Vec<PathBuf> {
        std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect()
    }

    #[test]
    fn each_statement_is_written_once_without_the_migrations() {
        let cwd = tempfile::tempdir().unwrap();
        let records = tempfile::tempdir().unwrap();
        run_child(cwd.path(), Some(records.path()));

        let files = files(records.path());
        assert_eq!(files.len(), 1, "one file per process: {files:?}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&files[0]).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        let statements: Vec<String> = std::fs::read_to_string(&files[0])
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        for slug in ["open", "compat", "read only", "memory", "file"] {
            let sql = format!("SELECT COUNT(*) FROM repos WHERE slug = '{slug}'");
            let times = statements.iter().filter(|s| **s == sql).count();
            assert_eq!(times, 1, "{sql}: {statements:?}");
        }
        assert!(
            !statements
                .iter()
                .any(|s| s.contains("CREATE TABLE") || s.contains("_conductor_meta")),
            "the migrations' SQL was recorded: {statements:?}"
        );
    }

    #[test]
    fn nothing_is_written_without_the_variable() {
        for value in [None, Some(Path::new(""))] {
            let cwd = tempfile::tempdir().unwrap();
            run_child(cwd.path(), value);
            assert_eq!(files(cwd.path()), Vec::<PathBuf>::new(), "{value:?}");
        }
    }
}
