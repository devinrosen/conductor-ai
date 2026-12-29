use std::io::{BufRead, IsTerminal, Write};

use anyhow::{anyhow, bail, Result};
use serde::Serialize;

use conductor_core::config::conductor_dir;
use conductor_core::process_registry::{list_live, stale_processes};
use conductor_core::server_keys;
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
    // Keys that can't be read count as checked: refusing to install is the safe side.
    let keys_ever = match read_keys() {
        Ok(count) => count.ever,
        Err(_) => true,
    };
    conductor_server::auth::check_bind(
        host,
        plan.has_token || keys_ever,
        plan.spec.allow_plain_http,
    )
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
    let keys = KeysState::of(read_keys(), token_set_up()?);
    if json {
        let out = StatusJson {
            status: &status,
            keys: keys.json(),
        };
        println!("{}", serde_json::to_string_pretty(&out)?);
    } else {
        print!("{}", status_text(&status, &keys));
    }
    Ok(())
}

/// The server's keys, read without migrating or making the database: none when there is no
/// database yet.
fn read_keys() -> Result<server_keys::KeyCount> {
    let db = conductor_core::config::db_path();
    match conductor_core::db::open_database_read_only(&db)? {
        Some(conn) => Ok(server_keys::count_if_present(&conn)?),
        None => Ok(server_keys::KeyCount {
            in_use: 0,
            ever: false,
        }),
    }
}

/// Whether a server token is set up, which the server stores as a key at its start: a non-blank
/// `CONDUCTOR_SERVER_TOKEN`, or a token file under either name.
fn token_set_up() -> Result<bool> {
    let env_set = std::env::var_os(server_token::ENV_VAR)
        .is_some_and(|v| !v.to_string_lossy().trim().is_empty());
    Ok(env_set || server_token::peek(conductor_dir())?.is_some())
}

/// What `server status` says of the keys.
#[derive(Debug, PartialEq, Eq)]
enum KeysState {
    /// Never a key, and no token: callers aren't checked.
    Never,
    /// Never a key yet, but a token that the server stores as one when it starts.
    TokenNotStored,
    /// This many keys in use (one or more).
    InUse(u64),
    /// There were keys, and every one is revoked: every caller is refused.
    AllRevoked,
    /// The keys can't be read, so the server refuses every caller.
    Unreadable(String),
}

/// `keys` in `server status --json`.
#[derive(Debug, PartialEq, Eq, Serialize)]
struct KeysJson {
    in_use: u64,
    callers_checked: bool,
}

/// `server status --json`: the service's status, and `keys` beside its fields.
#[derive(Serialize)]
struct StatusJson<'a> {
    #[serde(flatten)]
    status: &'a Status,
    /// `null` when the keys can't be read.
    keys: Option<KeysJson>,
}

impl KeysState {
    fn of(count: Result<server_keys::KeyCount>, token_set_up: bool) -> Self {
        match count {
            Err(e) => KeysState::Unreadable(format!("{e:#}")),
            Ok(count) if count.in_use > 0 => KeysState::InUse(count.in_use),
            Ok(count) if count.ever => KeysState::AllRevoked,
            Ok(_) if token_set_up => KeysState::TokenNotStored,
            Ok(_) => KeysState::Never,
        }
    }

    fn line(&self) -> String {
        match self {
            KeysState::Never => "Keys: none, so callers aren't checked. Make the first one with \
                                 `conductor server key create <name>`"
                .into(),
            KeysState::TokenNotStored => format!(
                "Keys: none yet. The server stores its token as the key \"{}\" when it starts",
                server_keys::TOKEN_KEY_NAME
            ),
            KeysState::InUse(n) => format!("Keys: {n} in use"),
            KeysState::AllRevoked => "Keys: none in use, so every caller is refused. Make one \
                                      with `conductor server key create <name>`"
                .into(),
            KeysState::Unreadable(e) => {
                format!("Keys: can't be read, so every caller is refused ({e})")
            }
        }
    }

    fn json(&self) -> Option<KeysJson> {
        let (in_use, callers_checked) = match self {
            KeysState::Never => (0, false),
            KeysState::TokenNotStored | KeysState::AllRevoked => (0, true),
            KeysState::InUse(n) => (*n, true),
            KeysState::Unreadable(_) => return None,
        };
        Some(KeysJson {
            in_use,
            callers_checked,
        })
    }
}

fn build_of(status: &Status) -> Option<String> {
    let build = status.build.as_ref()?;
    Some(format!("{} ({})", build.git_sha, build.version))
}

