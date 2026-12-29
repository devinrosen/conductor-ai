use anyhow::{anyhow, bail, Result};

use conductor_core::config::conductor_dir;
use conductor_core::process_registry::{list_live, stale_processes};
use conductor_core::server_service::environment::{Caller, InstallOptions};
use conductor_core::server_service::{log, system_manager, Service, Started, Status, LABEL};
use conductor_core::server_token;

use crate::commands::{Commands, DevCommands, ServerCommands, ServerKeyCommands};

/// `conductor server …`. None of it opens the database, except `run`. `key` isn't dispatched here
/// but from `run()` in main.rs, with the database open ([`handle_key`]).
pub fn handle_server(command: ServerCommands) -> Result<()> {
    match command {
        ServerCommands::Key { .. } => unreachable!("server key is dispatched in run()"),
        ServerCommands::Run {
            host,
            port,
            allow_plain_http,
        } => {
            // First, while nothing has written to the log and this is the only thread.
            if let Err(e) = log::rotate_own(conductor_dir()) {
                eprintln!("warning: can't move the full server log aside: {e}");
            }
            conductor_server::server::run(conductor_server::server::Options {
                host,
                port,
                allow_plain_http,
            })
        }
        ServerCommands::Install {
            host,
            port,
            allow_plain_http,
            path,
        } => install(InstallOptions {
            host,
            port,
            allow_plain_http,
            path,
        }),
        ServerCommands::Uninstall => uninstall(),
        ServerCommands::Status { json } => status(json),
        ServerCommands::Restart => restart(),
        ServerCommands::Token { rotate } => print_token(rotate),
    }
}

/// The service of this system, for the `conductor server` command `command`.
fn service(command: &str) -> Result<Service> {
    Ok(Service::new(system_manager(command)?, conductor_dir()))
}

fn install(options: InstallOptions) -> Result<()> {
    let service = service("install")?;
    let replaced_path = service.installed_path()?;
    let (spec, warnings) = Caller::current()?.spec(options, replaced_path.as_deref())?;
    let plan = service.plan_install(spec, &list_live())?;
    // The server makes the same check when it starts. Making it here keeps a configuration it
    // refuses from being started over and over.
    let host = plan.spec.address().ip();
    conductor_server::auth::check_bind(host, plan.has_token, plan.spec.allow_plain_http)
        .map_err(|e| anyhow!("nothing is installed, since the server would refuse this: {e}"))?
        .log(host);
    for warning in &warnings {
        eprintln!("warning: {warning}");
    }
    for change in &plan.changes {
        eprintln!("note: {change}");
    }
    let started = service.install(plan)?;
    for note in &started.notes {
        eprintln!("note: {note}");
    }
    println!(
        "Installed {LABEL} ({})",
        service.definition_path().display()
    );
    print_started(&service, &started)
}

fn restart() -> Result<()> {
    let service = service("restart")?;
    let started = service.restart(&list_live())?;
    println!("Restarted {LABEL}");
    print_started(&service, &started)
}

/// What a person wants to know about a server that just started.
fn print_started(service: &Service, started: &Started) -> Result<()> {
    let status = service.status(&list_live(), &[])?;
    let build = build_of(&status).map_or(String::new(), |build| format!(", build {build}"));
    println!(
        "Running at http://{} (pid {}{build})",
        started.address, started.pid
    );
    println!("Log: {}", status.log.display());
    Ok(())
}

fn uninstall() -> Result<()> {
    let service = service("uninstall")?;
    if service.uninstall()? {
        println!(
            "Stopped {LABEL} and removed {}",
            service.definition_path().display()
        );
    } else {
        println!("{LABEL} isn't installed; nothing to do");
    }
    Ok(())
}

fn status(json: bool) -> Result<()> {
    let status = service("status")?.status(&list_live(), &stale_processes())?;
    if json {
        println!("{}", serde_json::to_string_pretty(&status)?);
    } else {
        print!("{}", status_text(&status));
    }
    Ok(())
}

