//! `conductor server`: what a start refuses (a server token on a non-loopback plain-HTTP bind, a
//! `[server] hosts` entry that can't be a host, the names of 0.42 and older), a server that
//! answers, the names it takes from a fake `tailscale`, the token file of an older conductor moving
//! over, the rotation of the service's log, the service commands against a fake `launchctl`, and
//! the named keys of `server key create`, `list` and `revoke`, with their refusals and the
//! `server_key.created` hook.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use crate::common;
#[cfg(unix)]
use common::server::start_server_with;
use common::server::{
    fetch, fetch_with, get, start_server, start_server_at, start_server_with_env, status_of,
    Running, TIMEOUT,
};
use common::{apply_fixed_env, conductor_cmd};

/// Start `conductor server run` in `home` with `env`, which has to fail. Returns what it says.
fn refused_start(home: &Path, env: &[(&str, &str)]) -> String {
    let child = conductor_cmd(home)
        .args(["server", "run"])
        .env("CONDUCTOR_PORT", "0")
        .envs(env.iter().copied())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start conductor server run");
    let mut running = Running(child);

    // The process exits at once. Stop waiting if it doesn't, so a regression can't hang the suite.
    let deadline = Instant::now() + TIMEOUT;
    let status = loop {
        if let Some(status) = running.0.try_wait().unwrap() {
            break status;
        }
        assert!(
            Instant::now() < deadline,
            "conductor server run started instead of refusing {env:?}"
        );
        std::thread::sleep(Duration::from_millis(50));
    };

    let mut stderr = String::new();
    let mut pipe = running.0.stderr.take().unwrap();
    pipe.read_to_string(&mut stderr).unwrap();
    assert!(!status.success(), "exited successfully; stderr: {stderr}");
    stderr
}

/// Write `token` to `name` in `home`, as conductor does (mode 0600).
fn put_token(home: &Path, name: &str, token: &str) -> PathBuf {
    let path = home.join(name);
    std::fs::write(&path, format!("{token}\n")).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    path
}

/// A first port that another program holds: the helper moves on to another port, and what answers
/// there is the server of the given home, the only one that knows its token.
#[test]
fn the_server_helper_moves_on_from_a_taken_port() {
    let holder = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let taken = holder.local_addr().unwrap().port();
    let home = tempfile::tempdir().unwrap();
    put_token(home.path(), "web-token", "paired");

    let config = "[server]\ntailscale_hosts = false\n";
    let (_running, port) =
        start_server_at(home.path(), config, &[], &[], Stdio::null(), Some(taken));

    assert_ne!(port, taken);
    let (status, repos) = fetch(port, "/api/repos", Some("paired"));
    assert_eq!(status, "200", "{repos}");
    drop(holder);
}

/// A server that exits for another reason than a taken port fails the helper at once, with what
/// the server said.
#[test]
fn the_server_helper_fails_at_once_when_the_server_exits_for_another_reason() {
    let home = tempfile::tempdir().unwrap();
    let started = Instant::now();
    let failed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        start_server_at(home.path(), "[server\n", &[], &[], Stdio::null(), None)
    }));
    let took = started.elapsed();

    let Err(panic) = failed else {
        panic!("the helper started a server with a config.toml that doesn't parse");
    };
    let message = panic
        .downcast_ref::<String>()
        .cloned()
        .or_else(|| panic.downcast_ref::<&str>().map(|s| s.to_string()))
        .unwrap_or_default();
    assert!(message.contains("conductor server run exited"), "{message}");
    assert!(message.contains("config error"), "{message}");
    assert!(took < Duration::from_secs(15), "took {took:?}: {message}");
}

#[test]
fn token_on_non_loopback_bind_is_refused_without_allow_plain_http() {
    let home = tempfile::tempdir().unwrap();
    let env = [
        ("CONDUCTOR_HOST", "0.0.0.0"),
        ("CONDUCTOR_SERVER_TOKEN", "x"),
    ];
    let stderr = refused_start(home.path(), &env);
    assert!(stderr.contains("--allow-plain-http"), "stderr: {stderr}");
    // The check runs before the database opens and before the bind: the refused start leaves no
    // database behind.
    assert!(!home.path().join("conductor.db").exists());
}

#[test]
fn a_web_host_that_can_never_match_is_refused() {
    let home = tempfile::tempdir().unwrap();
    let config = "[server]\nhosts = [\"https://mac.example.ts.net\"]\n";
    std::fs::write(home.path().join("config.toml"), config).unwrap();
    let stderr = refused_start(home.path(), &[]);
    assert!(stderr.contains("`[server] hosts`"), "stderr: {stderr}");
    assert!(
        stderr.contains("https://mac.example.ts.net"),
        "stderr: {stderr}"
    );
}

#[test]
fn the_old_token_variable_is_refused_naming_the_new_one() {
    let home = tempfile::tempdir().unwrap();
    // Also when the new one is set: a leftover would be ignored without a word.
    for env in [
        &[("CONDUCTOR_WEB_TOKEN", "x")][..],
        &[
            ("CONDUCTOR_WEB_TOKEN", "x"),
            ("CONDUCTOR_SERVER_TOKEN", "y"),
        ],
    ] {
        let stderr = refused_start(home.path(), env);
        assert!(
            stderr.contains("CONDUCTOR_WEB_TOKEN is now CONDUCTOR_SERVER_TOKEN"),
            "stderr: {stderr}"
        );
    }
    assert!(!home.path().join("conductor.db").exists());
}

