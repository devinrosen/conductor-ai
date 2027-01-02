use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{bail, Context, Result};

use conductor_core::workflow::WorkflowRunStatus;
use conductor_core::Conductor;

use crate::commands::DevCommands;

pub fn handle_dev(command: DevCommands) -> Result<()> {
    match command {
        DevCommands::Seed { reset } => {
            let db_path = Conductor::db_path();
            if reset && db_path.exists() {
                std::fs::remove_file(&db_path).context("failed to remove existing database")?;
                println!("Removed {}", db_path.display());
            }
            let conductor = Conductor::open()?;
            conductor_core::db::seed::seed_database(&conductor.conn)?;
            println!("Seeded database at {}", db_path.display());
        }
        // `--web` is refused in main() (`server::refuse_old_names`).
        DevCommands::Reinstall {
            check,
            force,
            web: _,
            path,
        } => reinstall(check, force, path)?,
        DevCommands::Processes { json: false } => print_processes(),
        DevCommands::Processes { json: true } => print_processes_json()?,
    }
    Ok(())
}

/// Resolve and validate the conductor-ai checkout to install from.
fn resolve_checkout(path: Option<PathBuf>) -> Result<PathBuf> {
    let dir = match path {
        Some(p) => p,
        None => {
            let out = Command::new("git")
                .args(["rev-parse", "--show-toplevel"])
                .output()
                .context("failed to run git")?;
            if !out.status.success() {
                bail!("not inside a git checkout; pass --path <conductor-ai checkout>");
            }
            PathBuf::from(String::from_utf8_lossy(&out.stdout).trim())
        }
    };
    validate_checkout(&dir)?;
    Ok(dir)
}

fn validate_checkout(dir: &Path) -> Result<()> {
    let krate = "conductor-cli";
    if !dir.join(krate).join("Cargo.toml").is_file() {
        bail!(
            "{} is not a conductor-ai checkout (missing {krate}/Cargo.toml)",
            dir.display()
        );
    }
    Ok(())
}

type InstallStep = (PathBuf, Vec<String>);

/// The commands `reinstall` runs, as `(cwd, argv)` pairs.
fn install_commands(checkout: &Path) -> Vec<InstallStep> {
    let cargo_install = |krate: &str| -> InstallStep {
        (
            checkout.to_path_buf(),
            ["cargo", "install", "--path", krate, "--locked", "--force"]
                .iter()
                .map(|s| s.to_string())
                .collect(),
        )
    };
    vec![cargo_install("conductor-cli")]
}

/// The packages conductor no longer ships, each with why it is uninstalled. An old one can only
/// be started by mistake: it is outdated, and it can't open a newer database.
const RETIRED: [(&str, &str); 2] = [
    ("conductor-web", "the server is now `conductor server run`"),
    (
        "conductor-tui",
        "the TUI was removed in 0.56.0; use the commands or the apps",
    ),
];

/// The packages of [`RETIRED`] that `list`, the output of `cargo install --list`, has. Its
/// packages are the lines that aren't indented: `<name> v<version>[ (<source>)]:`.
fn listed_retired(list: &str) -> Vec<(&'static str, &'static str)> {
    RETIRED
        .into_iter()
        .filter(|(krate, _)| {
            list.lines()
                .any(|line| line.split_once(' ').map(|(name, _)| name) == Some(*krate))
        })
        .collect()
}

/// Uninstall the retired packages that are installed: `conductor-web`, the server of conductor
/// 0.42 or older, and `conductor-tui`.
fn uninstall_retired() -> Result<()> {
    let out = Command::new("cargo")
        .args(["install", "--list"])
        .output()
        .context("failed to run cargo install --list")?;
    if !out.status.success() {
        bail!("`cargo install --list` failed ({})", out.status);
    }
    for (krate, reason) in listed_retired(&String::from_utf8_lossy(&out.stdout)) {
        println!("\n$ cargo uninstall {krate}   ({reason})");
        let status = Command::new("cargo")
            .args(["uninstall", krate])
            .status()
            .context("failed to run cargo uninstall")?;
        if !status.success() {
            bail!("`cargo uninstall {krate}` failed ({status})");
        }
    }
    Ok(())
}

