//! Checks the query plan of every SQL statement that a test run recorded. Run it through
//! `scripts/check-query-plans.sh`, or from the repository root: the exceptions file and the
//! sources are found from the current folder. What it checks is in docs/development.md, "Query
//! plan check".
//!
//! Exit code: 0 when every plan passes, 1 on a violation or a stale exception, 2 when the check
//! couldn't run.

use std::path::Path;
use std::process::ExitCode;

use conductor_core::db::query_plan::config;

fn main() -> ExitCode {
    runkon_sql_check::cli::run(&config(Path::new(".")), std::env::args().skip(1))
}
