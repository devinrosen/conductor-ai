//! The query plan check: explains every statement that a test run recorded ([`super::record`]) and
//! fails on a plan that reads all of a big table, or searches one by a broad column although the
//! statement gives ids (#4339, #4340).
//!
//! The `check-query-plans` binary runs it. It opens in-memory databases only, never conductor's
//! own. How to use it, and what it doesn't see: docs/development.md, "Query plan check".

mod exceptions;
mod origin;
mod report;
mod rules;
mod sql;
#[cfg(test)]
mod tests;

pub use exceptions::Exceptions;
pub use origin::Origins;
pub use report::Report;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use crate::error::{ConductorError, Result};
use report::Violation;
use rules::{Outcome, Planner};

/// Join the records of many processes: the distinct statements in every `.jsonl` file in `dirs`.
/// No statement at all is an error, so that a recording that broke can't pass.
pub fn read_records(dirs: &[PathBuf]) -> Result<BTreeSet<String>> {
    let mut statements = BTreeSet::new();
    for dir in dirs {
        let error = |path: &Path, e: String| {
            ConductorError::InvalidInput(format!("{}: {e}", path.display()))
        };
        for entry in std::fs::read_dir(dir).map_err(|e| error(dir, e.to_string()))? {
            let path = entry?.path();
            if path.extension().is_none_or(|e| e != "jsonl") {
                continue;
            }
            for (i, line) in std::fs::read_to_string(&path)?.lines().enumerate() {
                let sql = serde_json::from_str(line)
                    .map_err(|e| error(&path, format!("line {}: {e}", i + 1)))?;
                statements.insert(sql);
            }
        }
    }
    if statements.is_empty() {
        return Err(ConductorError::InvalidInput(
            "no SQL was recorded: run the tests with CONDUCTOR_SQL_RECORD_DIR set to the folder"
                .into(),
        ));
    }
    Ok(statements)
}

/// Check the recorded `statements`. With `full`, the whole suite was recorded, so an exception
/// that matches none of them is an error.
pub fn check(
    statements: &BTreeSet<String>,
    exceptions: &Exceptions,
    origins: &Origins,
    full: bool,
) -> Result<Report> {
    // Statements that differ only in their values count as one, but each text is explained: a
    // literal can decide the plan.
    let mut by_key: BTreeMap<String, Vec<&str>> = BTreeMap::new();
    for text in statements {
        let tokens = sql::tokenize(text);
        if sql::is_explainable(&tokens) {
            by_key.entry(sql::key_of(&tokens)).or_default().push(text);
        }
    }

    let planner = Planner::new()?;
    let mut report = Report::new(by_key.len());
    for (key, texts) in &by_key {
        let reason = exceptions.reason(key);
        let mut problem = None;
        for text in texts {
            match planner.check(text) {
                Outcome::Passes => {}
                Outcome::Skipped => {
                    report.not_explained += 1;
                    break;
                }
                Outcome::Fails(p) => {
                    problem = Some(p);
                    break;
                }
            }
        }
        match (problem, reason) {
            (Some(_), Some(reason)) => report.excepted.push((key.clone(), reason.to_owned())),
            (None, Some(_)) => report.needless_exceptions.push(key.clone()),
            (None, None) => {}
            (Some(problem), None) => {
                let violation = Violation {
                    key: key.clone(),
                    problem,
                };
                if origins.is_test_only(key) {
                    report.only_in_tests.push(violation);
                } else {
                    report.violations.push(violation);
                }
            }
        }
    }
    if full {
        report.stale_exceptions = exceptions
            .keys()
            .filter(|key| !by_key.contains_key(*key))
            .cloned()
            .collect();
    }
    Ok(report)
}
