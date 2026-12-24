//! Shared helpers for tests that spawn the `conductor` binary.
//!
//! Rule: a test that spawns the binary builds the command with
//! [`conductor_cmd`] and sets any variable it depends on explicitly. The
//! environment starts empty, so output never depends on which tools or
//! variables the developer's shell has (#3240, after #3235 passed locally and
//! failed only on CI).
#![allow(dead_code)]

use assert_cmd::prelude::*;
use std::path::Path;
use std::process::Command;

/// System directories only: `gh`, `tmux` and `claude` are absent, as on CI
/// runners, while `git`, `sh` and `sleep` remain.
pub const PINNED_PATH: &str = "/usr/bin:/bin";

/// Variables copied from the test process when set. Anything else must be set
/// explicitly by the test.
const PASSTHROUGH: &[&str] = &[
    // Scratch space for the binary; without it macOS falls back to /tmp.
    "TMPDIR",
    // Coverage runs (`cargo llvm-cov`) need the child binary's profile output.
    "LLVM_PROFILE_FILE",
    // The query plan check records the SQL of the child binary too.
    "CONDUCTOR_SQL_RECORD_DIR",
];

/// Clear `cmd`'s environment and set the fixed test environment: `PATH` is
/// `extra_path` followed by [`PINNED_PATH`], and `HOME` and `CONDUCTOR_HOME`
/// are `home`.
pub fn apply_fixed_env<'a>(
    cmd: &'a mut Command,
    home: &Path,
    extra_path: &[&Path],
) -> &'a mut Command {
    let mut path: Vec<String> = extra_path.iter().map(|p| p.display().to_string()).collect();
    path.push(PINNED_PATH.to_string());
    cmd.env_clear()
        .env("PATH", path.join(":"))
        .env("HOME", home)
        .env("CONDUCTOR_HOME", home);
    for (k, v) in std::env::vars_os() {
        let name = k.to_string_lossy();
        if PASSTHROUGH.contains(&name.as_ref()) || name.starts_with("CARGO_LLVM_COV") {
            cmd.env(k, v);
        }
    }
    cmd
}

/// Build a `conductor` command with the fixed environment and `CONDUCTOR_HOME`
/// pointed at `home`, so each test gets an isolated temp database and config.
pub fn conductor_cmd(home: &Path) -> Command {
    let mut cmd = Command::cargo_bin("conductor").unwrap();
    apply_fixed_env(&mut cmd, home, &[]);
    cmd
}

/// The stdio client of `conductor mcp serve`.
#[cfg(unix)]
pub mod mcp {
    use std::io::{BufRead, BufReader, Write};
    use std::process::{Child, ChildStdin, Command, Stdio};
    use std::sync::mpsc::{channel, Receiver};
    use std::time::Duration;

    use conductor_core::test_helpers::queue_fixture::mask_delays;
    use serde_json::{json, Value};

    /// The longest a reply of the MCP server may take before the test fails.
    const REPLY_TIMEOUT: Duration = Duration::from_secs(60);

    /// A client of `conductor mcp serve` over stdio.
    pub struct Mcp {
        child: Child,
        stdin: ChildStdin,
        lines: Receiver<String>,
        next_id: u64,
    }

    impl Mcp {
        /// Start the server with `conductor`, a command of the binary with its environment set.
        pub fn start(mut conductor: Command) -> Self {
            let mut child = conductor
                .args(["mcp", "serve"])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .unwrap();
            let stdin = child.stdin.take().unwrap();
            let stdout = BufReader::new(child.stdout.take().unwrap());
            // Read on a thread, so a server that doesn't answer fails the test through
            // REPLY_TIMEOUT. The thread ends when the server's stdout closes.
            let (tx, lines) = channel();
            std::thread::spawn(move || {
                for line in stdout.lines().map_while(Result::ok) {
                    if tx.send(line).is_err() {
                        break;
                    }
                }
            });
            let mut mcp = Mcp {
                child,
                stdin,
                lines,
                next_id: 0,
            };
            mcp.request(
                "initialize",
                json!({
                    "protocolVersion": "2025-06-18",
                    "capabilities": {},
                    "clientInfo": {"name": "conductor-cli-test", "version": "0"},
                }),
            );
            mcp.send(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
            mcp
        }

        fn send(&mut self, message: &Value) {
            writeln!(self.stdin, "{message}").unwrap();
            self.stdin.flush().unwrap();
        }

        fn request(&mut self, method: &str, params: Value) -> Value {
            self.next_id += 1;
            let id = self.next_id;
            self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
            loop {
                let line = self.lines.recv_timeout(REPLY_TIMEOUT).unwrap_or_else(|e| {
                    panic!("no reply to {method} from conductor mcp serve: {e}")
                });
                let mut reply: Value = serde_json::from_str(&line).unwrap();
                // Anything else is a notification.
                if reply["id"] == id {
                    assert!(reply.get("error").is_none(), "{method}: {reply}");
                    return reply["result"].take();
                }
            }
        }

        /// Call `tool`: its `isError`, and its content with any JSON text parsed and its delays
        /// masked, as the queue's goldens have them.
        pub fn call(&mut self, tool: &str, args: Value) -> Value {
            let result = self.request("tools/call", json!({"name": tool, "arguments": args}));
            let content: Vec<Value> = result["content"]
                .as_array()
                .unwrap()
                .iter()
                .map(|c| {
                    let text = c["text"].as_str().unwrap();
                    match serde_json::from_str::<Value>(text) {
                        Ok(parsed) if parsed.is_object() => parsed,
                        _ => json!(text),
                    }
                })
                .collect();
            mask_delays(&json!({"isError": result["isError"], "content": content}))
        }
    }