#[test]
fn an_old_config_section_is_refused_naming_the_file_and_line() {
    let home = tempfile::tempdir().unwrap();
    let config = home.path().join("config.toml");
    std::fs::write(&config, "\n[web]\ntailscale_hosts = false\n").unwrap();
    let expected = format!("{}:2: the [web] section is now [server]", config.display());

    let stderr = refused_start(home.path(), &[]);
    assert!(stderr.contains(&expected), "stderr: {stderr}");
    let out = conductor_cmd(home.path())
        .args(["repo", "list"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains(&expected), "{stderr}");

    // Editing the named line is all it takes.
    std::fs::write(&config, "\n[server]\ntailscale_hosts = false\n").unwrap();
    let out = conductor_cmd(home.path())
        .args(["repo", "list"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
}

#[test]
fn the_old_command_and_install_option_fail_naming_what_replaced_them() {
    let home = tempfile::tempdir().unwrap();
    for (args, expected) in [
        (&["web", "token"][..], "conductor server key create"),
        (&["web", "--help"], "conductor server run"),
        (&["web"], "conductor server run"),
        (
            &["dev", "reinstall", "--web"],
            "the CLI install covers the server",
        ),
    ] {
        let out = conductor_cmd(home.path()).args(args).output().unwrap();
        assert!(!out.status.success(), "{args:?} succeeded");
        assert!(out.stdout.is_empty(), "{args:?} printed to stdout");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains(expected), "{args:?}: {stderr}");
    }
    // Nothing ran: no token, no database.
    assert!(!home.path().join("server-token").exists());
    assert!(!home.path().join("conductor.db").exists());
}

/// The whole of it: the server answers `/health`, a route and the live events, with the token a
/// 0.42 server had, and is registered as a `server`.
#[test]
fn server_run_answers_with_the_token_of_an_older_conductor() {
    let home = tempfile::tempdir().unwrap();
    let old = put_token(home.path(), "web-token", "paired");

    let (running, port) = start_server(home.path());

    let (status, health) = fetch(port, "/health", None);
    assert_eq!(status, "200", "{health}");
    assert!(health.contains("\"version\""), "{health}");
    assert_eq!(fetch(port, "/api/repos", None).0, "401");
    let (status, repos) = fetch(port, "/api/repos", Some("paired"));
    assert_eq!(status, "200", "{repos}");
    // The events never end, so read only the status.
    let mut events = get(port, "/api/events", Some("paired")).unwrap();
    assert_eq!(status_of(&mut events), "200");

    assert!(!old.exists());
    let moved = home.path().join("server-token");
    assert_eq!(std::fs::read_to_string(&moved).unwrap(), "paired\n");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&moved).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    let out = conductor_cmd(home.path())
        .args(["dev", "processes", "--json"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let processes: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(processes[0]["kind"], "server", "{processes}");
    assert_eq!(processes[0]["pid"], running.0.id(), "{processes}");
}

/// Start the server with a fake `tailscale` that runs `script`. Returns the status of a `/health`
/// under the name `mac.example.ts.net`, and the log of the start.
#[cfg(unix)]
fn start_with_tailscale(script: &str) -> (String, String) {
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let bin = fake_program(dir.path(), "tailscale", &format!("#!/bin/sh\n{script}\n"));
    let log = dir.path().join("log");
    let stdout = std::fs::File::create(&log).unwrap();
    let (_running, port) = start_server_with(home.path(), "", &[&bin], stdout.into());

    assert_eq!(fetch(port, "/health", None).0, "200");
    let mut stream = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream.set_read_timeout(Some(TIMEOUT)).unwrap();
    write!(
        stream,
        "GET /health HTTP/1.1\r\nHost: mac.example.ts.net\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let status = status_of(&mut std::io::BufReader::new(stream));
    (status, std::fs::read_to_string(&log).unwrap())
}

#[cfg(unix)]
#[test]
fn the_names_of_a_tailscale_that_has_to_be_told_it_is_the_cli_are_accepted() {
    let (status, log) = start_with_tailscale(
        "if [ \"$TAILSCALE_BE_CLI\" = 1 ]; then\n\
         echo '{\"Self\": {\"DNSName\": \"mac.example.ts.net.\"}}'\n\
         else echo 'The Tailscale GUI failed to start'; fi",
    );
    assert_eq!(status, "200", "{log}");
    let accepted = log.lines().find(|l| l.contains("Accepted host names"));
    assert!(accepted.unwrap().contains("mac.example.ts.net"), "{log}");
}

#[cfg(unix)]
#[test]
fn a_tailscale_that_prints_no_status_gives_a_warning_and_the_server_starts() {
    let (status, log) = start_with_tailscale("echo 'The Tailscale GUI failed to start: x'");
    assert_eq!(status, "403", "{log}");
    let line = log.lines().find(|l| l.contains("No Tailscale host names"));
    let line = line.unwrap_or_else(|| panic!("no line about it: {log}"));
    assert!(line.contains("WARN"), "{line}");
    assert!(
        line.contains("The Tailscale GUI failed to start: x"),
        "{line}"
    );
}

/// Started with its output appended to the service's log, as launchd does, and refused after a
/// line of its own.
#[cfg(unix)]
#[test]
fn a_full_service_log_is_moved_aside_at_the_start() {
    let home = tempfile::tempdir().unwrap();
    let config = "[server]\ntailscale_hosts = false\nhosts = [\"https://mac.example.ts.net\"]\n";
    std::fs::write(home.path().join("config.toml"), config).unwrap();
    let log = home.path().join("logs/conductor-server.log");
    let old = home.path().join("logs/conductor-server.log.1");
    std::fs::create_dir_all(log.parent().unwrap()).unwrap();
    let full = 10 * 1024 * 1024 + 1;
    std::fs::File::create(&log).unwrap().set_len(full).unwrap();

    let open = || std::fs::OpenOptions::new().append(true).open(&log).unwrap();
    let child = conductor_cmd(home.path())
        .args(["server", "run", "--host", "0.0.0.0", "--port", "0"])
        // The flags win, so these aren't even read.
        .env("CONDUCTOR_HOST", "not an address")
        .env("CONDUCTOR_PORT", "not a port")
        .stdin(Stdio::null())
        .stdout(open())
        .stderr(open())
        .spawn()
        .expect("start conductor server run");
    let mut running = Running(child);
    let deadline = Instant::now() + TIMEOUT;
    while running.0.try_wait().unwrap().is_none() {
        assert!(Instant::now() < deadline, "the server started");
        std::thread::sleep(Duration::from_millis(50));
    }

    assert_eq!(std::fs::metadata(&old).unwrap().len(), full);
    let text = std::fs::read_to_string(&log).unwrap();
    // The first line is from stdout, the error from stderr.
    assert!(text.contains("non-loopback address"), "{text}");
    assert!(text.contains("`[server] hosts`"), "{text}");
    assert!(!text.contains('\u{1b}'), "colour codes in the log: {text}");
}

/// `conductor server <args>` with the folder `bin` first on `PATH`. Every test of the service
/// commands goes through this, with a fake `launchctl` in `bin`: the agent's label is fixed, and a
/// scratch home alone would still reach the real launchd and the developer's own server.
fn service_cmd(home: &Path, bin: &Path, args: &[&str]) -> std::process::Output {
    assert!(bin.join("launchctl").exists(), "no fake launchctl");
    let mut cmd = conductor_cmd(home);
    apply_fixed_env(&mut cmd, home, &[bin]);
    cmd.arg("server").args(args).output().unwrap()
}

/// Put the fake `launchctl` with the content `script` into a new folder `bin` in `dir`.
fn fake_launchctl(dir: &Path, script: &str) -> PathBuf {
    fake_program(dir, "launchctl", script)
}

/// Put the program `name` with the content `script` into a new folder `bin` in `dir`. Another
/// process writes it: a test thread that forks while this one has the file open for writing would
/// make running it fail with "text file busy".
fn fake_program(dir: &Path, name: &str, script: &str) -> PathBuf {
    let bin = dir.join("bin");
    std::fs::create_dir(&bin).unwrap();
    let mut sh = std::process::Command::new("sh")
        .args(["-c", "cat > \"$1\" && chmod 755 \"$1\"", "sh"])
        .arg(bin.join(name))
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = sh.stdin.take().unwrap();
    stdin.write_all(script.as_bytes()).unwrap();
    drop(stdin);
    assert!(sh.wait().unwrap().success());
    bin
}

#[cfg(not(target_os = "macos"))]
#[test]
fn without_launchd_the_service_commands_say_so() {
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let bin = fake_launchctl(dir.path(), "#!/bin/sh\nexit 1\n");
    for name in ["install", "uninstall", "status", "restart"] {
        let out = service_cmd(home.path(), &bin, &[name]);
        assert!(!out.status.success(), "{name} succeeded");
        assert!(out.stdout.is_empty(), "{name}: {out:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        let expected = format!("`conductor server {name}` needs launchd, which only macOS has");
        assert!(stderr.contains(&expected), "{stderr}");
    }
    assert_eq!(std::fs::read_dir(home.path()).unwrap().count(), 0);
}

/// A `launchctl` with its state in the folder `@S@`, which really runs the agent's program, in the
/// environment of its caller.
#[cfg(target_os = "macos")]
const LAUNCHCTL: &str = r#"#!/bin/sh
S='@S@'
start() {
  plist=$(cat "$S/loaded")
  set --
  while arg=$(plutil -extract "ProgramArguments.$#" raw -o - "$plist" 2>/dev/null); do
    set -- "$@" "$arg"
  done
  log=$(plutil -extract StandardOutPath raw -o - "$plist")
  "$@" >> "$log" 2>&1 < /dev/null &
  echo $! > "$S/pid"
}
stop() { kill "$(cat "$S/pid")" 2>/dev/null; }
case "$1" in
  print)
    [ -f "$S/loaded" ] || exit 113
    printf 'x = {\n\tpath = %s\n' "$(cat "$S/loaded")"
    if kill -0 "$(cat "$S/pid")" 2>/dev/null; then printf '\tpid = %s\n' "$(cat "$S/pid")"; fi
    echo '}' ;;
  bootstrap) echo "$3" > "$S/loaded"; start ;;
  bootout) stop; rm "$S/loaded" ;;
  kickstart)
    stop
    while kill -0 "$(cat "$S/pid")" 2>/dev/null; do sleep 0.05; done
    start ;;
  enable | list) ;;
  *) exit 64 ;;
