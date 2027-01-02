//! Reading another conductor server (#4809): `conductor server remote add`, `list` and `remove`,
//! and `--server` on `queue status` and `needs-you` with the MCP tools that take `server`, each
//! against a real `conductor server run` in a home of its own.
//!
//! Every output of [`Here`] is searched for a key, at the `trace` log level.
#![cfg(unix)]

use std::io::{Read, Write};
use std::net::TcpListener;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;

use conductor_core::test_helpers::open_test_db_file;
use conductor_core::test_helpers::queue_fixture as fx;
use serde_json::{json, Value};

use crate::common;
use common::mcp::Mcp;
use common::scripted::{json_answer, redirect_to, Scripted};
use common::server::{start_server, start_server_with, Running};
use common::{apply_fixed_env, conductor_cmd};

/// The version a server here says it is: the release runs what reads it after the version bump
/// (docs/development.md, "Tests that depend on the version").
mod release_version {
    pub const VERSION: &str = env!("CARGO_PKG_VERSION");
}
use release_version::VERSION;

/// Every key the tests of this process made, for [`assert_no_key`].
static KEYS: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// `key`, which no output may have from now on.
fn secret(key: String) -> String {
    KEYS.lock().unwrap().push(key.clone());
    key
}

/// A text in a key's form that no server made.
fn unknown_key() -> String {
    secret(format!("cdk_{}", "0f".repeat(32)))
}

/// Fail when `text` has a server key, also without its prefix or only its first digits.
fn assert_no_key(text: &str, what: &str) {
    let keys = KEYS.lock().unwrap().clone();
    for key in keys {
        let digits = key.strip_prefix("cdk_").unwrap();
        assert!(!text.contains(&digits[..16]), "a key in {what}: {text}");
    }
}

/// What a command of [`Here`] did.
struct Ran {
    code: i32,
    stdout: String,
    stderr: String,
}

impl Ran {
    /// The JSON on stdout of a command that worked.
    fn json(&self) -> Value {
        assert_eq!(self.code, 0, "stderr: {}", self.stderr);
        serde_json::from_str(&self.stdout).unwrap()
    }

    /// Fail unless it exited with `code`, printed nothing on stdout, and said `part`.
    fn assert_refused(&self, code: i32, part: &str) {
        assert_eq!(self.code, code, "stderr: {}", self.stderr);
        assert_eq!(self.stdout, "");
        assert!(self.stderr.contains(part), "{part:?}: {}", self.stderr);
    }
}

/// The machine that reads: a home of its own.
struct Here {
    home: tempfile::TempDir,
}

impl Here {
    fn new() -> Self {
        Here {
            home: tempfile::tempdir().unwrap(),
        }
    }

    /// Run `conductor <args>` with `env` and `input` on stdin, and look for a key in what it
    /// printed.
    fn run_with(&self, args: &[&str], env: &[(&str, &str)], input: &str) -> Ran {
        let mut child = conductor_cmd(self.home.path())
            .args(args)
            .env("RUST_LOG", "trace")
            .envs(env.iter().copied())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // A command that refuses before it reads closes the pipe.
        let _ = child.stdin.take().unwrap().write_all(input.as_bytes());
        let out = child.wait_with_output().unwrap();
        let ran = Ran {
            code: out.status.code().expect("it exited"),
            stdout: String::from_utf8(out.stdout).unwrap(),
            stderr: String::from_utf8(out.stderr).unwrap(),
        };
        assert_no_key(&ran.stdout, "stdout");
        assert_no_key(&ran.stderr, "stderr");
        ran
    }

    fn run(&self, args: &[&str]) -> Ran {
        self.run_with(args, &[], "")
    }

    /// `server remote add studio <url>`, with `key` on stdin.
    fn add(&self, url: &str, key: &str, more: &[&str]) -> Ran {
        let args = [&["server", "remote", "add", "studio", url][..], more].concat();
        self.run_with(&args, &[], &format!("{key}\n"))
    }

    fn file(&self) -> PathBuf {
        self.home.path().join("server-remotes.json")
    }

    /// The bytes of the file; `None` when there is none.
    fn stored(&self) -> Option<Vec<u8>> {
        std::fs::read(self.file()).ok()
    }

    fn mode(&self) -> u32 {
        std::fs::metadata(self.file()).unwrap().permissions().mode() & 0o777
    }
}

