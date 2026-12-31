//! Two rules for runkon-flow's workflow tables, which runkon-flow migrates from conductor's
//! migration 117 on (#4418), each a test that fails when it is broken:
//!
//! - **Names.** A new conductor column in these tables starts with `conductor_`, so that a later
//!   runkon-flow column can't have its name. The columns conductor had before are listed in
//!   [`GRANDFATHERED_CONDUCTOR_COLUMNS`] and keep their names. No conductor column has the name of
//!   a runkon-flow column.
//! - **No new SQL.** The files with SQL on these tables are listed in `workflow_table_sql_files.txt`.
//!   A file that isn't on it fails the test, and so does a listed file without such SQL, so the
//!   list only shrinks.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use rusqlite::Connection;

/// The five tables of runkon-flow's schema.
const TABLES: [&str; 5] = [
    "workflow_runs",
    "workflow_run_steps",
    "workflow_run_step_fan_out_items",
    "workflow_step_usage",
    "workflow_run_waits",
];

/// The conductor columns that were in these tables before the `conductor_` prefix rule. They keep
/// their names. The list only shrinks: a column that leaves a table leaves it.
const GRANDFATHERED_CONDUCTOR_COLUMNS: &[(&str, &[&str])] = &[
    (
        "workflow_runs",
        &[
            "worktree_id",
            "ticket_id",
            "repo_id",
            "target_label",
            "default_bot_name",
            "total_input_tokens",
            "total_output_tokens",
            "total_cache_read_input_tokens",
            "total_cache_creation_input_tokens",
            "total_turns",
            "total_cost_usd",
            "model",
            "last_heartbeat",
            "usage_admission",
            "resume_after",
            "resume_waiter_pid",
            "usage_limit_resumes",
            "pipeline_base_version",
            "pipeline_base_sha256",
            "pipeline_overrides",
            "tree_cost_usd",
            "active_duration_ms",
            "cost_percentile",
            "duration_percentile",
            "figures_ended_at",
            "place_pool",
            "started_by",
        ],
    ),
    (
        "workflow_run_steps",
        &[
            "subprocess_pid",
            "input_tokens",
            "output_tokens",
            "cache_read_input_tokens",
            "cache_creation_input_tokens",
            "cost_usd",
            "num_turns",
            "duration_ms",
        ],
    ),
];

/// The prefix of a new conductor column in these tables.
const PREFIX: &str = "conductor_";

/// Each table's columns.
type Columns = BTreeMap<String, BTreeSet<String>>;

/// The columns of each of the [`TABLES`] in `conn`.
fn columns(conn: &Connection) -> Columns {
    TABLES
        .iter()
        .map(|table| {
            let mut stmt = conn
                .prepare("SELECT name FROM pragma_table_xinfo(?1)")
                .unwrap();
            let names = stmt
                .query_map([table], |r| r.get(0))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap();
            (table.to_string(), names)
        })
        .collect()
}

/// What breaks the names rule: a conductor column (one of `actual` that `runkon` lacks) that is
/// neither grandfathered nor prefixed, a grandfathered or prefixed name that `runkon` has too,
/// and a grandfathered column that its table doesn't have any more.
fn column_name_violations(
    runkon: &Columns,
    actual: &Columns,
    grandfathered: &[(&str, &[&str])],
) -> Vec<String> {
    let empty = BTreeSet::new();
    let mut violations = Vec::new();
    for (table, columns) in actual {
        let theirs = runkon.get(table).unwrap_or(&empty);
        let old: BTreeSet<&str> = grandfathered
            .iter()
            .filter(|(t, _)| t == table)
            .flat_map(|(_, cs)| cs.iter().copied())
            .collect();
        for column in columns {
            let ours = old.contains(column.as_str()) || column.starts_with(PREFIX);
            if theirs.contains(column) {
                if ours {
                    violations.push(format!(
                        "{table}.{column} is a conductor column with the name of a runkon-flow \
                         column"
                    ));
                }
            } else if !ours {
                violations.push(format!(
                    "{table}.{column} is a new conductor column without the `{PREFIX}` prefix"
                ));
            }
        }
        for column in old {
            if !columns.contains(column) {
                violations.push(format!(
                    "{table}.{column} is grandfathered but the table doesn't have it: take it off \
                     GRANDFATHERED_CONDUCTOR_COLUMNS"
                ));
            }
        }
    }
    violations
}

#[test]
fn conductor_columns_in_the_workflow_tables_keep_to_the_names_rule() {
    let runkon = Connection::open_in_memory().unwrap();
    runkon_flow::create_canonical_schema(&runkon).unwrap();
    let conductor = crate::test_helpers::create_test_conn();
    let violations = column_name_violations(
        &columns(&runkon),
        &columns(&conductor),
        GRANDFATHERED_CONDUCTOR_COLUMNS,
    );
    assert!(violations.is_empty(), "{}", violations.join("\n"));
}

fn made_up(tables: &[(&str, &[&str])]) -> Columns {
    tables
        .iter()
        .map(|(t, cs)| (t.to_string(), cs.iter().map(|c| c.to_string()).collect()))
        .collect()
}

#[test]
fn a_new_conductor_column_without_the_prefix_breaks_the_names_rule() {
    let runkon = made_up(&[("workflow_runs", &["id", "status"])]);
    let actual = made_up(&[(
        "workflow_runs",
        &["id", "status", "model", "conductor_note", "foo"],
    )]);
    let violations = column_name_violations(&runkon, &actual, &[("workflow_runs", &["model"])]);
    assert_eq!(
        violations,
        ["workflow_runs.foo is a new conductor column without the `conductor_` prefix"]
    );
}

