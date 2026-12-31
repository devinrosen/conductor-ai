//! Conductor's schema and configuration in the check. The rules themselves are tested in
//! `runkon-sql-check`.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use runkon_sql_check::{Exceptions, Origins, Report};

use super::*;
use crate::db::query_plan::config;

/// The query of #4339 before and after its fix, for `ids` runs.
fn completed_steps(ids: usize, plus: &str) -> String {
    format!(
        "SELECT workflow_run_id, step_name FROM workflow_run_steps \
         WHERE workflow_run_id IN ({}) AND {plus}status = 'completed'",
        crate::db::sql_placeholders(ids)
    )
}

fn check(sql: &[&str], exceptions: &Exceptions, origins: &Origins) -> Report {
    let statements: BTreeSet<String> = sql.iter().map(|s| s.to_string()).collect();
    runkon_sql_check::check(
        &config(&workspace_root()),
        &statements,
        exceptions,
        origins,
        true,
    )
    .unwrap()
}

/// Check `sql` with no exceptions and no sources, so that everything counts as conductor's.
fn check_all(sql: &[&str]) -> Report {
    check(sql, &Exceptions::default(), &Origins::default())
}

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .to_path_buf()
}

#[test]
fn the_query_of_4339_fails_before_its_fix_and_passes_after_it() {
    for ids in [1, 2, 20] {
        let before = check_all(&[&completed_steps(ids, "")]);
        assert!(!before.passed(), "{ids} ids");
        assert_eq!(before.violations(), 1, "{ids} ids");
        let text = before.text(false);
        assert!(
            text.contains(
                "problem:   searches workflow_run_steps by a column with few different values"
            ),
            "{ids} ids: {text}"
        );

        let after = check_all(&[&completed_steps(ids, "+")]);
        assert!(after.passed(), "{ids} ids: {}", after.text(true));
        assert_eq!(after.checked(), 1);
    }
}

#[test]
fn a_full_read_of_a_big_table_fails() {
    for (sql, table) in [
        ("SELECT * FROM agent_run_events", "agent_run_events"),
        // Through a covering index.
        ("SELECT COUNT(*) FROM workflow_runs", "workflow_runs"),
        (
            "SELECT s.role FROM workflow_run_steps AS s",
            "workflow_run_steps",
        ),
        (
            "SELECT s.role FROM repos r, workflow_run_steps s",
            "workflow_run_steps",
        ),
        (
            "UPDATE agent_runs SET model = 'x' WHERE model = 'y'",
            "agent_runs",
        ),
        ("DELETE FROM agent_runs WHERE ended_at < ?1", "agent_runs"),
        (
            "INSERT INTO repos (id) SELECT id FROM workflow_runs WHERE model = ?",
            "workflow_runs",
        ),
        (
            "WITH a AS (SELECT id FROM agent_runs WHERE model = ?) SELECT * FROM a",
            "agent_runs",
        ),
    ] {
        let report = check_all(&[sql]);
        assert_eq!(report.violations(), 1, "{sql}");
        let text = report.text(false);
        assert!(
            text.contains(&format!("problem:   reads all of {table}\n")),
            "{sql}: {text}"
        );
    }
}

#[test]
fn searches_and_small_tables_pass() {
    let report = check_all(&[
        "SELECT * FROM repos",
        "SELECT * FROM workflow_run_steps WHERE workflow_run_id = ?",
        "SELECT * FROM workflow_runs WHERE id = :id",
        "SELECT * FROM agent_run_events e WHERE e.run_id IN (?, ?)",
        // No ids are given, and few rows have the status.
        "SELECT * FROM workflow_run_steps WHERE status = 'running'",
        // The steps' runs come from another broad search, so no ids are given here either.
        "SELECT s.id, r.workflow_name FROM workflow_run_steps s \
         JOIN workflow_runs r ON r.id = s.workflow_run_id \
         WHERE s.gate_type IS NOT NULL AND s.status = 'waiting' AND r.status IN (?, ?, ?)",
        "UPDATE workflow_runs SET model = 'x' WHERE id = ?",
    ]);
    let text = report.text(true);
    assert!(report.passed(), "{text}");
    assert_eq!(report.checked(), 7);
    assert!(!text.contains("could not be explained"), "{text}");
}

