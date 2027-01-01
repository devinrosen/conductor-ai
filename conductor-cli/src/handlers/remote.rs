//! `conductor server remote …`, and `queue status` and `needs-you` with `--server` (#4809). The
//! rules are [`conductor_core::server_remotes`]'s: this asks for the key and prints.

use std::io::{BufRead, IsTerminal};

use anyhow::Result;
use chrono::Utc;
use rusqlite::Connection;

use conductor_core::config::{conductor_dir, Config};
use conductor_core::queue::Caller;
use conductor_core::server_remotes::{
    self as remotes, AddRequest, RemoteInfo, RemoteSource, RemoteStatusRequest,
};

use super::needs_you::render_needs_you;
use super::queue::render_remote_status;
use crate::color::Painter;
use crate::commands::{Commands, QueueCommands, ServerCommands, ServerRemoteCommands};

/// Whether `command` is about other servers: its errors then exit with their own codes.
pub fn is_about_remotes(command: &Commands) -> bool {
    needs_no_database(command)
        || matches!(
            command,
            Commands::Server {
                command: ServerCommands::Remote { .. }
            }
        )
}

/// Whether `command` only reads another server or the list of them ([`handle_read`]).
pub fn needs_no_database(command: &Commands) -> bool {
    match command {
        Commands::NeedsYou { server, .. } => server.is_some(),
        Commands::Queue {
            command: QueueCommands::Status { server, .. },
        } => server.is_some(),
        Commands::Server {
            command: ServerCommands::Remote { command },
        } => matches!(command, ServerRemoteCommands::List { .. }),
        _ => false,
    }
}

/// Run a command for which [`needs_no_database`] holds.
pub fn handle_read(command: Commands) -> Result<()> {
    match command {
        Commands::NeedsYou {
            json,
            server: Some(server),
        } => needs_you(&server, json),
        Commands::Queue {
            command:
                QueueCommands::Status {
                    json,
                    all,
                    color,
                    repo,
                    base,
                    // That server sends only the unfinished items.
                    open: _,
                    brief,
                    server: Some(server),
                },
        } => {
            let request = RemoteStatusRequest {
                repos: repo,
                base,
                brief,
                all,
            };
            queue_status(&server, &request, json, Painter::stdout(color))
        }
        Commands::Server {
            command:
                ServerCommands::Remote {
                    command: ServerRemoteCommands::List { json },
                },
        } => list(json),
        _ => unreachable!("only the commands of needs_no_database"),
    }
}

/// `conductor server remote add` and `remove`. Both are a person's: in an agent's shell
/// (`CLAUDECODE=1`) core refuses them, and main.rs exits 74.
pub fn handle_change(
    command: ServerRemoteCommands,
    conn: &Connection,
    config: &Config,
) -> Result<()> {
    let caller = Caller::from_cli(None, config);
    let (dir, now) = (conductor_dir(), Utc::now());
    match command {
        ServerRemoteCommands::Add { name, url, replace } => {
            let request = AddRequest {
                name: &name,
                url: &url,
                replace,
            };
            let added = remotes::add(conn, dir, request, &caller, || Ok(read_key()?), now)?;
            println!(
                "Added {}: conductor {}, key \"{}\", which may only read.",
                added.remote.name, added.release, added.remote.key_name
            );
        }
        ServerRemoteCommands::Remove { name } => {
            let removed = remotes::remove(conn, dir, &name, &caller, now)?;
            println!(
                "Removed {}. Its key \"{}\" still works: revoke it on that server with `{}`.",
                removed.name,
                removed.key_name,
                removed.revoke_command()
            );
        }
        ServerRemoteCommands::List { .. } => unreachable!("remote list is dispatched in main()"),
    }
    Ok(())
}

fn list(json: bool) -> Result<()> {
    let list = remotes::list(conductor_dir())?;
    if json {
        println!("{}", serde_json::to_string_pretty(&list)?);
    } else if list.remotes.is_empty() {
        println!(
            "No other server is connected. Connect one with `conductor server remote add <name> \
             <url>`."
        );
    } else {
        print!("{}", remote_table(&list.remotes));
    }
    Ok(())
}

