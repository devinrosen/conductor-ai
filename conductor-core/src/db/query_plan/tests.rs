use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use super::rules::{Problem, Reason};
use super::sql::key;
use super::*;

/// The query of #4339 before and after its fix, for `ids` runs.
fn completed_steps(ids: usize, plus: &str) -> String {
    format!(
        "SELECT workflow_run_id, step_name FROM workflow_run_steps \
         WHERE workflow_run_id IN ({}) AND {plus}status = 'completed'",
        crate::db::sql_placeholders(ids)
    )
}

fn statements(sql: &[&str]) -> BTreeSet<String> {
    sql.iter().map(|s| s.to_string()).collect()
}

/// Check `sql` with no exceptions and no sources, so that everything counts as conductor's.
fn check_all(sql: &[&str]) -> Report {
    check(
        &statements(sql),
        &Exceptions::default(),
        &Origins::default(),
        true,
    )
    .unwrap()
}

fn problem(sql: &str) -> Option<Problem> {
    let mut report = check_all(&[sql]);
    assert!(report.violations.len() <= 1);
    report.violations.pop().map(|v| v.problem)
}

fn exceptions(entries: &[(&str, &str)]) -> std::result::Result<Exceptions, String> {
    let text: String = entries
        .iter()
        .map(|(statement, reason)| {
            format!(
                "[[exception]]\nstatement = {}\nreason = {}\n",
                toml::Value::String(statement.to_string()),
                toml::Value::String(reason.to_string())
            )
        })
        .collect();
    Exceptions::parse(&text)
}

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .to_path_buf()
}

// ── The rules ───────────────────────────────────────────────────────────────