fn git_output(checkout: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git")
        .current_dir(checkout)
        .args(args)
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn print_build_gap(checkout: &Path) {
    let installed = conductor_core::build_info::get().git_sha;
    let head =
        git_output(checkout, &["rev-parse", "--short", "HEAD"]).unwrap_or_else(|| "unknown".into());
    println!("Installed conductor: {}", conductor_core::long_version!());
    println!("Checkout HEAD:       {head}");
    if installed != "unknown" && installed != head {
        match git_output(
            checkout,
            &["rev-list", "--count", &format!("{installed}..HEAD")],
        ) {
            Some(n) => println!("  HEAD is {n} commit(s) ahead of the installed build"),
            None => println!("  installed commit {installed} not found in this checkout"),
        }
    }
    if let Some(n) = git_output(checkout, &["rev-list", "--count", "HEAD..origin/main"]) {
        println!("  origin/main is {n} commit(s) ahead of HEAD (no fetch was done)");
    }
}

fn reinstall(check: bool, force: bool, path: Option<PathBuf>) -> Result<()> {
    let checkout = resolve_checkout(path)?;
    print_build_gap(&checkout);

    let conductor = Conductor::open()?;
    let active = conductor_core::workflow::list_active_workflow_runs(
        &conductor.conn,
        &[
            WorkflowRunStatus::Running,
            WorkflowRunStatus::Waiting,
            WorkflowRunStatus::Cancelling,
        ],
    )?;
    if !active.is_empty() {
        println!("\nActive workflow runs:");
        for r in &active {
            println!("  {}  {}  ({})", r.id, r.workflow_name, r.status);
        }
        if !check && !force {
            bail!(
                "{} workflow run(s) are active; reinstalling can break them. \
                 Wait for them or pass --force.",
                active.len()
            );
        }
    }

    if check {
        println!();
        print_processes();
        return Ok(());
    }

    for (cwd, argv) in install_commands(&checkout) {
        println!("\n$ {}   (in {})", argv.join(" "), cwd.display());
        let status = Command::new(&argv[0])
            .args(&argv[1..])
            .current_dir(&cwd)
            .status()
            .with_context(|| format!("failed to run {}", argv[0]))?;
        if !status.success() {
            bail!("`{}` failed ({status})", argv.join(" "));
        }
    }

    uninstall_retired()?;

    println!("\nInstall complete.");
    let stale = conductor_core::process_registry::stale_processes();
    match conductor_core::process_registry::format_stale_warning(&stale) {
        Some(w) => println!("Processes still running the old build:\n{w}"),
        None => println!("No running conductor processes need a restart."),
    }
    Ok(())
}

fn print_processes() {
    use conductor_core::process_registry::{disk_build_sha_for, list_live, stale_processes};
    let live = list_live();
    if live.is_empty() {
        println!("No registered conductor processes.");
        return;
    }
    let stale = stale_processes();
    println!(
        "{:<9} {:<8} {:<9} {:<9} {:<27} EXE",
        "KIND", "PID", "BUILD", "ON DISK", "STARTED"
    );
    for r in &live {
        let flag = if stale.iter().any(|s| s.record.pid == r.pid) {
            "  STALE"
        } else {
            ""
        };
        println!(
            "{:<9} {:<8} {:<9} {:<9} {:<27} {}{flag}",
            r.kind,
            r.pid,
            r.git_sha,
            disk_build_sha_for(r).as_deref().unwrap_or("-"),
            r.started_at,
            r.exe.display()
        );
    }
    print_waiters(&live);
}

/// The registered processes as a JSON array, one object per live process with its
/// staleness (`stale`, `reason`). `disk_sha` gives the commit of the binary on disk.
fn processes_json(
    live: &[conductor_core::process_registry::ProcessRecord],
    stale: &[conductor_core::process_registry::StaleInfo],
    disk_sha: &dyn Fn(&conductor_core::process_registry::ProcessRecord) -> Option<String>,
) -> serde_json::Value {
    let items = live
        .iter()
        .map(|r| {
            let s = stale.iter().find(|s| s.record.pid == r.pid);
            let disk = s
                .and_then(|s| s.disk_git_sha.clone())
                .or_else(|| disk_sha(r));
            serde_json::json!({
                "kind": r.kind.to_string(),
                "pid": r.pid,
                "exe": r.exe.display().to_string(),
                "git_sha": r.git_sha,
                "started_at": r.started_at,
                "cwd": r.cwd.as_ref().map(|c| c.display().to_string()),
                "disk_git_sha": disk,
                "stale": s.is_some(),
                "reason": s.map(|s| s.reason.clone()),
            })
        })
        .collect();
    serde_json::Value::Array(items)
}

fn print_processes_json() -> Result<()> {
    use conductor_core::process_registry::{disk_build_sha_for, list_live, stale_processes};
    let live = list_live();
    let stale = if live.is_empty() {
        Vec::new()
    } else {
        stale_processes()
    };
    let value = processes_json(&live, &stale, &disk_build_sha_for);
    println!("{}", serde_json::to_string_pretty(&value)?);
    Ok(())
}

/// Usage-limit waiters (#3492) with the run each is waiting to resume. Opening
/// the database is best-effort: without it only the table above is shown.
fn print_waiters(live: &[conductor_core::process_registry::ProcessRecord]) {
    use conductor_core::process_registry::ProcessKind;
    let waiters: Vec<_> = live
        .iter()
        .filter(|r| r.kind == ProcessKind::Waiter)
        .collect();
    if waiters.is_empty() {
        return;
    }
    let Ok(conn) = conductor_core::db::open_database(&conductor_core::config::db_path()) else {
        return;
    };
    let Ok(pending) = conductor_core::workflow::list_pending_usage_resumes(&conn) else {
        return;
    };
    println!();
    for w in waiters {
        let run = pending.iter().find(|r| {
            r.usage_limit
                .as_ref()
                .and_then(|l| l.waiter_pid)
                .is_some_and(|p| p == i64::from(w.pid))
        });
        match run {
            Some(r) => println!(
                "waiter {}: run {} ({}) resumes after {}",
                w.pid,
                r.id,
                r.workflow_name,
                r.usage_limit
                    .as_ref()
                    .map_or("-", |l| l.resume_after.as_str())
            ),
            None => println!("waiter {}: no run is waiting on it", w.pid),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use conductor_core::process_registry::{ProcessKind, ProcessRecord, StaleInfo};

    #[test]
    fn install_commands_without_web() {
        let steps = install_commands(Path::new("/repo"));
        assert_eq!(steps.len(), 1);
        assert!(steps[0].1.contains(&"conductor-cli".to_string()));
        assert!(steps.iter().all(|(cwd, a)| cwd == Path::new("/repo")
            && a.contains(&"--locked".to_string())
            && a.contains(&"--force".to_string())));
    }

    #[test]
    fn the_removed_web_flag_is_refused() {
        use clap::Parser;
        let parse = |args: &[&str]| crate::commands::Cli::try_parse_from(args).unwrap().command;
        let err = crate::handlers::server::refuse_old_names(&parse(&[
            "conductor",
            "dev",
            "reinstall",
            "--web",
        ]))
        .unwrap_err()
        .to_string();
        assert!(err.contains("the CLI install covers the server"), "{err}");
        let without = parse(&["conductor", "dev", "reinstall"]);
        crate::handlers::server::refuse_old_names(&without).unwrap();
    }

    #[test]
    fn the_old_server_is_uninstalled_only_when_it_is_installed() {
        let others =
            "conductor-cli v0.43.0 (/repo/conductor-cli):\n    conductor\n    gen-cli-docs\n\
                      conductor-web-tools v1.0.0:\n    conductor-web\n";
        assert!(listed_retired("").is_empty());
        assert!(listed_retired(others).is_empty());
        let old = "conductor-web v0.42.0 (/repo/conductor-web):\n    conductor-web\n";
        let listed = listed_retired(&format!("{others}{old}"));
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].0, "conductor-web");
    }

    #[test]
    fn an_old_tui_is_uninstalled_only_when_it_is_installed() {
        let others = "conductor-cli v0.56.0 (/repo/conductor-cli):\n    conductor\n\
                      conductor-tui-themes v1.0.0:\n    conductor-tui\n";
        assert!(listed_retired(others).is_empty());
        let old = "conductor-tui v0.55.0 (/repo/conductor-tui):\n    conductor-tui\n";
        let listed = listed_retired(&format!("{others}{old}"));
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].0, "conductor-tui");
        assert!(listed[0].1.contains("removed"), "{}", listed[0].1);
    }

    fn record(pid: u32, kind: ProcessKind) -> ProcessRecord {
        ProcessRecord {
            pid,
            kind,
            exe: PathBuf::from("/home/u/.cargo/bin/conductor-web"),
            git_sha: "abc1234".into(),
            commit_time: "2026-12-01T00:00:00Z".into(),
            version: "0.27.0".into(),
            started_at: "2026-12-02T00:00:00Z".into(),
            parent_pid: None,
            cwd: Some(PathBuf::from("/home/u")),
        }
    }

    #[test]
    fn processes_json_marks_stale_records() {
        let web = record(41, ProcessKind::Web);
        let mut server = record(43, ProcessKind::Server);
        server.exe = PathBuf::from("/home/u/.cargo/bin/conductor");
        let mut tui = record(42, ProcessKind::Tui);
        tui.cwd = None;
        let stale = vec![StaleInfo {
            record: web.clone(),
            exe_modified_at: None,
            disk_git_sha: Some("def5678".into()),
            reason: "binary rebuilt after process started".into(),
            is_self: false,
        }];
        let v = processes_json(&[web, tui, server], &stale, &|_| None);
        let arr = v.as_array().unwrap();
        assert_eq!(arr.len(), 3);
        assert_eq!(arr[0]["kind"], "web");
        assert_eq!(arr[0]["pid"], 41);
        assert_eq!(arr[0]["exe"], "/home/u/.cargo/bin/conductor-web");
        assert_eq!(arr[0]["cwd"], "/home/u");
        assert_eq!(arr[0]["stale"], true);
        assert_eq!(arr[0]["reason"], "binary rebuilt after process started");
        assert_eq!(arr[0]["disk_git_sha"], "def5678");
        assert_eq!(arr[1]["kind"], "tui");
        assert_eq!(arr[1]["stale"], false);
        assert!(arr[1]["reason"].is_null());
        assert!(arr[1]["cwd"].is_null());
        assert!(arr[1]["disk_git_sha"].is_null());
        assert_eq!(arr[2]["kind"], "server");
        assert_eq!(arr[2]["stale"], false);
    }

    #[test]
    fn processes_json_empty_is_empty_array() {
        let v = processes_json(&[], &[], &|_| Some("x".into()));
        assert_eq!(serde_json::to_string(&v).unwrap(), "[]");
    }

    #[test]
    fn validate_checkout_rejects_other_dirs() {
        let dir = tempfile::tempdir().unwrap();
        assert!(validate_checkout(dir.path()).is_err());
    }
}
