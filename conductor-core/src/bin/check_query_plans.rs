//! Checks the query plan of every SQL statement that a test run recorded. Run it through
//! `scripts/check-query-plans.sh`; what it checks is in docs/development.md, "Query plan check".
//!
//! Exit code: 0 when every plan passes, 1 on a violation or a stale exception, 2 when the check
//! couldn't run.

use std::path::PathBuf;
use std::process::ExitCode;

use conductor_core::db::query_plan::{check, read_records, Exceptions, Origins, Report};

const USAGE: &str = "usage: check-query-plans --records <dir>... --exceptions <file> \
     --sources <workspace root> [--full] [--report <file>] [--verbose]";

#[derive(Default)]
struct Args {
    records: Vec<PathBuf>,
    exceptions: Option<PathBuf>,
    sources: Option<PathBuf>,
    full: bool,
    report: Option<PathBuf>,
    verbose: bool,
}

impl Args {
    fn parse(args: impl Iterator<Item = String>) -> Result<Self, String> {
        let mut parsed = Self::default();
        let mut args = args.peekable();
        while let Some(arg) = args.next() {
            let mut path = || {
                args.next_if(|value| !value.starts_with("--"))
                    .map(PathBuf::from)
                    .ok_or_else(|| format!("{arg} needs a path\n{USAGE}"))
            };
            match arg.as_str() {
                "--records" => {
                    parsed.records.push(path()?);
                    while let Ok(dir) = path() {
                        parsed.records.push(dir);
                    }
                }
                "--exceptions" => parsed.exceptions = Some(path()?),
                "--sources" => parsed.sources = Some(path()?),
                "--report" => parsed.report = Some(path()?),
                "--full" => parsed.full = true,
                "--verbose" => parsed.verbose = true,
                _ => return Err(format!("unknown argument: {arg}\n{USAGE}")),
            }
        }
        Ok(parsed)
    }
}

fn run(args: &Args) -> Result<Report, String> {
    let (Some(exceptions), Some(sources)) = (&args.exceptions, &args.sources) else {
        return Err(USAGE.to_string());
    };
    if args.records.is_empty() {
        return Err(USAGE.to_string());
    }
    let statements = read_records(&args.records).map_err(|e| e.to_string())?;
    let exceptions = Exceptions::load(exceptions).map_err(|e| e.to_string())?;
    let origins = Origins::scan(sources).map_err(|e| e.to_string())?;
    let report = check(&statements, &exceptions, &origins, args.full).map_err(|e| e.to_string())?;
    if let Some(path) = &args.report {
        std::fs::write(path, report.text(true))
            .map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    }
    Ok(report)
}

fn main() -> ExitCode {
    let result = Args::parse(std::env::args().skip(1)).and_then(|args| {
        let report = run(&args)?;
        print!("{}", report.text(args.verbose));
        Ok(report.passed())
    });
    match result {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::from(1),
        Err(e) => {
            eprintln!("error: check-query-plans: {e}");
            ExitCode::from(2)
        }
    }
}