#[test]
fn the_query_of_4339_fails_before_its_fix_and_passes_after_it() {
    for ids in [1, 2, 20] {
        let found = problem(&completed_steps(ids, "")).expect("the old query fails");
        assert_eq!(found.table, "workflow_run_steps");
        assert_eq!(found.reason, Reason::BroadSearch);
        assert!(problem(&completed_steps(ids, "+")).is_none(), "{ids} ids");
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
        let found = problem(sql).unwrap_or_else(|| panic!("passes: {sql}"));
        assert_eq!(
            (found.table, found.reason),
            (table, Reason::FullRead),
            "{sql}"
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
    assert!(report.passed(), "{}", report.text(true));
    assert_eq!(report.not_explained, 0);
}

/// One recorded length of a list stands for all of them.
#[test]
fn a_list_is_also_explained_with_other_lengths() {
    let variants = super::sql::variants(
        "DELETE FROM t WHERE a IN (?1, ?2) AND b IN ('x')",
        &super::sql::tokenize("DELETE FROM t WHERE a IN (?1, ?2) AND b IN ('x')"),
    );
    assert_eq!(variants.len(), 3);
    assert_eq!(variants[1], "DELETE FROM t WHERE a IN (?) AND b IN ('x')");
    assert_eq!(variants[2].matches('?').count(), 25);
}

#[test]
fn a_statement_that_cannot_be_explained_fails_only_for_a_big_table() {
    let found = problem("SELECT no_such_column FROM agent_runs").unwrap();
    assert!(matches!(found.reason, Reason::NotExplained(_)));

    let report = check_all(&["SELECT no_such_column FROM repos"]);
    assert!(report.passed());
    assert_eq!(report.not_explained, 1);
}

#[test]
fn other_statements_are_not_checked() {
    let report = check_all(&[
        "PRAGMA foreign_keys = ON",
        "EXPLAIN QUERY PLAN SELECT * FROM agent_runs",
        "INSERT INTO agent_run_events (id) VALUES (?)",
        "BEGIN IMMEDIATE",
    ]);
    assert!(report.passed());
    assert!(report.summary().starts_with("0 statements checked"));
}

// ── The key ─────────────────────────────────────────────────────────────────

#[test]
fn values_and_list_lengths_do_not_change_the_key() {
    let same = [
        "SELECT a FROM t WHERE b IN (?, ?) AND c = 'x' LIMIT 5",
        "SELECT a\n  FROM t -- the rows\n WHERE b IN (?1) AND c = :c LIMIT ?",
        "SELECT a FROM t /* all */ WHERE b IN ('x', 'y', 'z') AND c = 'it''s' LIMIT 1e3;",
        "SELECT a FROM t WHERE b IN () AND c = @c LIMIT $n",
    ];
    for sql in same {
        assert_eq!(key(sql), "SELECT a FROM t WHERE b IN (?) AND c = ? LIMIT ?");
    }
    let report = check_all(&same);
    assert!(report.summary().starts_with("1 statements checked"));

    assert_eq!(
        key("INSERT INTO t (a, b) VALUES (?, 1), (?, 2), (?, 3)"),
        key("INSERT INTO t (a,b) VALUES (?1, ?2)")
    );
}

#[test]
fn another_shape_changes_the_key() {
    assert_eq!(
        key("SELECT 1 WHERE +status = 'x'"),
        "SELECT ? WHERE +status = ?"
    );
    assert_ne!(
        key("SELECT 1 WHERE +status = 1"),
        key("SELECT 1 WHERE status = 1")
    );
    assert_ne!(key("SELECT \"a\" FROM t"), key("SELECT \"b\" FROM t"));
    assert_ne!(
        key("INSERT INTO t VALUES (?, ?)"),
        key("INSERT INTO t VALUES (?)")
    );
}

/// The report prints a key as the exception's statement, so reading one back must not change it.
#[test]
fn the_key_of_a_key_is_the_key() {
    for sql in [
        completed_steps(3, "+").as_str(),
        "SELECT COUNT(*), a - -1, - -b, x'00' || c ->> '$.d' FROM main.\"t u\" WHERE a <> -1.5",
        "UPDATE t SET a = a + 1 WHERE (b, c) IN (SELECT 1, +2) OR d NOT IN (?, ?)",
    ] {
        assert_eq!(key(&key(sql)), key(sql));
    }
}

// ── Exceptions ──────────────────────────────────────────────────────────────

#[test]
fn an_exception_with_a_reason_lets_its_statement_pass() {
    let recorded = statements(&["SELECT * FROM agent_runs WHERE model IN (?, ?)"]);
    // Another spelling of the same statement.
    let allowed = exceptions(&[(
        "SELECT *\n  FROM agent_runs WHERE model IN ('a')",
        "a small table in tests",
    )])
    .unwrap();
    let report = check(&recorded, &allowed, &Origins::default(), true).unwrap();
    assert!(report.passed());
    assert!(report.violations.is_empty());
    assert_eq!(report.excepted.len(), 1);
}

#[test]
fn a_bad_exceptions_file_is_an_error() {
    let sql = "SELECT * FROM agent_runs";
    assert!(exceptions(&[(sql, " ")]).unwrap_err().contains("no reason"));
    assert!(exceptions(&[("", "why")]).is_err());
    assert!(
        exceptions(&[(sql, "one"), ("SELECT  * FROM agent_runs;", "two")])
            .unwrap_err()
            .contains("two exceptions")
    );
    assert!(Exceptions::parse("[[exception]]\nstatement = 'x'").is_err());
    assert!(
        Exceptions::parse("[[exception]]\nstatement = 'x'\nreason = 'y'\nowner = 'z'").is_err()
    );
}

#[test]
fn a_stale_exception_fails_only_a_full_run() {
    let recorded = statements(&["SELECT * FROM repos"]);
    let stale = exceptions(&[("SELECT * FROM agent_runs", "gone")]).unwrap();
    let origins = Origins::default();

    let full = check(&recorded, &stale, &origins, true).unwrap();
    assert!(!full.passed());
    assert!(full
        .text(false)
        .contains("error: stale query plan exception: SELECT * FROM agent_runs"));

    let partial = check(&recorded, &stale, &origins, false).unwrap();
    assert!(partial.passed(), "{}", partial.text(true));
}

#[test]
fn an_exception_whose_statement_passes_is_only_noted() {
    let sql = "SELECT * FROM agent_runs WHERE id = ?";
    let needless = exceptions(&[(sql, "was slow")]).unwrap();
    let report = check(&statements(&[sql]), &needless, &Origins::default(), true).unwrap();
    assert!(report.passed());
    assert!(report.text(false).contains("note: "));
}

#[test]
fn the_checked_in_exceptions_can_be_read() {
    let path = workspace_root().join("conductor-core/query-plan-exceptions.toml");
    Exceptions::load(&path).unwrap();
}

// ── The report ──────────────────────────────────────────────────────────────

#[test]
fn a_violation_names_the_statement_the_table_the_plan_and_the_fix() {
    let report = check_all(&[&completed_steps(2, "")]);
    let text = report.text(false);
    for part in [
        "error: query plan: SELECT workflow_run_id, step_name FROM workflow_run_steps",
        "workflow_run_steps by a column with few different values",
        "statement: SELECT workflow_run_id",
        "idx_workflow_run_steps_status_gate",
        "`+status`",
        "[[exception]]\nstatement = ",
    ] {
        assert!(text.contains(part), "no {part:?} in:\n{text}");
    }
    assert_eq!(
        text.lines().last(),
        Some("1 statements checked, 1 violations, 0 exceptions used, 0 left out (only in tests)")
    );

    // The printed entry works once it has a reason.
    let entry = &text[text.find("[[exception]]").unwrap()..text.rfind("\n1 statements").unwrap()];
    let allowed = Exceptions::parse(&entry.replace("reason = \"\"", "reason = \"known\"")).unwrap();
    let recorded = statements(&[&completed_steps(2, "")]);
    let report = check(&recorded, &allowed, &Origins::default(), true).unwrap();
    assert!(report.passed(), "{}", report.text(true));
}

// ── The origin ──────────────────────────────────────────────────────────────

const SOURCE: &str = r##"
//! "SELECT comment FROM agent_runs"
const PLAIN: &str = "SELECT both FROM agent_runs";
fn load<'a>(x: &'a str) -> char {
    let quote = '"';
    let sql = format!("SELECT {COLS} FROM agent_runs \
                       WHERE {filter}");
    let raw = r#"SELECT "raw" FROM agent_runs"#;
    '\''
}

#[cfg(test)]
fn helper(
    table: &str,
) -> i64 {
    count(&format!("SELECT COUNT(*) FROM {table}"));
}

fn after() {
    run("DELETE FROM agent_runs");
}

#[cfg(test)]
mod tests {
    fn t() {
        run("SELECT both FROM agent_runs; SELECT test_only FROM agent_runs WHERE id = 'x'");
        run("DELETE FROM agent_runs");
        run(&format!("SELECT {cols} FROM agent_runs WHERE {x} = 1"));
    }
}
"##;

#[test]
fn only_sql_that_is_in_test_code_alone_is_left_out() {
    let origins = Origins::of_sources(&[SOURCE]);
    for (sql, test_only) in [
        ("SELECT test_only FROM agent_runs WHERE id = ?", true),
        ("SELECT COUNT(*) FROM agent_run_events", true),
        // In both.
        ("SELECT both FROM agent_runs", false),
        ("DELETE FROM agent_runs", false),
        // A template of conductor's code and one of a test match.
        ("SELECT a FROM agent_runs WHERE b = 2", false),
        ("SELECT a, b FROM agent_runs WHERE c = 1 AND d = 2", false),
        ("SELECT \"raw\" FROM agent_runs", false),
        // Nowhere, so unclear.
        ("SELECT comment FROM agent_runs", false),
        ("SELECT other FROM agent_runs, repos", false),
    ] {
        assert_eq!(origins.is_test_only(&key(sql)), test_only, "{sql}");
    }

    let recorded = statements(&[
        "SELECT COUNT(*) FROM agent_run_events",
        "DELETE FROM agent_runs",
    ]);
    let report = check(&recorded, &Exceptions::default(), &origins, true).unwrap();
    assert_eq!(report.only_in_tests.len(), 1);
    assert_eq!(report.violations.len(), 1);
    assert!(report
        .text(true)
        .contains("left out, only in tests: SELECT COUNT"));
}

/// Files of test modules and `tests/` folders are test code.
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
        "const A: &str = \"SELECT a FROM t\";\n#[cfg(test)]\nmod tests;\n",
    );
    write("krate/src/store/tests.rs", "// \nrun(\"SELECT b FROM t\");");
    write("krate/src/helpers/deep/x.rs", "run(\"SELECT c FROM t\");");
    write("krate/tests/api.rs", "run(\"SELECT d FROM t\");");
    let origins = Origins::scan(root.path()).unwrap();
    assert!(!origins.is_test_only("SELECT a FROM t"));
    for column in ["b", "c", "d"] {
        assert!(origins.is_test_only(&format!("SELECT {column} FROM t")));
    }

    let empty = tempfile::tempdir().unwrap();
    assert!(Origins::scan(empty.path()).is_err());
}