esac
"#;

/// Kills the agent a failed test leaves running.
#[cfg(target_os = "macos")]
struct Agent(PathBuf);

#[cfg(target_os = "macos")]
impl Drop for Agent {
    fn drop(&mut self) {
        if let Ok(pid) = std::fs::read_to_string(&self.0) {
            let _ = std::process::Command::new("kill")
                .arg(pid.trim())
                .stderr(Stdio::null())
                .status();
        }
    }
}

/// The whole of it on a Mac, but for launchd: the agent's own program answers.
#[cfg(target_os = "macos")]
#[test]
fn the_service_is_installed_restarted_and_removed() {
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let config = "[server]\ntailscale_hosts = false\n";
    std::fs::write(home.path().join("config.toml"), config).unwrap();
    let script = LAUNCHCTL.replace("@S@", dir.path().to_str().unwrap());
    let bin = fake_launchctl(dir.path(), &script);
    let _agent = Agent(dir.path().join("pid"));
    let run = |args: &[&str]| {
        let out = service_cmd(home.path(), &bin, args);
        assert!(out.status.success(), "{args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    let status =
        || -> serde_json::Value { serde_json::from_str(&run(&["status", "--json"])).unwrap() };

    assert_eq!(status()["installed"], false);
    assert!(run(&["uninstall"]).contains("isn't installed"));

    // A port that was free a moment ago can be taken by another test's server before the
    // service binds it: then try another one.
    let mut tries = 0;
    let (port, said) = loop {
        tries += 1;
        let port = std::net::TcpListener::bind(("127.0.0.1", 0))
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let out = service_cmd(home.path(), &bin, &["install", "--port", &port.to_string()]);
        if out.status.success() {
            break (port, String::from_utf8(out.stdout).unwrap());
        }
        let stderr = String::from_utf8_lossy(&out.stderr);
        let taken =
            stderr.contains("already listens on") || stderr.contains("Address already in use");
        assert!(taken && tries < 5, "install: {out:?}");
        let _ = service_cmd(home.path(), &bin, &["uninstall"]);
    };
    assert!(
        said.contains(&format!("http://127.0.0.1:{port} (pid ")),
        "{said}"
    );
    let installed = status();
    for (key, expected) in [
        ("installed", true),
        ("running", true),
        ("stale", false),
        ("runs_conductor_web", false),
    ] {
        assert_eq!(installed[key], expected, "{key}: {installed}");
    }
    assert_eq!(installed["port"], port, "{installed}");
    assert!(installed["build"]["git_sha"].is_string(), "{installed}");
    let plist = home
        .path()
        .join("Library/LaunchAgents/com.devinrosen.conductor-server.plist");
    // The caller's PATH has the folder of the fake launchctl first.
    let agent = std::fs::read_to_string(&plist).unwrap();
    assert!(agent.contains("/usr/local/bin:/usr/bin:/bin"), "{agent}");
    assert!(!agent.contains(bin.to_str().unwrap()), "{agent}");

    run(&["restart"]);
    let restarted = status();
    assert_eq!(restarted["running"], true, "{restarted}");
    assert_ne!(restarted["pid"], installed["pid"], "{restarted}");
    assert!(run(&["status"]).starts_with("Running (pid "));

    assert!(run(&["uninstall"]).contains("removed"));
    assert!(!plist.exists());
    assert_eq!(status()["loaded"], false);
    let log = std::fs::read_to_string(home.path().join("logs/conductor-server.log")).unwrap();
    assert!(!log.contains('\u{1b}'), "colour codes in the log: {log}");
}

// ── `conductor server key` (#4533) ──────────────────────────────────────────

/// `conductor server key <args>` in `home`, in an agent's shell when `agent`.
fn key_cmd(home: &Path, agent: bool, args: &[&str]) -> std::process::Output {
    let mut cmd = conductor_cmd(home);
    if agent {
        cmd.env("CLAUDECODE", "1");
    }
    cmd.args(["server", "key"])
        .args(args)
        .stdin(Stdio::null())
        .output()
        .expect("run conductor server key")
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// Make a key as a person, without the first key's question; returns what stdout had.
fn create_key(home: &Path, name: &str, role: &str) -> String {
    let out = key_cmd(home, false, &["create", name, "--role", role, "--yes"]);
    assert!(out.status.success(), "stderr: {}", text(&out.stderr));
    text(&out.stdout)
}

/// `server key list --json`, parsed.
fn listed_keys(home: &Path, agent: bool) -> serde_json::Value {
    let out = key_cmd(home, agent, &["list", "--json"]);
    assert!(out.status.success(), "stderr: {}", text(&out.stderr));
    serde_json::from_slice(&out.stdout).expect("list --json prints JSON")
}

/// Every text value of every row of `server_keys`.
fn stored_key_values(home: &Path) -> Vec<String> {
    let conn = rusqlite::Connection::open_with_flags(
        home.join("conductor.db"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    let mut stmt = conn
        .prepare(
            "SELECT id, name, role, digest, created_at, last_used_at, revoked_at FROM server_keys",
        )
        .unwrap();
    let rows = stmt
        .query_map([], |r| {
            (0..7)
                .map(|i| r.get::<_, Option<String>>(i))
                .collect::<rusqlite::Result<Vec<_>>>()
        })
        .unwrap();
    rows.flat_map(|row| row.unwrap().into_iter().flatten())
        .collect()
}

fn is_key_line(line: &str) -> bool {
    line.strip_prefix("cdk_").is_some_and(|hex| {
        hex.len() == 64 && hex.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f'))
    })
}

#[test]
fn server_key_create_prints_only_the_key_and_stores_only_its_digest() {
    let home = tempfile::tempdir().unwrap();
    let out = key_cmd(home.path(), false, &["create", "iPhone", "--yes"]);
    assert!(out.status.success(), "stderr: {}", text(&out.stderr));
    let stdout = text(&out.stdout);
    let key = stdout.strip_suffix('\n').expect("one line");
    assert!(!key.contains('\n'), "stdout has one line: {stdout:?}");
    assert!(is_key_line(key), "stdout: {stdout:?}");
    let stderr = text(&out.stderr);
    assert!(
        stderr.contains("Made the person key \"iPhone\". It isn't shown again."),
        "stderr: {stderr}"
    );
    assert!(!stderr.contains(key), "the key is printed once");

    let values = stored_key_values(home.path());
    assert!(
        values.contains(&conductor_core::server_keys::digest_of(key)),
        "the digest is stored: {values:?}"
    );
    let hex = &key["cdk_".len()..];
    for value in &values {
        assert!(!value.contains(hex), "the key is in no column: {value}");
    }
}

#[test]
fn server_key_list_shows_every_key_without_key_or_digest() {
    let home = tempfile::tempdir().unwrap();
    // No keys.
    assert_eq!(
        listed_keys(home.path(), false),
        serde_json::json!({ "keys": [] })
    );

    let phone = create_key(home.path(), "iPhone", "person");
    let build = create_key(home.path(), "Build PC", "machine");
    let out = key_cmd(home.path(), false, &["revoke", "Build PC"]);
    assert!(out.status.success(), "stderr: {}", text(&out.stderr));
    let build_again = create_key(home.path(), "Build PC", "machine");
    let secrets = [phone.trim(), build.trim(), build_again.trim()];

    let listed = listed_keys(home.path(), false);
    let keys = listed["keys"].as_array().expect("keys");
    assert_eq!(keys.len(), 3, "{listed}");
    for key in keys {
        let mut fields: Vec<&str> = key
            .as_object()
            .unwrap()
            .keys()
            .map(|k| k.as_str())
            .collect();
        fields.sort_unstable();
        assert_eq!(
            fields,
            [
                "created_at",
                "id",
                "last_used_at",
                "name",
                "revoked_at",
                "role"
            ],
            "{key}"
        );
        assert!(key["created_at"].as_str().is_some_and(|t| t.ends_with('Z')));
        assert!(key["last_used_at"].is_null());
    }
    assert_eq!(
        (keys[0]["name"].as_str(), keys[0]["role"].as_str()),
        (Some("iPhone"), Some("person"))
    );
    assert!(keys[0]["revoked_at"].is_null());
    // The two keys named "Build PC" are told apart by their id.
    let builds: Vec<&serde_json::Value> = keys.iter().filter(|k| k["name"] == "Build PC").collect();
    assert_eq!(builds.len(), 2);
    assert_ne!(builds[0]["id"], builds[1]["id"]);
    assert!(builds.iter().all(|k| k["role"] == "machine"));
    assert_eq!(
        builds
            .iter()
            .filter(|k| k["revoked_at"].is_string())
            .count(),
        1,
        "one is revoked, one in use"
    );

    let table = key_cmd(home.path(), false, &["list"]);
    assert!(table.status.success(), "stderr: {}", text(&table.stderr));
    let table = text(&table.stdout);
    for key in keys {
        assert!(table.contains(key["id"].as_str().unwrap()), "{table}");
        assert!(
            table.contains(key["created_at"].as_str().unwrap()),
            "{table}"
        );
    }
    for word in ["iPhone", "Build PC", "person", "machine", "never", "in use"] {
        assert!(table.contains(word), "{word}: {table}");
    }
    let revoked_at = builds
        .iter()
        .find_map(|k| k["revoked_at"].as_str())
        .unwrap();
    assert!(table.contains(revoked_at), "{table}");

    let json = listed.to_string();
    for secret in secrets {
        let digest = conductor_core::server_keys::digest_of(secret);
        for shown in [&json, &table] {
            assert!(!shown.contains(&secret["cdk_".len()..]), "a key is shown");
            assert!(!shown.contains(&digest), "a digest is shown");
        }
    }
}

/// `server key <args>` fails with a message that has `part`.
fn assert_refused(home: &Path, args: &[&str], part: &str) {
    let out = key_cmd(home, false, args);
    let stderr = text(&out.stderr);
    assert!(!out.status.success(), "{args:?} succeeded");
    assert!(stderr.contains(part), "{args:?}: {stderr}");
    assert!(
        text(&out.stdout).is_empty(),
        "{args:?} printed {:?}",
        out.stdout
    );
}

#[test]
fn server_key_refuses_bad_names_roles_and_a_machine_key_first() {
    let home = tempfile::tempdir().unwrap();
    assert_refused(
        home.path(),
        &["create", "Build PC", "--role", "machine"],
        "the first key in use must be a person key",
    );
    assert_refused(home.path(), &["create", ""], "a key needs a name");
    assert_refused(home.path(), &["create", "   "], "a key needs a name");
    assert_refused(
        home.path(),
        &["create", "iPhone", "--role", "robot"],
        "give person or machine",
    );
    assert_refused(
        home.path(),
        &["revoke", "nope"],
        "no key in use is named \"nope\"",
    );
    assert_eq!(
        listed_keys(home.path(), false),
        serde_json::json!({ "keys": [] })
    );

    create_key(home.path(), "iPhone", "person");
    assert_refused(
        home.path(),
        &["create", "iPhone", "--role", "machine"],
        "a key in use is named \"iPhone\"",
    );
    assert_eq!(
        listed_keys(home.path(), false)["keys"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn server_key_revoke_keeps_the_row_and_frees_the_name() {
    let home = tempfile::tempdir().unwrap();
    create_key(home.path(), "iPhone", "person");
    let first = listed_keys(home.path(), false)["keys"][0].clone();

    let out = key_cmd(home.path(), false, &["revoke", "iPhone"]);
    assert!(out.status.success(), "stderr: {}", text(&out.stderr));
    assert!(text(&out.stdout).contains("Revoked the person key \"iPhone\""));

    let keys = listed_keys(home.path(), false)["keys"].clone();
    assert_eq!(keys.as_array().unwrap().len(), 1, "the row stays: {keys}");
    assert_eq!(keys[0]["id"], first["id"]);
    assert!(keys[0]["revoked_at"].is_string(), "{keys}");

    create_key(home.path(), "iPhone", "person");
    let keys = listed_keys(home.path(), false)["keys"].clone();
    assert_eq!(keys.as_array().unwrap().len(), 2, "{keys}");
    assert_eq!(keys[0]["id"], first["id"]);
    assert_ne!(keys[1]["id"], first["id"]);
    assert_eq!(keys[1]["name"], "iPhone");
    assert!(keys[1]["revoked_at"].is_null());
}

#[test]
fn server_key_create_and_revoke_exit_74_in_an_agents_shell_and_list_works() {
    let home = tempfile::tempdir().unwrap();
    create_key(home.path(), "iPhone", "person");
    for args in [&["create", "Laptop"][..], &["revoke", "iPhone"]] {
        let out = key_cmd(home.path(), true, args);
        let stderr = text(&out.stderr);
        assert_eq!(out.status.code(), Some(74), "{args:?}: {stderr}");
        assert!(
            stderr.contains("refused for an agent"),
            "{args:?}: {stderr}"
        );
        assert!(stderr.contains("server key"), "{args:?}: {stderr}");
        assert!(text(&out.stdout).is_empty(), "{args:?} printed a key");
    }

    // Nothing changed, and the agent can list.
    let keys = listed_keys(home.path(), true)["keys"].clone();
    assert_eq!(keys.as_array().unwrap().len(), 1, "{keys}");
    assert_eq!(keys[0]["name"], "iPhone");
    assert!(keys[0]["revoked_at"].is_null(), "{keys}");
    let out = key_cmd(home.path(), true, &["list"]);
    assert!(out.status.success(), "stderr: {}", text(&out.stderr));
    assert!(text(&out.stdout).contains("iPhone"));
}

// ── The first key, and the server checking keys (#4534) ─────────────────────

const FIRST_KEY_NEEDS_YES: &str = "This is the first key, and it closes the server to callers \
    without one. Pass --yes to make it.";

/// `server key <args>` in `home` with the variables `env`.
fn key_cmd_with_env(home: &Path, env: &[(&str, &str)], args: &[&str]) -> std::process::Output {
    conductor_cmd(home)
        .envs(env.iter().copied())
        .args(["server", "key"])
        .args(args)
        .stdin(Stdio::null())
        .output()
        .expect("run conductor server key")
}

fn key_count(home: &Path) -> usize {
    match listed_keys(home, false)["keys"].as_array() {
        Some(keys) => keys.len(),
        None => panic!("no keys array"),
    }
}

#[test]
fn the_first_key_without_a_terminal_needs_yes() {
    let home = tempfile::tempdir().unwrap();
    let out = key_cmd(home.path(), false, &["create", "iPhone"]);
    assert_eq!(out.status.code(), Some(1), "stderr: {}", text(&out.stderr));
    let stderr = text(&out.stderr);
    assert!(
        stderr.lines().any(|line| line == FIRST_KEY_NEEDS_YES),
        "stderr: {stderr}"
    );
    assert!(!stderr.contains("Error"), "no error prefix: {stderr}");
    assert!(text(&out.stdout).is_empty());
    assert_eq!(key_count(home.path()), 0, "no key was made");

    let out = key_cmd(home.path(), false, &["create", "iPhone", "--yes"]);
    assert!(out.status.success(), "stderr: {}", text(&out.stderr));
    assert!(is_key_line(text(&out.stdout).trim()));
    assert!(!text(&out.stderr).contains("first key"), "nothing is asked");
    assert_eq!(key_count(home.path()), 1);
}

#[test]
fn the_first_key_isnt_asked_about_with_a_token_file_or_variable() {
    let with_file = tempfile::tempdir().unwrap();
    put_token(with_file.path(), "server-token", "paired");
    let with_old_file = tempfile::tempdir().unwrap();
    put_token(with_old_file.path(), "web-token", "paired");
    let with_variable = tempfile::tempdir().unwrap();
    for (home, env) in [
        (with_file.path(), &[][..]),
        (with_old_file.path(), &[][..]),
        (
            with_variable.path(),
            &[("CONDUCTOR_SERVER_TOKEN", "paired")][..],
        ),
    ] {
        let out = key_cmd_with_env(home, env, &["create", "iPhone"]);
        let stderr = text(&out.stderr);
        assert!(out.status.success(), "{env:?}: {stderr}");
        assert!(!stderr.contains("first key"), "{env:?}: {stderr}");
        assert!(is_key_line(text(&out.stdout).trim()), "{env:?}");
    }
}

#[test]
fn the_first_key_isnt_asked_about_once_there_was_a_key() {
    let home = tempfile::tempdir().unwrap();
    create_key(home.path(), "iPhone", "person");
    // Another key while one is in use.
    let out = key_cmd(home.path(), false, &["create", "Laptop"]);
    assert!(out.status.success(), "stderr: {}", text(&out.stderr));
    // And once every key is revoked: callers are refused already.
    for name in ["iPhone", "Laptop"] {
        let out = key_cmd(home.path(), false, &["revoke", name]);
        assert!(out.status.success(), "stderr: {}", text(&out.stderr));
    }
    let out = key_cmd(home.path(), false, &["create", "iPad"]);
    assert!(out.status.success(), "stderr: {}", text(&out.stderr));
    assert!(!text(&out.stderr).contains("first key"));
    assert_eq!(key_count(home.path()), 3);
}

// ── `server_key.created` (#4537) ────────────────────────────────────────────

/// The `[[notify.hooks]]` entry on `server_key.created` that runs `run`, with `extra` lines.
fn key_hook_config(run: &str, extra: &str) -> String {
    format!("[[notify.hooks]]\non = \"server_key.created\"\nrun = '{run}'\n{extra}")
}

/// Write a `config.toml` to `home` whose hook appends every `RUNKON_NOTIFY_*` variable it gets,
/// sorted, and then `END`, to a file. Returns the file's path; it doesn't exist until a hook ran.
fn hook_writing_its_env(home: &Path) -> PathBuf {
    let out = home.join("hook.out");
    let run = format!(
        "env | grep ^RUNKON_NOTIFY_ | sort >> {0}; echo END >> {0}",
        out.display()
    );
    std::fs::write(home.join("config.toml"), key_hook_config(&run, "")).unwrap();
    out
}

#[test]
fn a_person_key_runs_the_hook_once_with_the_fields_and_without_the_key() {
    let home = tempfile::tempdir().unwrap();
    let out = hook_writing_its_env(home.path());
    let stdout = create_key(home.path(), "iPhone", "person");
    let key = stdout.trim();
    assert!(is_key_line(key), "stdout: {stdout:?}");

    let listed = listed_keys(home.path(), false);
    let row = &listed["keys"][0];
    let id = row["id"].as_str().unwrap();
    let created_at = row["created_at"].as_str().unwrap();

    let written = std::fs::read_to_string(&out).expect("the hook ran");
    let expected = format!(
        "RUNKON_NOTIFY_BODY=iPhone can now change everything on this server. Not you? Run: \
         conductor server key revoke \"iPhone\"\n\
         RUNKON_NOTIFY_FIELD_KEY_ID={id}\n\
         RUNKON_NOTIFY_FIELD_KEY_NAME=iPhone\n\
         RUNKON_NOTIFY_FIELD_KEY_ROLE=person\n\
         RUNKON_NOTIFY_FIELD_TIMESTAMP={created_at}\n\
         RUNKON_NOTIFY_KIND=server_key.created\n\
         RUNKON_NOTIFY_SEVERITY=warning\n\
         RUNKON_NOTIFY_TITLE=New person key\n\
         END\n"
    );
    assert_eq!(written, expected, "one run, with every field");
    assert!(!written.contains(key), "the hook never gets the key");
    assert!(!written.contains(&key["cdk_".len()..]));

    // A machine key adds nothing.
    create_key(home.path(), "ci", "machine");
    assert_eq!(std::fs::read_to_string(&out).unwrap(), expected);
}

#[test]
fn a_failing_or_slow_hook_doesnt_undo_or_fail_create() {
    for (name, run, extra) in [
        ("failing", "exit 1", ""),
        // Still running when create stops waiting: at most the 10 s default plus the grace.
        ("slow", "sleep 60", "timeout_ms = 200\n"),
    ] {
        let home = tempfile::tempdir().unwrap();
        std::fs::write(home.path().join("config.toml"), key_hook_config(run, extra)).unwrap();
        let started = Instant::now();
        let out = key_cmd(home.path(), false, &["create", "iPhone", "--yes"]);
        assert!(
            out.status.success(),
            "{name} hook: stderr: {}",
            text(&out.stderr)
        );
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "{name} hook: create waited for the hook past its deadline"
        );
        let key = text(&out.stdout);
        assert!(is_key_line(key.trim()), "{name} hook: stdout: {key:?}");
        let listed = listed_keys(home.path(), false);
        let keys = listed["keys"].as_array().unwrap();
        assert_eq!(keys.len(), 1, "{name} hook: {listed}");
        assert_eq!(keys[0]["name"], "iPhone");
        assert!(keys[0]["revoked_at"].is_null(), "{name} hook: {listed}");
    }
}

#[cfg(unix)]
#[test]
fn taking_over_the_old_token_runs_no_hook() {
    let home = tempfile::tempdir().unwrap();
    put_token(home.path(), "web-token", "paired");
    let out = home.path().join("hook.out");
    let run = format!("echo ran >> {}", out.display());
    let config = format!(
        "[server]\ntailscale_hosts = false\n\n{}",
        key_hook_config(&run, "")
    );
    let (running, port) = start_server_with(home.path(), &config, &[], Stdio::null());
    assert_eq!(fetch(port, "/api/repos", Some("paired")).0, "200");
    drop(running);

    assert_eq!(token_keys(home.path()).len(), 1, "the token was taken over");
    assert!(!out.exists(), "server-token sent server_key.created");
}

/// Start the server in `home` with `env`, its log in a file. Returns it, its port and the log's
/// path.
fn start_logged(home: &Path, env: &[(&str, &str)]) -> (Running, u16, PathBuf, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("log");
    let stdout = std::fs::File::create(&log).unwrap();
    let config = "[server]\ntailscale_hosts = false\n";
    let (running, port) = start_server_with_env(home, config, &[], env, stdout.into());
    (running, port, log, dir)
}

/// The keys named `server-token`, as `server key list --json` shows them.
fn token_keys(home: &Path) -> Vec<serde_json::Value> {
    let listed = listed_keys(home, false);
    listed["keys"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|k| k["name"] == "server-token")
        .cloned()
        .collect()
}

/// A change nothing can carry out: the cancel of a run that doesn't exist.
const A_CHANGE: &str = "/api/workflows/runs/01ARZ3NDEKTSV4RRFFQ69G5FAV/cancel";

/// The status code of an empty `POST path`, and everything after the status line.
fn post(port: u16, path: &str, token: Option<&str>) -> (String, String) {
    fetch_with("POST", port, path, token)
}

/// The body of a response, after its headers.
fn body_of(response: &str) -> &str {
    response.split_once("\r\n\r\n").map_or("", |(_, body)| body)
}

#[test]
fn a_token_file_goes_on_working_as_the_key_server_token() {
    let home = tempfile::tempdir().unwrap();
    put_token(home.path(), "server-token", "paired");
    let (running, port, _log, _dir) = start_logged(home.path(), &[]);
    assert_eq!(fetch(port, "/api/repos", Some("paired")).0, "200");
    assert_eq!(fetch(port, "/api/repos", None).0, "401");
    assert_eq!(fetch(port, "/api/repos", Some("wrong")).0, "401");
    // The token is a key, so a change with it gets past the check (and finds no run), and one
    // without it gets the empty 401 of a server with keys, not `server_has_no_key`.
    let (status, response) = post(port, A_CHANGE, Some("paired"));
    assert_ne!(status, "401", "{response}");
    assert!(!response.contains("server_has_no_key"), "{response}");
    let (status, response) = post(port, A_CHANGE, None);
    assert_eq!(status, "401", "{response}");
    assert_eq!(body_of(&response), "", "{response}");
    drop(running);

    let keys = token_keys(home.path());
    assert_eq!(keys.len(), 1, "{keys:?}");
    assert_eq!(keys[0]["role"], "person");
    assert!(keys[0]["revoked_at"].is_null());
}

#[test]
fn the_token_variable_goes_on_working_as_the_key_server_token() {
    let home = tempfile::tempdir().unwrap();
    let env = [("CONDUCTOR_SERVER_TOKEN", "paired")];
    let (running, port, _log, _dir) = start_logged(home.path(), &env);
    assert_eq!(fetch(port, "/api/repos", Some("paired")).0, "200");
    assert_eq!(fetch(port, "/api/repos", None).0, "401");
    drop(running);

    let keys = token_keys(home.path());
    assert_eq!(keys.len(), 1, "{keys:?}");
    assert_eq!(keys[0]["role"], "person");
    // A second start stores nothing new.
    let (running, port, _log, _dir) = start_logged(home.path(), &env);
    assert_eq!(fetch(port, "/api/repos", Some("paired")).0, "200");
    drop(running);
    assert_eq!(token_keys(home.path()).len(), 1);
}

#[test]
fn revoking_server_token_deletes_the_file_and_a_variable_doesnt_bring_it_back() {
    let home = tempfile::tempdir().unwrap();
    let file = put_token(home.path(), "server-token", "paired");
    let env = [("CONDUCTOR_SERVER_TOKEN", "paired")];
    let (running, port, _log, _dir) = start_logged(home.path(), &env);
    assert_eq!(fetch(port, "/api/repos", Some("paired")).0, "200");
    drop(running);

    let out = key_cmd_with_env(home.path(), &env, &["revoke", "server-token"]);
    assert!(out.status.success(), "stderr: {}", text(&out.stderr));
    assert!(!file.exists(), "the token file is deleted");
    assert!(
        text(&out.stderr).contains("Deleted"),
        "{}",
        text(&out.stderr)
    );

    // The next start, with the variable still set.
    let (running, port, _log, _dir) = start_logged(home.path(), &env);
    assert_eq!(fetch(port, "/api/repos", Some("paired")).0, "401");
    assert_eq!(fetch(port, "/api/repos", None).0, "401");
    assert_eq!(fetch(port, "/health", None).0, "200");
    drop(running);
    let keys = token_keys(home.path());
    assert_eq!(keys.len(), 1, "no new key: {keys:?}");
    assert!(keys[0]["revoked_at"].is_string(), "{keys:?}");
}

/// A server that never had a key answers a read from this machine, refuses a change with
/// `server_has_no_key` (#4538), and logs the warning.
#[test]
fn a_server_without_a_key_or_token_answers_and_logs_the_warning() {
    let home = tempfile::tempdir().unwrap();
    let (running, port, log, _dir) = start_logged(home.path(), &[]);
    assert_eq!(fetch(port, "/api/repos", None).0, "200");
    let (status, response) = post(port, A_CHANGE, None);
    assert_eq!(status, "401", "{response}");
    assert!(response.contains("\"server_has_no_key\""), "{response}");
    drop(running);
    let log = std::fs::read_to_string(log).unwrap();
    let warning = log
        .lines()
        .find(|line| line.contains("no server key"))
        .unwrap_or_else(|| panic!("no warning in the log: {log}"));
    assert!(warning.contains("WARN"), "{warning}");
    assert!(
        warning.contains(
            "no server key: the server takes no changes, and answers reads only from this \
             machine. Make the first one with `conductor server key create <name>`"
        ),
        "{warning}"
    );
}

#[test]
fn a_server_with_a_key_doesnt_log_the_warning_and_refuses_without_one() {
    let home = tempfile::tempdir().unwrap();
    let key = create_key(home.path(), "iPhone", "person");
    let (running, port, log, _dir) = start_logged(home.path(), &[]);
    assert_eq!(fetch(port, "/api/repos", None).0, "401");
    assert_eq!(fetch(port, "/api/repos", Some(key.trim())).0, "200");
    let (status, response) = post(port, A_CHANGE, Some(key.trim()));
    assert_ne!(status, "401", "{response}");
    drop(running);
    let log = std::fs::read_to_string(log).unwrap();
    assert!(!log.contains("no server key"), "{log}");
}

#[test]
fn a_server_with_a_key_on_a_non_loopback_bind_is_refused_without_allow_plain_http() {
    let home = tempfile::tempdir().unwrap();
    create_key(home.path(), "iPhone", "person");
    let stderr = refused_start(home.path(), &[("CONDUCTOR_HOST", "0.0.0.0")]);
    assert!(stderr.contains("--allow-plain-http"), "stderr: {stderr}");
}
