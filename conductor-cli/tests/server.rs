//! `conductor server`: what a start refuses (a server token on a non-loopback plain-HTTP bind, a
//! `[server] hosts` entry that can't be a host, the names of 0.42 and older), a server that
//! answers, and the token file of an older conductor moving over.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::time::{Duration, Instant};

mod common;
use common::conductor_cmd;

conductor_core::isolate_test_home!();

/// How long a server may take to refuse a start, or to answer after one.
const TIMEOUT: Duration = Duration::from_secs(30);

/// A started process, killed when the test is done with it, however it ends.
struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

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

/// `GET path` with `token`: a reader of the response's status line and what follows it.
fn get(port: u16, path: &str, token: Option<&str>) -> std::io::Result<BufReader<TcpStream>> {
    let mut stream = TcpStream::connect(("127.0.0.1", port))?;
    stream.set_read_timeout(Some(TIMEOUT))?;
    let auth = token.map_or(String::new(), |t| format!("Authorization: Bearer {t}\r\n"));
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n{auth}Connection: close\r\n\r\n"
    )?;
    Ok(BufReader::new(stream))
}

/// The status code of `GET path`, and everything after the status line.
fn fetch(port: u16, path: &str, token: Option<&str>) -> (String, String) {
    let mut reader = get(port, path, token).unwrap();
    let status = status_of(&mut reader);
    let mut rest = String::new();
    reader.read_to_string(&mut rest).unwrap();
    (status, rest)
}

/// The status code on the response's first line.
fn status_of(reader: &mut impl BufRead) -> String {
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    line.split(' ').nth(1).unwrap_or_default().to_string()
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

    let out = conductor_cmd(home.path())
        .args(["server", "token"])
        .env("CONDUCTOR_WEB_TOKEN", "x")
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(out.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("CONDUCTOR_SERVER_TOKEN"), "{stderr}");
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
        (&["web", "token"][..], "conductor server token"),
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

#[test]
fn server_token_warns_about_an_old_token_file_beside_the_new_one() {
    let home = tempfile::tempdir().unwrap();
    let old = put_token(home.path(), "web-token", "old");
    put_token(home.path(), "server-token", "new");
    let out = conductor_cmd(home.path())
        .args(["server", "token"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "new\n");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains(&old.display().to_string()), "{stderr}");
}

/// The whole of it: the server answers `/health`, a route and the live events, with the token a
/// 0.42 server had, and is registered as a `server`.
#[test]
fn server_run_answers_with_the_token_of_an_older_conductor() {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(
        home.path().join("config.toml"),
        "[server]\ntailscale_hosts = false\n",
    )
    .unwrap();
    let old = put_token(home.path(), "web-token", "paired");

    // Free when asked; the server binds it a moment later.
    let port = TcpListener::bind(("127.0.0.1", 0))
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let child = conductor_cmd(home.path())
        .args(["server", "run"])
        .env("CONDUCTOR_PORT", port.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("start conductor server run");
    let mut running = Running(child);
    let deadline = Instant::now() + TIMEOUT;
    while TcpStream::connect(("127.0.0.1", port)).is_err() {
        if let Some(status) = running.0.try_wait().unwrap() {
            panic!("conductor server run exited: {status}");
        }
        assert!(Instant::now() < deadline, "the server doesn't listen");
        std::thread::sleep(Duration::from_millis(50));
    }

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