fn build_of(status: &Status) -> Option<String> {
    let build = status.build.as_ref()?;
    Some(format!("{} ({})", build.git_sha, build.version))
}

fn status_text(status: &Status) -> String {
    let mut lines = Vec::new();
    if let Some(other) = &status.loaded_from {
        lines.push(format!(
            "{LABEL} is loaded from {}, which conductor leaves alone",
            other.display()
        ));
    }
    if !status.installed {
        lines.push(format!(
            "Not installed. Install it with `conductor server install` ({})",
            status.plist.display()
        ));
    }
    if status.installed || status.loaded {
        lines.push(match (status.pid, status.loaded) {
            (Some(pid), _) => format!("Running (pid {pid})"),
            (None, true) => {
                "Not running: launchd starts it again after a pause; see the log".into()
            }
            (None, false) => "Not running: launchd hasn't loaded it. Start it with `conductor \
                              server restart`"
                .into(),
        });
    }
    if let Some(address) = &status.address {
        lines.push(format!("Address: http://{address}"));
    }
    if let Some(build) = build_of(status) {
        lines.push(format!("Build: {build}"));
    }
    if status.runs_conductor_web {
        lines.push(
            "It runs the old conductor-web: replace it with `conductor server install`".into(),
        );
    } else if status.stale {
        let reason = status.stale_reason.as_deref().unwrap_or("unknown reason");
        lines.push(format!(
            "Older than the installed conductor ({reason}): run `conductor server restart`"
        ));
    }
    if status.installed {
        lines.push(format!("Agent: {}", status.plist.display()));
        lines.push(format!("Log: {}", status.log.display()));
    }
    lines.join("\n") + "\n"
}

/// Only the token goes to stdout, so `$(conductor server token)` captures it; notes go to stderr.
/// The token is never logged.
fn print_token(rotate: bool) -> Result<()> {
    server_token::refuse_old_env(std::env::var_os(server_token::OLD_ENV_VAR))?;
    let file = server_token::resolve_file(conductor_dir())?;
    if let Some(warning) = &file.warning {
        eprintln!("warning: {warning}");
    }
    let path = file.path;
    let token = if rotate {
        let token = server_token::rotate(&path)?;
        eprintln!(
            "Wrote a new token to {}. Restart the server to use it.",
            path.display()
        );
        token
    } else {
        let (token, created) = server_token::get_or_create(&path)?;
        if created {
            eprintln!(
                "Created {} (mode 0600). Restart the server to require it.",
                path.display()
            );
        }
        token
    };
    let env_set = std::env::var_os(server_token::ENV_VAR)
        .is_some_and(|v| !v.to_string_lossy().trim().is_empty());
    if env_set {
        eprintln!(
            "warning: {} is set; the server uses it instead of {}.",
            server_token::ENV_VAR,
            path.display()
        );
    }
    println!("{token}");
    Ok(())
}

/// Fail for a command or option that went when the server moved into `conductor`, naming the new
/// one.
/// `conductor server key …` (#4533). `create` and `revoke` are a person's: in an agent's shell
/// (`CLAUDECODE=1`) core refuses them, and main.rs exits 74.
pub fn handle_key(
    command: ServerKeyCommands,
    conn: &rusqlite::Connection,
    config: &conductor_core::config::Config,
) -> Result<()> {
    use conductor_core::server_keys::{self, KeyList};
    let caller = conductor_core::queue::Caller::from_cli(None, config);
    let now = chrono::Utc::now();
    match command {
        ServerKeyCommands::Create { name, role } => {
            let created = server_keys::create(conn, &name, role, &caller, now)?;
            // The key alone on stdout, so `| pbcopy` keeps it off the screen.
            println!("{}", created.secret);
            eprintln!(
                "Made the {} key \"{}\". It isn't shown again.",
                created.key.role, created.key.name
            );
        }
        ServerKeyCommands::List { json } => {
            let keys = server_keys::list(conn)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&KeyList { keys })?);
            } else if keys.is_empty() {
                println!("No server keys. Make one with `conductor server key create <name>`.");
            } else {
                print!("{}", key_table(&keys));
            }
        }
        ServerKeyCommands::Revoke { name } => {
            let key = server_keys::revoke(conn, &name, &caller, now)?;
            println!(
                "Revoked the {} key \"{}\" ({}).",
                key.role, key.name, key.id
            );
        }
    }
    Ok(())
}

