//! Opt-in record of the SQL this process runs, for the query plan check (`db::query_plan`).
//!
//! Set `CONDUCTOR_SQL_RECORD_DIR=<absolute folder>` for a test run. Each process then creates one
//! file in that folder, at its first statement, and writes each distinct statement to it once, as
//! a line holding one JSON string. The SQL has its placeholders, never the bound values. When the
//! variable is unset or empty, no callback is installed and no file is made.
//!
//! It is in the normal build, as [`super::trace`] is, because tests also run the `conductor`
//! binary. How to run the check: docs/development.md, "Query plan check".

use rusqlite::Connection;
use std::collections::HashSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::Duration;

const DIR_VAR: &str = "CONDUCTOR_SQL_RECORD_DIR";

struct Recorder {
    dir: PathBuf,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    seen: HashSet<String>,
    file: Option<std::fs::File>,
    /// The folder can't be written; the warning was printed.
    failed: bool,
}

static RECORDER: OnceLock<Option<Recorder>> = OnceLock::new();

fn recorder() -> Option<&'static Recorder> {
    RECORDER
        .get_or_init(|| {
            let dir = std::env::var_os(DIR_VAR).filter(|v| !v.is_empty())?;
            Some(Recorder {
                dir: dir.into(),
                state: Mutex::default(),
            })
        })
        .as_ref()
}

/// Create this process's file, readable by its owner only.
fn create_file(dir: &Path) -> std::io::Result<std::fs::File> {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let mut opts = std::fs::OpenOptions::new();
    opts.create_new(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(dir.join(format!("{}-{nanos}.jsonl", std::process::id())))
}

impl Recorder {
    /// Write `sql` unless this process already did. Each line is written at once, because tests
    /// kill child processes.
    fn record(&self, sql: &str) {
        // A blocking lock: a statement left out here would make its exception look stale.
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if state.failed || state.seen.contains(sql) {
            return;
        }
        state.seen.insert(sql.to_owned());
        if let Err(e) = self.write(&mut state, sql) {
            state.failed = true;
            // Not `eprintln!`: it panics when stderr is closed.
            let _ = writeln!(
                std::io::stderr(),
                "conductor: {DIR_VAR}: cannot write to {}: {e}",
                self.dir.display()
            );
        }
    }

    fn write(&self, state: &mut State, sql: &str) -> std::io::Result<()> {
        let mut line = serde_json::to_string(sql)?;
        line.push('\n');
        if state.file.is_none() {
            state.file = Some(create_file(&self.dir)?);
        }
        match state.file.as_mut() {
            Some(file) => file.write_all(line.as_bytes()),
            None => Ok(()),
        }
    }
}

/// rusqlite has one profile callback per connection, so this one also calls the trace's, which
/// does nothing when it is off.
fn on_profile(sql: &str, dur: Duration) {
    if let Some(recorder) = recorder() {
        recorder.record(sql);
    }
    super::trace::on_profile(sql, dur);
}

/// Record what `conn` runs from now on, when `CONDUCTOR_SQL_RECORD_DIR` is set. Call it after the
/// migrations, so that their SQL isn't recorded.
pub(crate) fn install(conn: &mut Connection) {
    if recorder().is_some() {
        conn.profile(Some(on_profile));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_helpers;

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
        let (file, file_path) = test_helpers::create_file_test_db();
        count(&file, "SELECT COUNT(*) FROM repos WHERE slug = 'file'");
        drop(file);
        let _ = std::fs::remove_file(file_path);
    }

    /// Run [`child_runs_statements`] in a process of its own, with `cwd` as its folder and the
    /// variable set to `record_dir`.
    fn run_child(cwd: &Path, record_dir: Option<&Path>) {
        let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
        cmd.args(["--exact", "db::record::tests::child_runs_statements"])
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

    #[test]
    fn a_folder_that_cannot_be_written_stops_the_recording() {
        let dir = tempfile::tempdir().unwrap();
        let recorder = Recorder {
            dir: dir.path().join("missing"),
            state: Mutex::default(),
        };
        recorder.record("SELECT 1");
        recorder.record("SELECT 2");
        assert!(recorder.state.lock().unwrap().failed);
        assert_eq!(files(dir.path()), Vec::<PathBuf>::new());
    }
}