/// The machine that is read: a running server with a `person` and a `machine` key.
struct There {
    url: String,
    machine_key: String,
    person_key: String,
    // Stops before its home is removed.
    server: Running,
    home: tempfile::TempDir,
}

/// Make a key in `home`.
fn create_key(home: &Path, name: &str, role: &str) -> String {
    let out = conductor_cmd(home)
        .args(["server", "key", "create", name, "--role", role, "--yes"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    secret(String::from_utf8(out.stdout).unwrap().trim().to_string())
}

impl There {
    /// A server with an empty queue.
    fn empty() -> Self {
        Self::of(tempfile::tempdir().unwrap())
    }

    /// A server whose queue has an item in every state, paused as `pause` does it.
    fn with_queue(pause: impl FnOnce(&rusqlite::Connection)) -> Self {
        let home = tempfile::tempdir().unwrap();
        let conn = open_test_db_file(&home.path().join("conductor.db"));
        fx::seed_at(&conn, chrono::Utc::now());
        pause(&conn);
        Self::of(home)
    }

    fn of(home: tempfile::TempDir) -> Self {
        // A `gh` that knows no merged PR, as in `queue_contract.rs`.
        let bin = home.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let gh = bin.join("gh");
        std::fs::write(
            &gh,
            "#!/bin/sh\ncase \"$1 $2\" in\n  'pr list') echo '[]' ;;\n  *) exit 1 ;;\nesac\n",
        )
        .unwrap();
        std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();
        let person_key = create_key(home.path(), "phone", "person");
        let machine_key = create_key(home.path(), "laptop", "machine");
        let config = "[server]\ntailscale_hosts = false\n";
        let (server, port) = start_server_with(home.path(), config, &[&bin], Stdio::null());
        There {
            url: format!("http://127.0.0.1:{port}"),
            machine_key,
            person_key,
            server,
            home,
        }
    }

    fn command(&self) -> Command {
        let mut cmd = conductor_cmd(self.home.path());
        let bin = self.home.path().join("bin");
        apply_fixed_env(&mut cmd, self.home.path(), &[&bin]);
        cmd
    }

    /// The JSON of `conductor <args>` run on that machine, without what is about its agents.
    fn local_json(&self, args: &[&str]) -> Value {
        let out = self.command().args(args).output().unwrap();
        assert!(out.status.success(), "{out:?}");
        let mut json: Value = serde_json::from_slice(&out.stdout).unwrap();
        json.as_object_mut().unwrap().remove("branch_suites");
        for item in json["items"].as_array_mut().into_iter().flatten() {
            let item = item.as_object_mut().unwrap();
            item.remove("agent_may");
            item.remove("agent_handling");
            if let Some(gate) = item.get_mut("waiting_gate").and_then(Value::as_object_mut) {
                gate.remove("agent_may");
            }
        }
        json
    }
}

/// A server with an empty queue, connected as `studio`.
fn connected() -> (Here, There) {
    let (here, there) = (Here::new(), There::empty());
    let added = here.add(&there.url, &there.machine_key, &[]);
    assert_eq!(added.code, 0, "{}", added.stderr);
    (here, there)
}

/// `json` without the times that go on between two reads.
fn masked(json: &Value) -> Value {
    let mut json = fx::mask_delays(json);
    for item in json["items"].as_array_mut().into_iter().flatten() {
        if item.get("step_secs").is_some_and(Value::is_number) {
            item["step_secs"] = json!(0);
        }
    }
    json
}

#[test]
fn add_stores_a_machine_key_and_list_shows_its_name_and_remove_forgets_it() {
    let (here, there) = (Here::new(), There::empty());
    let none = here.run(&["server", "remote", "list", "--json"]);
    assert_eq!(none.json(), json!({"remotes": []}));

    let added = here.add(&there.url, &there.machine_key, &[]);
    assert_eq!(added.code, 0, "{}", added.stderr);
    assert_eq!(
        added.stdout,
        format!("Added studio: conductor {VERSION}, key \"laptop\", which may only read.\n")
    );
    let stored: Value = serde_json::from_slice(&here.stored().unwrap()).unwrap();
    let entry = json!({
        "name": "studio",
        "url": there.url,
        "key_name": "laptop",
        "key": there.machine_key,
    });
    assert_eq!(stored, json!({"remotes": [entry]}));

    let listed = here.run(&["server", "remote", "list", "--json"]).json();
    let entry = json!({"name": "studio", "url": there.url, "key_name": "laptop"});
    assert_eq!(listed, json!({"remotes": [entry]}));
    let table = here.run(&["server", "remote", "list"]).stdout;
    assert!(table.starts_with("NAME    ADDRESS "), "{table}");
    assert!(table.contains(&format!("studio  {}   laptop\n", there.url)));

    let removed = here.run(&["server", "remote", "remove", "studio"]);
    assert_eq!(
        removed.stdout,
        "Removed studio. Its key \"laptop\" still works: revoke it on that server with \
         `conductor server key revoke laptop`.\n"
    );
    let left = here.run(&["server", "remote", "list", "--json"]);
    assert_eq!(left.json(), json!({"remotes": []}));
    here.run(&["server", "remote", "remove", "studio"])
        .assert_refused(27, "no server is named \"studio\"");
}

#[test]
fn add_stores_nothing_for_a_key_or_an_address_it_refuses() {
    let (here, there) = (Here::new(), There::empty());
    let refused = |url: &str, key: &str, code: i32, part: &str| {
        here.add(url, key, &[]).assert_refused(code, part);
        assert_eq!(here.stored(), None, "{part}");
    };
    let machine = there.machine_key.as_str();
    refused(&there.url, &there.person_key, 27, "--role machine");
    refused(&there.url, &unknown_key(), 37, "refused the key");
    refused(&there.url, "", 27, "no key was given");
    refused(&there.url, "hunter2", 27, "isn't a server key");
    refused("http://studio.example", machine, 27, "only over HTTPS");

    // A server that never had a key.
    let open_home = tempfile::tempdir().unwrap();
    let (_open, port) = start_server(open_home.path());
    let open = format!("http://127.0.0.1:{port}");
    refused(&open, machine, 27, "has no server key yet");

    // Nothing listens on a port that was just free.
    let closed = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let url = format!("http://{}", closed.local_addr().unwrap());
    drop(closed);
    refused(&url, machine, 36, "studio didn't answer");
}

#[test]
fn add_keeps_an_existing_name_unless_replace_is_given() {
    let (here, there) = connected();
    let before = here.stored();
    here.add(&there.url, &there.machine_key, &[])
        .assert_refused(27, "--replace");
    assert_eq!(here.stored(), before);
    // A refused key doesn't replace the one that works either.
    here.add(&there.url, &unknown_key(), &["--replace"])
        .assert_refused(37, "refused the key");
    assert_eq!(here.stored(), before);

    let other = create_key(there.home.path(), "laptop-2", "machine");
    let replaced = here.add(&there.url, &other, &["--replace"]);
    assert_eq!(replaced.code, 0, "{}", replaced.stderr);
    let listed = here.run(&["server", "remote", "list", "--json"]).json();
    assert_eq!(listed["remotes"].as_array().unwrap().len(), 1);
    assert_eq!(listed["remotes"][0]["key_name"], "laptop-2");
}

#[test]
fn add_and_remove_exit_74_in_an_agents_shell_and_change_nothing() {
    let agent = [("CLAUDECODE", "1")];
    let message = "Only a person may connect a server. Run it in your own terminal.";
    let (here, there) = connected();
    let before = here.stored();
    let key = format!("{}\n", there.machine_key);

    let add = ["server", "remote", "add", "other", &there.url];
    here.run_with(&add, &agent, &key)
        .assert_refused(74, message);
    let replace = ["server", "remote", "add", "studio", &there.url, "--replace"];
    here.run_with(&replace, &agent, &key)
        .assert_refused(74, message);
    let remove = ["server", "remote", "remove", "studio"];
    here.run_with(&remove, &agent, "")
        .assert_refused(74, message);
    assert_eq!(here.stored(), before);

    // An agent may read.
    let list = here.run_with(&["server", "remote", "list"], &agent, "");
    assert_eq!(list.code, 0, "{}", list.stderr);
}

#[test]
fn the_file_is_private_and_one_that_others_can_read_is_refused() {
    let (here, there) = connected();
    assert_eq!(here.mode(), 0o600);
    let replaced = here.add(&there.url, &there.machine_key, &["--replace"]);
    assert_eq!(replaced.code, 0, "{}", replaced.stderr);
    assert_eq!(here.mode(), 0o600);

    std::fs::set_permissions(here.file(), std::fs::Permissions::from_mode(0o644)).unwrap();
    let before = here.stored();
    let repair = format!("chmod 600 {}", here.file().display());
    here.run(&["server", "remote", "list"])
        .assert_refused(40, &repair);
    here.add(&there.url, &there.machine_key, &["--replace"])
        .assert_refused(40, &repair);
    here.run(&["queue", "status", "--server", "studio"])
        .assert_refused(40, &repair);
    here.run(&["needs-you", "--server", "studio"])
        .assert_refused(40, &repair);
    assert_eq!(here.stored(), before);
}

/// Fail unless `args` gives the same JSON on that machine as with `--server` from here.
fn assert_same_answer(here: &Here, there: &There, args: &[&str]) {
    let asked = [args, &["--server", "studio"]].concat();
    let (mut local, mut remote) = (Value::Null, Value::Null);
    // The two reads aren't at the same moment: read again when a time moved between them.
    for _ in 0..5 {
        // The local read first: it stores what it finds about the items' readiness.
        local = masked(&there.local_json(args));
        let ran = here.run(&asked);
        remote = masked(&ran.json());
        let from = format!("From studio (conductor {VERSION})\n");
        assert!(ran.stderr.contains(&from), "{}", ran.stderr);
        if local == remote {
            return;
        }
    }
    assert_eq!(remote, local, "{args:?}");
}

/// The server's queue and requests read from here are those its own commands print.
fn assert_reads_agree(pause: impl FnOnce(&rusqlite::Connection)) {
    let (here, there) = (Here::new(), There::with_queue(pause));
    let added = here.add(&there.url, &there.machine_key, &[]);
    assert_eq!(added.code, 0, "{}", added.stderr);
    let all = there.local_json(&["queue", "status", "--json", "--open"]);
    assert!(all["items"].as_array().unwrap().len() > 10, "{all}");

    for form in ["--open", "--brief"] {
        let status = ["queue", "status", "--json", form];
        for filter in [
            &[][..],
            &["--repo", "alpha"],
            &["--repo", "alpha", "--repo", "beta"],
            &["--base", "main"],
            &["--repo", "alpha", "--base", "main"],
        ] {
            assert_same_answer(&here, &there, &[&status[..], filter].concat());
        }
    }
    assert_same_answer(&here, &there, &["needs-you", "--json"]);

    // The text forms show the same items.
    let table = here.run(&["queue", "status", "--server", "studio"]);
    assert_eq!(table.code, 0, "{}", table.stderr);
    assert!(table.stdout.contains("\nWatch mode: "), "{}", table.stdout);
    let brief = here.run(&["queue", "status", "--server", "studio", "--brief"]);
    for item in all["items"].as_array().unwrap() {
        let (repo, ticket) = (item["repo"].as_str(), item["ticket"].as_str());
        let label = format!(" {}#{} ", repo.unwrap(), ticket.unwrap());
        assert!(table.stdout.contains(&label), "{label}: {}", table.stdout);
        assert!(brief.stdout.contains(&label), "{label}: {}", brief.stdout);
    }
    let asks = here.run(&["needs-you", "--server", "studio"]);
    let local = there.command().arg("needs-you").output().unwrap().stdout;
    let local = String::from_utf8(local).unwrap();
    assert_eq!(asks.stdout.lines().count(), local.lines().count());
}

#[test]
fn another_servers_queue_and_requests_are_what_its_own_commands_print() {
    assert_reads_agree(|_| {});
}

#[test]
fn a_paused_servers_queue_and_requests_are_what_its_own_commands_print() {
    assert_reads_agree(|conn| fx::pause_at(conn, chrono::Utc::now()));
}

#[test]
fn a_repo_that_isnt_in_the_answer_gives_an_empty_list() {
    let (here, _there) = connected();
    let status = ["queue", "status", "--server", "studio", "--repo", "nowhere"];
    let json = here.run(&[&status[..], &["--json"]].concat()).json();
    assert_eq!(json["items"], json!([]));
    assert_eq!(json["in_flight"], false);
    let text = here.run(&status).stdout;
    assert!(
        text.ends_with("No unfinished items in the queue.\n"),
        "{text}"
    );
    let asks = here.run(&["needs-you", "--server", "studio"]);
    assert_eq!(asks.stdout, "Nothing needs you.\n");
}

/// The MCP server of `here`, with its log in the returned file.
fn mcp(here: &Here) -> (Mcp, PathBuf) {
    let log = here.home.path().join("mcp-stderr.log");
    let mut cmd = conductor_cmd(here.home.path());
    cmd.env("RUST_LOG", "trace");
    let stderr = std::fs::File::create(&log).unwrap();
    (Mcp::start_with_stderr(cmd, stderr.into()), log)
}

#[test]
fn the_mcp_tools_with_server_answer_as_the_commands_and_their_errors_have_codes() {
    let (here, there) = (Here::new(), There::with_queue(|_| {}));
    let added = here.add(&there.url, &there.machine_key, &[]);
    assert_eq!(added.code, 0, "{}", added.stderr);
    // Settles the items' readiness, which a local read stores.
    there.local_json(&["queue", "status", "--json"]);
    let (mut mcp, log) = mcp(&here);
    let mut call = |tool: &str, args: Value| {
        let answer = mcp.call(tool, args);
        assert_no_key(&answer.to_string(), tool);
        answer
    };

    let status = ["queue", "status", "--json", "--server", "studio"];
    for (tool, args, command) in [
        (
            "conductor_queue_status",
            json!({"server": "studio"}),
            status.to_vec(),
        ),
        (
            "conductor_queue_status",
            json!({"server": "studio", "brief": true, "repo": ["alpha"], "base": "main"}),
            [
                &status[..],
                &["--brief", "--repo", "alpha", "--base", "main"],
            ]
            .concat(),
        ),
        (
            "conductor_needs_you",
            json!({"server": "studio"}),
            vec!["needs-you", "--json", "--server", "studio"],
        ),
    ] {
        let (mut of_tool, mut of_command) = (Value::Null, Value::Null);
        for _ in 0..5 {
            let answer = call(tool, args.clone());
            assert_ne!(answer["isError"], true, "{answer}");
            of_tool = masked(&answer["content"][0]);
            of_command = masked(&here.run(&command).json());
            if of_tool == of_command {
                break;
            }
        }
        assert_eq!(of_tool, of_command, "{tool} {args}");
    }

    let mut refused = |tool: &str, args: Value, start: &str| {
        let answer = call(tool, args);
        assert_eq!(answer["isError"], true, "{answer}");
        let text = answer["content"][0].as_str().unwrap();
        assert!(text.starts_with(start), "{start:?}: {text}");
    };
    let tools = ["conductor_queue_status", "conductor_needs_you"];
    for tool in tools {
        let start = "invalid input: no server is named";
        refused(tool, json!({"server": "attic"}), start);
    }
    let all = json!({"server": "studio", "all": true});
    let start = "invalid input: another server sends only its unfinished items";
    refused(tools[0], all, start);

    let revoke = ["server", "key", "revoke", "laptop"];
    assert!(there.command().args(revoke).status().unwrap().success());
    for tool in tools {
        let start = "remote_key_refused: studio refused the key \"laptop\"";
        refused(tool, json!({"server": "studio"}), start);
    }
    drop(there);
    for tool in tools {
        let start = "remote_unavailable: studio didn't answer";
        refused(tool, json!({"server": "studio"}), start);
    }
    drop(mcp);
    assert_no_key(&std::fs::read_to_string(log).unwrap(), "the MCP log");
}

#[test]
fn a_redirect_to_another_host_isnt_followed_and_that_host_gets_no_request() {
    let elsewhere = Scripted::start(|_| json_answer("{}"));
    let location = format!("http://127.0.0.1:{}/api/queue", elsewhere.port);
    // It answers as conductor for `add`, and redirects what is read.
    let studio = Scripted::start(move |path| match path {
        "/health" => json_answer(r#"{"status": "ok", "release": "0.55.0"}"#),
        "/api/caller" => {
            json_answer(r#"{"kind": "key", "id": "1", "name": "laptop", "role": "machine"}"#)
        }
        _ => redirect_to(&location),
    });
    let here = Here::new();
    let url = format!("http://127.0.0.1:{}", studio.port);
    let added = here.add(&url, &unknown_key(), &[]);
    assert_eq!(added.code, 0, "{}", added.stderr);
    for args in [
        ["queue", "status", "--server", "studio"].as_slice(),
        &["needs-you", "--server", "studio"],
    ] {
        here.run(args).assert_refused(36, "status 302, a redirect");
    }
    assert_eq!(elsewhere.requests(), Vec::<String>::new());

    // The key went only to the routes that need it, never with `/health`.
    for request in studio.requests() {
        let has_key = request.contains(&unknown_key());
        assert_eq!(has_key, !request.starts_with("GET /health "), "{request}");
    }
}

#[test]
fn a_server_that_is_off_exits_36_and_a_revoked_key_37() {
    let (here, there) = connected();
    let reads = [
        &["queue", "status", "--server", "studio"][..],
        &["queue", "status", "--server", "studio", "--json"],
        &["needs-you", "--server", "studio"],
    ];
    let revoke = ["server", "key", "revoke", "laptop"];
    assert!(there.command().args(revoke).status().unwrap().success());
    for args in reads {
        here.run(args).assert_refused(
            37,
            &format!(
                "studio refused the key \"laptop\". Make a new one there with \"conductor server \
                 key create <name> --role machine\", then run \"conductor server remote add \
                 studio {} --replace\" here.",
                there.url
            ),
        );
    }
    let There { server, url, .. } = there;
    drop(server);
    for args in reads {
        let part = format!("studio didn't answer ({url}): connection refused.");
        here.run(args).assert_refused(36, &part);
    }
}

#[test]
fn an_unknown_server_and_all_with_server_exit_27() {
    let (here, _there) = connected();
    for args in [
        &["queue", "status", "--server", "attic"][..],
        &["needs-you", "--server", "attic"],
    ] {
        here.run(args).assert_refused(27, "studio");
    }
    here.run(&["queue", "status", "--server", "studio", "--all"])
        .assert_refused(27, "only its unfinished items");
}

/// A pseudo-terminal: the side a person types on, and the command's side.
fn open_pty() -> (std::fs::File, OwnedFd) {
    let (mut person, mut command) = (-1, -1);
    // SAFETY: both pointers are valid, and the null ones leave the name and settings out.
    let done = unsafe {
        libc::openpty(
            &mut person,
            &mut command,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    assert_eq!(done, 0, "{}", std::io::Error::last_os_error());
    // SAFETY: `openpty` made both, and nothing else owns them.
    unsafe {
        (
            std::fs::File::from_raw_fd(person),
            OwnedFd::from_raw_fd(command),
        )
    }
}

/// Whether the terminal `fd` shows what is typed.
fn echoes(fd: &OwnedFd) -> bool {
    // SAFETY: a `termios` is plain data, which `tcgetattr` fills.
    let mut settings: libc::termios = unsafe { std::mem::zeroed() };
    // SAFETY: `fd` is open and `settings` lives through the call.
    assert_eq!(unsafe { libc::tcgetattr(fd.as_raw_fd(), &mut settings) }, 0);
    settings.c_lflag & libc::ECHO != 0
}

#[test]
fn a_key_typed_at_the_prompt_isnt_shown() {
    let (here, there) = (Here::new(), There::empty());
    let (mut person, terminal) = open_pty();
    let mut child = conductor_cmd(here.home.path())
        .args(["server", "remote", "add", "studio", &there.url])
        .stdin(Stdio::from(terminal.try_clone().unwrap()))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // Type once it asks: what is typed before is thrown away.
    let mut stderr = child.stderr.take().unwrap();
    let mut said = Vec::new();
    while !said.ends_with(b"Key (not shown): ") {
        let mut byte = [0];
        let read = stderr.read(&mut byte).unwrap();
        assert_ne!(read, 0, "no prompt: {}", String::from_utf8_lossy(&said));
        said.push(byte[0]);
    }
    assert!(!echoes(&terminal));
    writeln!(person, "{}", there.machine_key).unwrap();
    stderr.read_to_end(&mut said).unwrap();
    let out = child.wait_with_output().unwrap();
    let said = String::from_utf8(said).unwrap();
    assert!(out.status.success(), "{said}");
    assert!(said.contains("Key (not shown): \n"), "{said}");
    assert_no_key(&said, "stderr");
    assert_no_key(&String::from_utf8(out.stdout).unwrap(), "stdout");
    assert!(echoes(&terminal), "the terminal shows typing again");

    // What the terminal showed, without waiting for more.
    // SAFETY: `person` is open.
    unsafe { libc::fcntl(person.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) };
    let mut shown = vec![0; 4096];
    let count = person.read(&mut shown).unwrap_or(0);
    assert_no_key(&String::from_utf8_lossy(&shown[..count]), "the terminal");
}