/// `server key list` as a table: id, name, role, created, last used and revoked.
fn key_table(keys: &[conductor_core::server_keys::ServerKey]) -> String {
    let rows: Vec<[String; 6]> = keys
        .iter()
        .map(|k| {
            [
                k.id.clone(),
                k.name.clone(),
                k.role.to_string(),
                k.created_at.clone(),
                k.last_used_at.clone().unwrap_or_else(|| "never".into()),
                k.revoked_at.clone().unwrap_or_else(|| "in use".into()),
            ]
        })
        .collect();
    let header = ["ID", "NAME", "ROLE", "CREATED", "LAST USED", "REVOKED"].map(String::from);
    let mut widths = header.clone().map(|h| h.chars().count());
    for row in &rows {
        for (width, cell) in widths.iter_mut().zip(row) {
            *width = (*width).max(cell.chars().count());
        }
    }
    let mut out = String::new();
    for row in std::iter::once(&header).chain(&rows) {
        let cells: Vec<String> = row
            .iter()
            .zip(widths)
            .map(|(cell, width)| format!("{cell:<width$}"))
            .collect();
        out.push_str(cells.join("  ").trim_end());
        out.push('\n');
    }
    out
}

pub fn refuse_old_names(command: &Commands) -> Result<()> {
    match command {
        Commands::Web { .. } => bail!(
            "`conductor web` is now `conductor server`: `conductor server token` prints the \
             token, and `conductor server run` starts the server"
        ),
        Commands::Dev {
            command: DevCommands::Reinstall { web: true, .. },
        } => bail!(
            "`--web` was removed: the CLI install covers the server (`conductor server run`). \
             Run `conductor dev reinstall` without it"
        ),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use conductor_core::server_service::Build;

    fn running() -> Status {
        Status {
            installed: true,
            loaded: true,
            running: true,
            pid: Some(7),
            address: Some("127.0.0.1:3000".into()),
            host: None,
            port: None,
            allow_plain_http: false,
            program: Some("/bin/conductor".into()),
            runs_conductor_web: false,
            build: Some(Build {
                version: "0.43.0".into(),
                git_sha: "abc1234".into(),
            }),
            stale: false,
            stale_reason: None,
            plist: "/agents/x.plist".into(),
            log: "/logs/server.log".into(),
            loaded_from: None,
        }
    }

    #[test]
    fn the_status_names_the_process_address_build_and_log() {
        assert_eq!(
            status_text(&running()),
            "Running (pid 7)\nAddress: http://127.0.0.1:3000\nBuild: abc1234 (0.43.0)\n\
             Agent: /agents/x.plist\nLog: /logs/server.log\n"
        );
    }

    #[test]
    fn the_status_says_what_to_run_next() {
        let stale = status_text(&Status {
            stale: true,
            stale_reason: Some("binary on disk is build def5678".into()),
            ..running()
        });
        assert!(stale.contains("def5678"), "{stale}");
        assert!(stale.contains("`conductor server restart`"), "{stale}");
        let old = status_text(&Status {
            stale: true,
            runs_conductor_web: true,
            ..running()
        });
        assert!(old.contains("`conductor server install`"), "{old}");
        assert!(!old.contains("restart"), "{old}");
        let none = status_text(&Status {
            installed: false,
            loaded: false,
            running: false,
            pid: None,
            address: None,
            build: None,
            ..running()
        });
        assert!(none.starts_with("Not installed."), "{none}");
        assert_eq!(none.lines().count(), 1, "{none}");
    }
}