fn status_text(status: &Status, keys: &KeysState) -> String {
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
    lines.push(keys.line());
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
    use conductor_core::server_keys::{KeyList, KeyRole};
    let caller = conductor_core::queue::Caller::from_cli(None, config);
    let now = chrono::Utc::now();
    match command {
        ServerKeyCommands::Create { name, role, yes } => {
            // Ask only a person, for a key core would make: an agent, an empty name and a
            // machine key first are refused by core anyway. With a token set up, or once there
            // was a key, callers without one are refused already.
            let first = !caller.is_limited()
                && role == KeyRole::Person
                && !name.trim().is_empty()
                && !server_keys::ever_had_key(conn)?
                && !token_set_up()?;
            if first {
                let stdin = std::io::stdin();
                let is_tty = stdin.is_terminal();
                let answer =
                    confirm_first_key(yes, is_tty, &mut stdin.lock(), &mut std::io::stderr())?;
                if let FirstKey::Refused(message) = answer {
                    eprintln!("{message}");
                    std::process::exit(1);
                }
            }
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
            if key.name == server_keys::TOKEN_KEY_NAME {
                forget_token()?;
            }
        }
    }
    Ok(())
}

/// What [`confirm_first_key`] decided.
#[derive(Debug, PartialEq, Eq)]
enum FirstKey {
    Make,
    /// Make no key: print this on stderr and exit 1.
    Refused(&'static str),
}

const FIRST_KEY_NOTICE: &str =
    "This is the first key. From now on the server refuses every caller without one.";
const FIRST_KEY_PROMPT: &str = "Make it? [y/N] ";
const NO_KEY_MADE: &str = "No key was made.";
const FIRST_KEY_NEEDS_YES: &str = "This is the first key, and it closes the server to callers \
    without one. Pass --yes to make it.";

/// Ask on `err` whether to make the first key, which closes the server to callers without one,
/// and read the answer from `input`. `yes` (`--yes`) makes it without asking; without a terminal
/// (`is_tty` false) nobody can answer, so it is refused.
fn confirm_first_key(
    yes: bool,
    is_tty: bool,
    input: &mut impl BufRead,
    err: &mut impl Write,
) -> std::io::Result<FirstKey> {
    if yes {
        return Ok(FirstKey::Make);
    }
    if !is_tty {
        return Ok(FirstKey::Refused(FIRST_KEY_NEEDS_YES));
    }
    writeln!(err, "{FIRST_KEY_NOTICE}")?;
    write!(err, "{FIRST_KEY_PROMPT}")?;
    err.flush()?;
    let mut answer = String::new();
    input.read_line(&mut answer)?;
    Ok(match answer.trim().to_ascii_lowercase().as_str() {
        "y" | "yes" => FirstKey::Make,
        _ => FirstKey::Refused(NO_KEY_MADE),
    })
}

/// After `server-token` is revoked: delete the token file, so the server doesn't read the token
/// again. A variable that is still set can't bring the key back (its digest stays revoked), but
/// it is no longer needed.
fn forget_token() -> Result<()> {
    let path = server_token::resolve_file(conductor_dir())?.path;
    match std::fs::remove_file(&path) {
        Ok(()) => eprintln!("Deleted {}.", path.display()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(anyhow!("can't delete {}: {e}", path.display())),
    }
    let env_set = std::env::var_os(server_token::ENV_VAR)
        .is_some_and(|v| !v.to_string_lossy().trim().is_empty());
    if env_set {
        eprintln!(
            "note: {} is still set. The revoked token stays refused; unset it when you can.",
            server_token::ENV_VAR
        );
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
            status_text(&running(), &KeysState::InUse(2)),
            "Running (pid 7)\nAddress: http://127.0.0.1:3000\nBuild: abc1234 (0.43.0)\n\
             Keys: 2 in use\nAgent: /agents/x.plist\nLog: /logs/server.log\n"
        );
    }

    #[test]
    fn the_status_says_what_to_run_next() {
        let keys = KeysState::InUse(1);
        let stale = Status {
            stale: true,
            stale_reason: Some("binary on disk is build def5678".into()),
            ..running()
        };
        let stale = status_text(&stale, &keys);
        assert!(stale.contains("def5678"), "{stale}");
        assert!(stale.contains("`conductor server restart`"), "{stale}");
        let old = Status {
            stale: true,
            runs_conductor_web: true,
            ..running()
        };
        let old = status_text(&old, &keys);
        assert!(old.contains("`conductor server install`"), "{old}");
        assert!(!old.contains("restart"), "{old}");
        let none = Status {
            installed: false,
            loaded: false,
            running: false,
            pid: None,
            address: None,
            build: None,
            ..running()
        };
        let none = status_text(&none, &keys);
        assert!(none.starts_with("Not installed."), "{none}");
        // The keys are the database's, so they are there without a server too.
        assert_eq!(none.lines().count(), 2, "{none}");
        assert_eq!(none.lines().nth(1), Some("Keys: 1 in use"), "{none}");
    }

    fn count(in_use: u64, ever: bool) -> Result<server_keys::KeyCount> {
        Ok(server_keys::KeyCount { in_use, ever })
    }

    fn keys_line(state: &KeysState) -> String {
        let text = status_text(&running(), state);
        text.lines()
            .find(|line| line.starts_with("Keys: "))
            .unwrap_or_else(|| panic!("no Keys line: {text}"))
            .to_string()
    }

    fn keys_json(state: &KeysState) -> serde_json::Value {
        let status = running();
        let out = serde_json::to_value(StatusJson {
            status: &status,
            keys: state.json(),
        })
        .unwrap();
        // The status's own fields stay as they are.
        let mut without = out.as_object().unwrap().clone();
        without.remove("keys");
        assert_eq!(
            serde_json::Value::Object(without),
            serde_json::to_value(&status).unwrap()
        );
        out["keys"].clone()
    }

    #[test]
    fn the_status_shows_a_server_that_never_had_a_key() {
        let state = KeysState::of(count(0, false), false);
        assert_eq!(state, KeysState::Never);
        assert_eq!(
            keys_line(&state),
            "Keys: none, so callers aren't checked. Make the first one with \
             `conductor server key create <name>`"
        );
        assert_eq!(
            keys_json(&state),
            serde_json::json!({ "in_use": 0, "callers_checked": false })
        );
    }

    #[test]
    fn the_status_shows_the_keys_in_use() {
        let state = KeysState::of(count(2, true), false);
        assert_eq!(keys_line(&state), "Keys: 2 in use");
        assert_eq!(
            keys_json(&state),
            serde_json::json!({ "in_use": 2, "callers_checked": true })
        );
    }

    #[test]
    fn the_status_shows_every_key_revoked() {
        let state = KeysState::of(count(0, true), true);
        assert_eq!(
            keys_line(&state),
            "Keys: none in use, so every caller is refused. Make one with \
             `conductor server key create <name>`"
        );
        assert_eq!(
            keys_json(&state),
            serde_json::json!({ "in_use": 0, "callers_checked": true })
        );
    }

    #[test]
    fn the_status_shows_keys_that_cant_be_read() {
        let state = KeysState::of(Err(anyhow!("disk I/O error")), false);
        assert_eq!(
            keys_line(&state),
            "Keys: can't be read, so every caller is refused (disk I/O error)"
        );
        assert_eq!(keys_json(&state), serde_json::Value::Null);
    }

    #[test]
    fn the_status_counts_a_token_not_stored_yet_as_checked() {
        let state = KeysState::of(count(0, false), true);
        assert_eq!(state, KeysState::TokenNotStored);
        assert!(keys_line(&state).contains("\"server-token\""));
        assert_eq!(
            keys_json(&state),
            serde_json::json!({ "in_use": 0, "callers_checked": true })
        );
    }

    fn ask(yes: bool, is_tty: bool, answer: &str) -> (FirstKey, String) {
        let mut input = std::io::Cursor::new(answer.as_bytes().to_vec());
        let mut err = Vec::new();
        let decided = confirm_first_key(yes, is_tty, &mut input, &mut err).unwrap();
        (decided, String::from_utf8(err).unwrap())
    }

    #[test]
    fn the_first_key_is_made_on_y_or_yes() {
        for answer in ["y\n", "yes\n", " Y \n", "YES"] {
            let (decided, err) = ask(false, true, answer);
            assert_eq!(decided, FirstKey::Make, "{answer:?}");
            assert_eq!(
                err,
                "This is the first key. From now on the server refuses every caller without \
                 one.\nMake it? [y/N] "
            );
        }
    }

    #[test]
    fn any_other_answer_makes_no_first_key() {
        for answer in ["n\n", "no\n", "\n", "", "yep\n"] {
            let (decided, _) = ask(false, true, answer);
            assert_eq!(decided, FirstKey::Refused("No key was made."), "{answer:?}");
        }
    }

    #[test]
    fn yes_makes_the_first_key_without_asking() {
        for is_tty in [true, false] {
            let (decided, err) = ask(true, is_tty, "n\n");
            assert_eq!(decided, FirstKey::Make);
            assert_eq!(err, "", "nothing is asked");
        }
    }

    #[test]
    fn without_a_terminal_the_first_key_needs_yes() {
        let (decided, err) = ask(false, false, "y\n");
        assert_eq!(
            decided,
            FirstKey::Refused(
                "This is the first key, and it closes the server to callers without one. \
                 Pass --yes to make it."
            )
        );
        assert_eq!(err, "", "nothing is asked");
    }
}