    impl Drop for Mcp {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

/// Runs driven by the real detached engine, in a checkout with workflows and scripts of the test.
#[cfg(unix)]
pub mod engine {
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::process::CommandExt;
    use std::path::Path;
    use std::process::{Child, Stdio};
    use std::time::{Duration, Instant};

    use conductor_core::config::Config;
    use conductor_core::queue::assignments::Runs;
    use conductor_core::repo::RepoManager;
    use conductor_core::workflow::{
        create_pending_run, load_def_for_run, WorkflowExecConfig, WorkflowExecStandalone,
    };
    use rusqlite::Connection;
    use serde_json::json;

    use super::conductor_cmd;

    /// How long a script may take to start.
    pub const START_TIMEOUT: Duration = Duration::from_secs(20);

    /// Poll `done` until it gives a value; fail the test with `what` after `timeout`.
    pub fn wait_for<T>(what: &str, timeout: Duration, mut done: impl FnMut() -> Option<T>) -> T {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(value) = done() {
                return value;
            }
            assert!(
                Instant::now() < deadline,
                "not within {}s: {what}",
                timeout.as_secs()
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// The PID the script wrote to `file`, once its line is complete.
    pub fn read_pid(file: &Path) -> Option<libc::pid_t> {
        let text = std::fs::read_to_string(file).ok()?;
        text.strip_suffix('\n')?.trim().parse().ok()
    }

    /// Write the workflow `name` to `checkout`.
    pub fn put_workflow(checkout: &Path, name: &str, body: &str) {
        let dir = checkout.join(".conductor/workflows");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(format!("{name}.wf")), body).unwrap();
    }

    /// Write the executable script `name` to `checkout`.
    pub fn put_script(checkout: &Path, name: &str, body: &str) {
        let dir = checkout.join(".conductor/scripts");
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join(name);
        std::fs::write(&script, body).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// Register `checkout` as a repo with a worktree, and create a run of its `workflow` as the
    /// queue does: only a run the queue started takes the places its steps name.
    pub fn create_queue_run(
        conn: &Connection,
        db: &Path,
        checkout: &Path,
        workflow: &str,
    ) -> String {
        let config = Config::default();
        let path = checkout.to_str().unwrap();
        // Not a GitHub remote, so nothing calls `gh`.
        let repo = RepoManager::new(conn, &config)
            .register("r", path, "/tmp/not-github.git", None)
            .unwrap();
        let worktree_id = conductor_core::new_id();
        conn.execute(
            "INSERT INTO worktrees (id, repo_id, slug, branch, path, status, created_at) \
             VALUES (?1, ?2, 'wt', 'feat/wt', ?3, 'active', '2026-01-01T00:00:00Z')",
            rusqlite::params![worktree_id, repo.id, path],
        )
        .unwrap();
        let def = load_def_for_run(path, path, workflow).unwrap();
        create_pending_run(&WorkflowExecStandalone {
            worktree_id: Some(worktree_id),
            repo_id: Some(repo.id),
            db_path: Some(db.to_path_buf()),
            started_by: Runs::Queue,
            ..WorkflowExecStandalone::new(
                config,
                def,
                path.to_string(),
                path.to_string(),
                WorkflowExecConfig::default(),
            )
        })
        .unwrap()
    }

    /// A detached engine and the script it runs. Dropped, it leaves neither behind, also when the
    /// test fails.
    pub struct Engine {
        pub child: Child,
        /// The script's process group, once [`Self::guard_script`] was told of it.
        pub group: Option<libc::pid_t>,
    }

    impl Engine {
        /// Start the detached engine of `run_id`, a run of `workflow`, as the queue's runner does.
        /// The agent pool makes the run open the pool store.
        pub fn start(home: &Path, db: &Path, run_id: &str, workflow: &str) -> Self {
            let spec = json!({
                "kind": "start",
                "run_id": run_id,
                "start": {
                    "launch": {"workflow": workflow, "inputs": {}},
                    "start_place": null,
                    "agent_pool": "agent",
                    "pool_priority": 0,
                },
                "db_path": db,
            });
            let mut child = conductor_cmd(home)
                .args(["workflow", "launch-detached", "--notify-fd", "2"])
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .process_group(0)
                .spawn()
                .unwrap();
            // Dropping the pipe is the engine's end of input.
            let mut stdin = child.stdin.take().unwrap();
            stdin.write_all(spec.to_string().as_bytes()).unwrap();
            Engine { child, group: None }
        }

        /// Kill the process group of `script`, which the engine started, with the engine.
        pub fn guard_script(&mut self, script: libc::pid_t) {
            // `sh -c` may or may not exec the script, so its PID isn't always the group's.
            // SAFETY: `getpgid` only reads.
            let group = unsafe { libc::getpgid(script) };
            assert!(group > 1, "no process group for the script {script}");
            // SAFETY: `getpgrp` only reads.
            let own = unsafe { libc::getpgrp() };
            assert!(
                group != own && group != self.child.id() as libc::pid_t,
                "the script has no process group of its own"
            );
            self.group = Some(group);
        }
    }

    impl Drop for Engine {
        fn drop(&mut self) {
            if let Some(group) = self.group {
                // SAFETY: a plain signal to the script's own group, checked in `guard_script`.
                unsafe {
                    libc::kill(-group, libc::SIGKILL);
                }
            }
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

/// A real `conductor server run`, and requests to it.
pub mod server {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::path::Path;
    use std::process::{Child, Stdio};
    use std::time::{Duration, Instant};

    use super::{apply_fixed_env, conductor_cmd};

    /// How long a server may take to refuse a start, or to answer after one.
    pub const TIMEOUT: Duration = Duration::from_secs(30);

    /// A started process, killed when the test is done with it, however it ends.
    pub struct Running(pub Child);

    impl Drop for Running {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    /// Start `conductor server run` in `home`, with a config that doesn't ask Tailscale for host
    /// names. Returns it and its port, once it listens.
    pub fn start_server(home: &Path) -> (Running, u16) {
        let config = "[server]\ntailscale_hosts = false\n";
        start_server_with(home, config, &[], Stdio::null())
    }

    /// [`start_server`] with the content `config` of `config.toml`, the folders `extra_path` first
    /// on `PATH`, and its log, which goes to stdout, in `stdout`.
    pub fn start_server_with(
        home: &Path,
        config: &str,
        extra_path: &[&Path],
        stdout: Stdio,
    ) -> (Running, u16) {
        std::fs::write(home.join("config.toml"), config).unwrap();
        // Free when asked; the server binds it a moment later.
        let port = TcpListener::bind(("127.0.0.1", 0))
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let mut cmd = conductor_cmd(home);
        let child = apply_fixed_env(&mut cmd, home, extra_path)
            .args(["server", "run"])
            .env("CONDUCTOR_PORT", port.to_string())
            .stdin(Stdio::null())
            .stdout(stdout)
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
        (running, port)
    }

    /// `GET path` with `token`: a reader of the response's status line and what follows it.
    pub fn get(
        port: u16,
        path: &str,
        token: Option<&str>,
    ) -> std::io::Result<BufReader<TcpStream>> {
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
    pub fn fetch(port: u16, path: &str, token: Option<&str>) -> (String, String) {
        let mut reader = get(port, path, token).unwrap();
        let status = status_of(&mut reader);
        let mut rest = String::new();
        reader.read_to_string(&mut rest).unwrap();
        (status, rest)
    }

    /// The status code on the response's first line.
    pub fn status_of(reader: &mut impl BufRead) -> String {
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        line.split(' ').nth(1).unwrap_or_default().to_string()
    }
}