#[test]
fn a_conductor_column_with_a_runkon_name_breaks_the_names_rule() {
    // runkon-flow adds `model`, which conductor has had for long.
    let runkon = made_up(&[("workflow_runs", &["id", "model", "conductor_x"])]);
    let actual = made_up(&[("workflow_runs", &["id", "model", "conductor_x"])]);
    let violations = column_name_violations(&runkon, &actual, &[("workflow_runs", &["model"])]);
    assert_eq!(
        violations,
        [
            "workflow_runs.conductor_x is a conductor column with the name of a runkon-flow column",
            "workflow_runs.model is a conductor column with the name of a runkon-flow column",
        ]
    );
}

#[test]
fn a_grandfathered_column_that_is_gone_breaks_the_names_rule() {
    let runkon = made_up(&[("workflow_runs", &["id"])]);
    let actual = made_up(&[("workflow_runs", &["id"])]);
    let violations = column_name_violations(&runkon, &actual, &[("workflow_runs", &["model"])]);
    assert_eq!(violations.len(), 1, "{violations:?}");
    assert!(violations[0].starts_with("workflow_runs.model is grandfathered"));
}

/// The crates whose files are scanned for SQL on the workflow tables.
const CRATES: [&str; 6] = [
    "conductor-base",
    "conductor-verify",
    "conductor-core",
    "conductor-cli",
    "conductor-tui",
    "conductor-server",
];

/// The checked-in list of the files with SQL on the workflow tables.
const LIST: &str = include_str!("workflow_table_sql_files.txt");

/// The list's path, for its messages.
const LIST_PATH: &str = "conductor-core/src/db_base/workflow_table_sql_files.txt";

/// Whether `text` has SQL on one of the [`TABLES`]: a keyword that names a table before the
/// table's name, or a `pragma_table_info` of it. Prose with such a keyword before a table's
/// name counts too.
fn has_workflow_table_sql(text: &str) -> bool {
    let tables = TABLES.join("|");
    let keyword = regex_lite::Regex::new(&format!(
        r#"(?i)\b(from|join|into|update|table|references|on|exists)\s+["'`]?({tables})\b"#
    ))
    .unwrap();
    let pragma =
        regex_lite::Regex::new(&format!(r#"(?i)pragma_table_x?info\(\s*'({tables})'"#)).unwrap();
    keyword.is_match(text) || pragma.is_match(text)
}

/// The `.rs` and `.sql` files under `dir`, but for `target`, as paths relative to `root`.
fn source_files(root: &Path, dir: &Path, files: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            if path.file_name().is_some_and(|n| n != "target") {
                source_files(root, &path, files);
            }
        } else if path.extension().is_some_and(|e| e == "rs" || e == "sql") {
            files.push(path.strip_prefix(root).unwrap().to_path_buf());
        }
    }
}

/// The lines of the list that name files: not empty, not a `#` comment.
fn listed(list: &str) -> BTreeSet<String> {
    list.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(str::to_string)
        .collect()
}

/// What breaks the rule of no new SQL: a file with SQL on the workflow tables that isn't
/// `listed`, and a `listed` one that has none any more.
fn sql_list_violations(found: &BTreeSet<String>, listed: &BTreeSet<String>) -> Vec<String> {
    let new = found.difference(listed).map(|f| {
        format!(
            "{f} has new SQL on the workflow tables, which runkon-flow owns: use runkon-flow's \
             store, or add the file to {LIST_PATH} with a reason in the PR"
        )
    });
    let gone = listed.difference(found).map(|f| {
        format!("{f} has no SQL on the workflow tables any more: take it off {LIST_PATH}")
    });
    new.chain(gone).collect()
}

#[test]
fn only_the_listed_files_have_sql_on_the_workflow_tables() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let mut files = Vec::new();
    for krate in CRATES {
        source_files(root, &root.join(krate), &mut files);
    }
    let found: BTreeSet<String> = files
        .into_iter()
        .filter(|f| has_workflow_table_sql(&std::fs::read_to_string(root.join(f)).unwrap()))
        .map(|f| f.to_string_lossy().replace('\\', "/"))
        .collect();
    let violations = sql_list_violations(&found, &listed(LIST));
    assert!(violations.is_empty(), "{}", violations.join("\n"));
}

#[test]
fn the_sql_check_finds_sql_on_each_workflow_table() {
    for table in TABLES {
        for sql in [
            format!("SELECT id FROM {table} WHERE x = 1"),
            format!("update {table} set a = 1"),
            format!("INSERT INTO \"{table}\" (id) VALUES (1)"),
            format!("SELECT name FROM pragma_table_xinfo('{table}')"),
        ] {
            assert!(has_workflow_table_sql(&sql), "{sql}");
        }
    }
    let other = ["workflow", "runs"].join("_") + "_archive";
    assert!(!has_workflow_table_sql(&format!("SELECT * FROM {other}")));
    assert!(!has_workflow_table_sql("SELECT * FROM agent_runs"));
}

#[test]
fn an_unlisted_file_with_sql_and_a_listed_file_without_break_the_list() {
    let found: BTreeSet<String> = ["a.rs", "new.rs"].map(String::from).into();
    let list = "# header\n\na.rs\nold.sql\n";
    let violations = sql_list_violations(&found, &listed(list));
    assert_eq!(violations.len(), 2, "{violations:?}");
    assert!(
        violations[0].starts_with("new.rs has new SQL"),
        "{violations:?}"
    );
    assert!(
        violations[1].starts_with("old.sql has no SQL on the workflow tables any more"),
        "{violations:?}"
    );
    assert!(sql_list_violations(&found, &found).is_empty());
}
