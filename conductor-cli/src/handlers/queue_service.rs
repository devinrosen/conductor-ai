//! `conductor queue service install`, `uninstall` and `status` (#4597): the queue runner as a
//! launchd user agent. What they do is in
//! [`QueueRunnerService`](conductor_core::server_service::queue_runner::QueueRunnerService); this
//! prints it.

use anyhow::Result;
use rusqlite::Connection;

use conductor_core::config::conductor_dir;
use conductor_core::process_registry::{list_live, stale_processes};
use conductor_core::server_service::environment::Caller;
use conductor_core::server_service::queue_runner::{QueueRunnerService, QueueServiceStatus};
use conductor_core::server_service::{system_manager, Job, QUEUE_LABEL};

use crate::commands::QueueServiceCommands;

/// The name of `command` after `conductor queue service`.
fn name(command: &QueueServiceCommands) -> &'static str {
    match command {
        QueueServiceCommands::Install => "install",
        QueueServiceCommands::Uninstall => "uninstall",
        QueueServiceCommands::Status { .. } => "status",
    }
}

/// The runner's service of this system, for the `conductor queue service` command `command`. On
/// anything but macOS it fails (exit 34) before anything is read or stopped.
fn service(command: &QueueServiceCommands) -> Result<QueueRunnerService> {
    let manager = system_manager(Job::QueueRunner, name(command))?;
    let Some(home) = dirs::home_dir() else {
        anyhow::bail!("can't find the home folder");
    };
    Ok(QueueRunnerService::new(manager, conductor_dir(), &home))
}

/// Fail as `command` would on a system without launchd, before the database opens.
pub fn check_system(command: &QueueServiceCommands) -> Result<()> {
    service(command).map(|_| ())
}

/// `status`, which needs no database.
pub fn status(json: bool) -> Result<()> {
    let service = service(&QueueServiceCommands::Status { json })?;
    let status = service.status(&list_live(), &stale_processes())?;
    if json {
        println!("{}", serde_json::to_string_pretty(&status)?);
    } else {
        print!("{}", status_text(&status));
    }
    Ok(())
}

/// `install` and `uninstall`, with the database open: they stop the runner as `queue stop` does.
pub fn handle(command: QueueServiceCommands, conn: &Connection) -> Result<()> {
    let service = service(&command)?;
    match command {
        QueueServiceCommands::Install => install(&service, conn),
        QueueServiceCommands::Uninstall => uninstall(&service, conn),
        QueueServiceCommands::Status { json } => status(json),
    }
}

fn install(service: &QueueRunnerService, conn: &Connection) -> Result<()> {
    let replaced_path = service.installed_path()?;
    let (spec, warnings) = Caller::current()?.runner_spec(replaced_path.as_deref())?;
    for warning in &warnings {
        eprintln!("warning: {warning}");
    }
    let installed = service.install(conn, &spec)?;
    if let Some(pid) = installed.stopped {
        eprintln!("note: stopped the queue runner (pid {pid}) that was running");
    }
    for note in &installed.notes {
        eprintln!("note: {note}");
    }
    println!(
        "Installed {QUEUE_LABEL} ({})",
        service.definition_path().display()
    );
    let status = service.status(&list_live(), &[])?;
    if let Some(pid) = installed.pid.or(status.pid) {
        println!("Running (pid {pid}{})", build_of(&status));
    }
    println!("Log: {}", status.log.display());
    Ok(())
}

fn uninstall(service: &QueueRunnerService, conn: &Connection) -> Result<()> {
    if service.uninstall(conn)? {
        println!(
            "Stopped {QUEUE_LABEL} and removed {}",
            service.definition_path().display()
        );
    } else {
        println!("{QUEUE_LABEL} isn't installed; nothing to do");
    }
    Ok(())
}

/// `, build <version>` of the agent's running process, or nothing.
fn build_of(status: &QueueServiceStatus) -> String {
    status
        .build
        .as_ref()
        .map_or(String::new(), |build| format!(", build {}", build.version))
}

/// What `conductor queue service status` prints.
fn status_text(status: &QueueServiceStatus) -> String {
    let mut lines = Vec::new();
    if let Some(other) = &status.loaded_from {
        lines.push(format!(
            "{QUEUE_LABEL} is loaded from {}, which conductor leaves alone",
            other.display()
        ));
    }
    let start = "it starts at the next login or with `conductor queue run`";
    lines.push(match (status.installed, status.pid, status.loaded) {
        (false, _, _) => format!(
            "Not installed. Install it with `conductor queue service install` ({})",
            status.plist.display()
        ),
        (true, Some(pid), _) => format!("Installed and running (pid {pid}{})", build_of(status)),
        (true, None, true) => format!("Installed, not running: {start}"),
        (true, None, false) => format!("Installed, not loaded: {start}"),
    });
    if status.stale {
        let reason = status.stale_reason.as_deref().unwrap_or("unknown reason");
        lines.push(format!(
            "Older than the installed conductor ({reason}): run `conductor queue stop`, then \
             `conductor queue run`"
        ));
    }
    if let Some(pid) = status.other_runner {
        let line = "A runner started without the agent is running";
        lines.push(format!("{line} (pid {pid})"));
    }
    lines.push(format!("Log: {}", status.log.display()));
    lines.join("\n") + "\n"
}

#[cfg(test)]
mod tests {
    use super::*;
    use conductor_core::server_service::Build;

    fn status(installed: bool, pid: Option<u32>) -> QueueServiceStatus {
        QueueServiceStatus {
            installed,
            loaded: installed,
            running: pid.is_some(),
            pid,
            program: installed.then(|| "/Users/sam/.cargo/bin/conductor".into()),
            build: pid.map(|_| Build {
                version: "0.55.0".into(),
                git_sha: "1a2b3c4d".into(),
            }),
            stale: false,
            stale_reason: None,
            plist: "/Users/sam/Library/LaunchAgents/com.devinrosen.conductor-queue.plist".into(),
            log: "/Users/sam/.conductor/logs/queue-runner.log".into(),
            loaded_from: None,
            other_runner: None,
        }
    }

    #[test]
    fn the_status_text_says_whether_the_agent_runs_and_names_another_runner() {
        assert_eq!(
            status_text(&status(true, Some(4711))),
            "Installed and running (pid 4711, build 0.55.0)\n\
             Log: /Users/sam/.conductor/logs/queue-runner.log\n"
        );
        let stopped = status_text(&status(true, None));
        assert!(stopped.starts_with("Installed, not running: it starts at the next login"));

        let mut other = status(false, None);
        other.other_runner = Some(4711);
        let text = status_text(&other);
        assert!(text.starts_with("Not installed."), "{text}");
        assert!(
            text.contains("\nA runner started without the agent is running (pid 4711)\n"),
            "{text}"
        );

        let mut stale = status(true, Some(4711));
        stale.stale = true;
        stale.stale_reason = Some("the installed conductor is 0.56.0".into());
        let text = status_text(&stale);
        let line = "Older than the installed conductor (the installed conductor is 0.56.0)";
        assert!(text.contains(line), "{text}");
    }
}