/// The servers, each with its address and its key's name.
fn remote_table(remotes: &[RemoteInfo]) -> String {
    let width = |title: &str, field: fn(&RemoteInfo) -> &str| {
        let widths = remotes.iter().map(|r| field(r).chars().count());
        widths.chain([title.len()]).max().unwrap_or_default()
    };
    let (w_name, w_url) = (width("NAME", |r| &r.name), width("ADDRESS", |r| &r.url));
    let line = |name: &str, url: &str, key: &str| {
        format!("{name:<w_name$}  {url:<w_url$}   {key}\n")
    };
    let mut out = line("NAME", "ADDRESS", "KEY");
    for r in remotes {
        out.push_str(&line(&r.name, &r.url, &r.key_name));
    }
    out
}

fn queue_status(
    server: &str,
    request: &RemoteStatusRequest,
    json: bool,
    painter: Painter,
) -> Result<()> {
    let queue = remotes::read_queue(conductor_dir(), server, request, Utc::now())?;
    let source = queue.source.clone();
    let shown = if json {
        format!("{}\n", serde_json::to_string_pretty(&queue.json)?)
    } else {
        render_remote_status(queue.text()?, request.brief, painter)
    };
    print_from(&source, &shown);
    Ok(())
}

fn needs_you(server: &str, json: bool) -> Result<()> {
    let answer = remotes::read_needs_you(conductor_dir(), server)?;
    let shown = if json {
        format!("{}\n", serde_json::to_string_pretty(&answer.json)?)
    } else {
        render_needs_you(&answer.report()?, Utc::now())
    };
    print_from(&answer.source, &shown);
    Ok(())
}

/// Print `shown`, after saying on stderr which server it came from: stdout keeps the form it has
/// without `--server`.
fn print_from(source: &RemoteSource, shown: &str) {
    eprintln!("{}", source.line());
    print!("{shown}");
}

/// Ask for the key on stderr without showing what is typed, or read a line of stdin when that
/// isn't a terminal.
fn read_key() -> std::io::Result<String> {
    let stdin = std::io::stdin();
    let mut line = String::new();
    if !stdin.is_terminal() {
        stdin.lock().read_line(&mut line)?;
        return Ok(line);
    }
    #[cfg(unix)]
    let _hidden = no_echo::NoEcho::start()?;
    eprint!("Key (not shown): ");
    let read = stdin.lock().read_line(&mut line);
    // The typed Enter wasn't shown either.
    eprintln!();
    read.map(|_| line)
}

#[cfg(unix)]
mod no_echo {
    use std::io::{Error, Result};

    /// Keeps the terminal on stdin from showing what is typed, until it is dropped.
    pub(super) struct NoEcho {
        before: libc::termios,
    }

    impl NoEcho {
        pub(super) fn start() -> Result<Self> {
            // SAFETY: a `termios` is plain data, and `tcgetattr` fills it.
            let mut before: libc::termios = unsafe { std::mem::zeroed() };
            // SAFETY: `before` lives through the call.
            if unsafe { libc::tcgetattr(libc::STDIN_FILENO, &mut before) } != 0 {
                return Err(Error::last_os_error());
            }
            let mut hidden = before;
            hidden.c_lflag &= !libc::ECHO;
            // SAFETY: `hidden` is a valid `termios` that lives through the call.
            if unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSAFLUSH, &hidden) } != 0 {
                return Err(Error::last_os_error());
            }
            Ok(NoEcho { before })
        }
    }

    impl Drop for NoEcho {
        fn drop(&mut self) {
            // SAFETY: `before` is what `tcgetattr` returned. A failure can't be told to anyone.
            unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &self.before) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_table_shows_the_name_the_address_and_the_keys_name() {
        let remote = RemoteInfo {
            name: "studio".into(),
            url: "https://studio.example.ts.net".into(),
            key_name: "laptop".into(),
        };
        assert_eq!(
            remote_table(&[remote]),
            "NAME    ADDRESS                         KEY\n\
             studio  https://studio.example.ts.net   laptop\n"
        );
    }
}