#[test]
fn the_checked_in_exceptions_can_be_read() {
    let config = config(&workspace_root());
    let exceptions = Exceptions::load(config.exceptions_path()).unwrap();
    assert!(!exceptions.is_empty());
}

#[test]
fn a_violation_names_the_statement_the_table_the_plan_and_the_fix() {
    let query = completed_steps(2, "");
    let report = check_all(&[&query]);
    let text = report.text(false);
    for part in [
        "error: query plan: SELECT workflow_run_id, step_name FROM workflow_run_steps",
        "workflow_run_steps by a column with few different values",
        "statement: SELECT workflow_run_id",
        "idx_steps_status_gate",
        "`+` before the broad column",
        "conductor-core/query-plan-exceptions.toml",
        "[[exception]]\nstatement = ",
    ] {
        assert!(text.contains(part), "no {part:?} in:\n{text}");
    }
    assert_eq!(
        text.lines().last(),
        Some("1 statements checked, 1 violations, 0 exceptions used, 0 left out (only in tests)")
    );

    // The printed entry works once it has a reason.
    let start = text.find("[[exception]]").unwrap();
    let empty_reason = "reason = \"\"";
    let end = start + text[start..].find(empty_reason).unwrap() + empty_reason.len();
    let entry = text[start..end].replace(empty_reason, "reason = \"known\"");
    let allowed = Exceptions::parse(&entry).unwrap();
    let report = check(&[&query], &allowed, &Origins::default());
    assert!(report.passed(), "{}", report.text(true));
}

/// Files of test modules and `tests/` folders are test code, and so is what conductor's
/// `test-helpers` attribute marks.
#[test]
fn the_scan_finds_test_files() {
    let root = tempfile::tempdir().unwrap();
    let write =
        |path: &str, text: &str| crate::test_helpers::write_fixture(root.path(), path, text);
    write("krate/Cargo.toml", "");
    write(
        "krate/src/lib.rs",
        "mod store;\n#[cfg(any(test, feature = \"test-helpers\"))]\npub mod helpers;\n",
    );
    write(
        "krate/src/store.rs",
        "const A: &str = \"SELECT id FROM agent_runs\";\n#[cfg(test)]\nmod tests;\n",
    );
    write(
        "krate/src/store/tests.rs",
        "// \nrun(\"SELECT model FROM agent_runs\");",
    );
    write(
        "krate/src/helpers/deep/x.rs",
        "run(\"SELECT prompt FROM agent_runs\");",
    );
    write(
        "krate/tests/api.rs",
        "run(\"SELECT ended_at FROM agent_runs\");",
    );
    let origins = Origins::scan(&config(root.path())).unwrap();
    let report = check(
        &[
            "SELECT id FROM agent_runs",
            "SELECT model FROM agent_runs",
            "SELECT prompt FROM agent_runs",
            "SELECT ended_at FROM agent_runs",
        ],
        &Exceptions::default(),
        &origins,
    );
    let text = report.text(true);
    assert_eq!(report.violations(), 1, "{text}");
    assert!(
        text.contains("error: query plan: SELECT id FROM agent_runs\n"),
        "{text}"
    );
    for column in ["model", "prompt", "ended_at"] {
        let left_out = format!("left out, only in tests: SELECT {column} FROM agent_runs\n");
        assert!(text.contains(&left_out), "no {left_out:?} in:\n{text}");
    }

    let empty = tempfile::tempdir().unwrap();
    assert!(Origins::scan(&config(empty.path())).is_err());
}

/// Conductor's own sources: a query of the code counts, one of the tests doesn't.
#[test]
fn the_scan_reads_this_workspace() {
    let origins = Origins::scan(&config(&workspace_root())).unwrap();
    let report = check(
        &[
            // The migration probes have it (`db/migrations.rs`).
            "SELECT id FROM workflow_runs LIMIT 0",
            "SELECT metadata FROM agent_run_events",
        ],
        &Exceptions::default(),
        &origins,
    );
    let text = report.text(true);
    assert_eq!(report.violations(), 1, "{text}");
    assert!(
        text.contains("error: query plan: SELECT id FROM workflow_runs LIMIT ?\n"),
        "{text}"
    );
    assert!(
        text.contains("left out, only in tests: SELECT metadata FROM agent_run_events\n"),
        "{text}"
    );
}