/// Conductor's own sources: a query of the code counts, one of the test helpers doesn't.
#[test]
fn the_scan_reads_this_workspace() {
    let origins = Origins::scan(&workspace_root()).unwrap();
    assert!(!origins.is_test_only(&key("SELECT status FROM workflow_runs WHERE id = :id")));
    assert!(origins.is_test_only(&key("SELECT count FROM runkon_wake WHERE id = 1")));
}

// ── The records ─────────────────────────────────────────────────────────────

#[test]
fn the_records_of_several_processes_are_joined() {
    let one = tempfile::tempdir().unwrap();
    let two = tempfile::tempdir().unwrap();
    std::fs::write(
        one.path().join("1-1.jsonl"),
        "\"SELECT 1\"\n\"SELECT\\n 2\"\n",
    )
    .unwrap();
    std::fs::write(one.path().join("2-1.jsonl"), "\"SELECT 1\"\n").unwrap();
    std::fs::write(one.path().join("notes.txt"), "not a record").unwrap();
    std::fs::write(two.path().join("3-1.jsonl"), "\"SELECT 3\"\n").unwrap();
    let dirs = [one.path().to_path_buf(), two.path().to_path_buf()];
    assert_eq!(
        read_records(&dirs).unwrap(),
        statements(&["SELECT 1", "SELECT\n 2", "SELECT 3"])
    );
}

#[test]
fn missing_or_broken_records_are_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let dirs = [dir.path().to_path_buf()];
    assert!(read_records(&dirs).is_err(), "an empty folder");
    assert!(read_records(&[dir.path().join("missing")]).is_err());
    std::fs::write(dir.path().join("1-1.jsonl"), "SELECT 1\n").unwrap();
    assert!(read_records(&dirs).is_err(), "a line that isn't JSON");
}
