//! The `check-query-plans` binary: its exit codes, and that it leaves the conductor home alone.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

conductor_core::isolate_test_home!();

/// nextest sets the variable when it runs the tests from an archive, where the path known at
/// compile time doesn't exist.
fn binary() -> PathBuf {
    std::env::var_os("NEXTEST_BIN_EXE_check-query-plans")
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_check-query-plans").into())
        .into()
}

/// Run the check over one recorded `sql` from the root of a workspace that has no exceptions and
/// one crate without SQL, with `home` as the conductor home.
fn check(dir: &Path, home: &Path, sql: &str) -> Output {
    let records = dir.join("records");
    std::fs::create_dir_all(&records).unwrap();
    let line = serde_json::to_string(sql).unwrap();
    std::fs::write(records.join("1-1.jsonl"), line).unwrap();
    let workspace = dir.join("workspace");
    let exceptions = workspace.join("conductor-core/query-plan-exceptions.toml");
    std::fs::create_dir_all(exceptions.parent().unwrap()).unwrap();
    std::fs::write(&exceptions, "").unwrap();
    let krate = workspace.join("krate");
    std::fs::create_dir_all(krate.join("src")).unwrap();
    std::fs::write(krate.join("Cargo.toml"), "").unwrap();
    std::fs::write(krate.join("src/lib.rs"), "").unwrap();
    Command::new(binary())
        .arg("--records")
        .arg(&records)
        .arg("--full")
        .arg("--report")
        .arg(dir.join("report.txt"))
        .current_dir(&workspace)
        .env_remove("CONDUCTOR_DB_PATH")
        .env("CONDUCTOR_HOME", home)
        .env("HOME", home)
        .output()
        .unwrap()
}

#[test]
fn the_exit_code_tells_the_result_and_no_home_is_made() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");

    let good = check(
        dir.path(),
        &home,
        "SELECT * FROM workflow_runs WHERE id = ?",
    );
    assert_eq!(good.status.code(), Some(0), "{good:?}");

    let bad = check(dir.path(), &home, "SELECT id FROM workflow_runs");
    assert_eq!(bad.status.code(), Some(1), "{bad:?}");
    let stdout = String::from_utf8(bad.stdout).unwrap();
    assert!(stdout.contains("error: query plan: "), "{stdout}");
    let report = std::fs::read_to_string(dir.path().join("report.txt")).unwrap();
    assert!(report.contains("1 violations"), "{report}");

    assert!(!home.exists(), "the check made {}", home.display());
}

#[test]
fn a_check_that_cannot_run_has_its_own_exit_code() {
    let out = Command::new(binary()).arg("--full").output().unwrap();
    assert_eq!(out.status.code(), Some(2), "{out:?}");
}
