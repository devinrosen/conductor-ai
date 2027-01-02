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

/// The fd number on which [`output_and_wait_for_all`] hands its pipe to the command. High, so it
/// is clear of the fds conductor opens or is given.
#[cfg(unix)]
const WAIT_FD: i32 = 200;

/// Run `cmd` as [`Command::output`] does, then also wait until every process it started has
/// ended, the detached ones included; panic after `timeout`.
///
/// Rule: a command that starts a detached process (`workflow run --background`, which re-execs
/// itself in a new session) returns before that process is done with `<home>/conductor.db`. A
/// test that removes the home after such a command runs it through this helper. Otherwise the
/// process can make `conductor.db-wal` and `-shm` while `TempDir` removes the folder, the
/// removal fails quietly, and the leftover check fails CI (#4431).
///
/// The command gets the write end of a pipe as fd [`WAIT_FD`], which every process it starts
/// inherits, and the read end sees EOF once the last of them has exited.
#[cfg(unix)]
pub fn output_and_wait_for_all(
    mut cmd: Command,
    timeout: std::time::Duration,
) -> std::process::Output {
    use std::io::Read;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::process::CommandExt;
    use std::process::Stdio;

    let mut fds = [0i32; 2];
    // SAFETY: `pipe` writes two valid fds into `fds`; the return value is checked first.
    assert_eq!(
        unsafe { libc::pipe(fds.as_mut_ptr()) },
        0,
        "pipe() failed: {}",
        std::io::Error::last_os_error()
    );
    // SAFETY: both fds are valid and owned by nothing else.
    let (read, write) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
    // Kept out of every process but the command's, also of those that other tests start.
    // (`pipe2` would be atomic, but macOS has no `pipe2`.)
    for fd in fds {
        // SAFETY: `fd` is a valid fd from pipe().
        let rc = unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
        assert_ne!(rc, -1, "fcntl: {}", std::io::Error::last_os_error());
    }
    let raw = write.as_raw_fd();
    // SAFETY: `dup2` and `fcntl` are async-signal-safe, which is all pre_exec allows.
    unsafe {
        cmd.pre_exec(move || {
            // `dup2` clears CLOEXEC on the copy, so the command and its children inherit it.
            let rc = if raw == WAIT_FD {
                libc::fcntl(raw, libc::F_SETFD, 0)
            } else {
                libc::dup2(raw, WAIT_FD)
            };
            if rc == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // Only the command's processes hold the write end now, so EOF means they have all exited.
    drop(write);
    let output = child.wait_with_output().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut rest = Vec::new();
        let _ = std::fs::File::from(read).read_to_end(&mut rest);
        let _ = tx.send(());
    });
    if rx.recv_timeout(timeout).is_err() {
        panic!(
            "a process the command started is still running after {}s; stdout: {}\nstderr: {}",
            timeout.as_secs(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
    output
}

/// The stdio client of `conductor mcp serve`.
#[cfg(unix)]
pub mod mcp {
    use std::collections::HashMap;
    use std::io::{BufRead, BufReader, Write};
    use std::process::{Child, ChildStdin, Command, Stdio};
    use std::sync::mpsc::{channel, Receiver, RecvTimeoutError};
    use std::time::{Duration, Instant};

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
        /// The notifications the server sent, in order.
        pub notifications: Vec<Value>,
        /// Every reply read, by its ID, also those already handed out: a second reply to one
        /// request shows here.
        replies: HashMap<u64, Vec<Value>>,
        /// How many replies to each ID were handed out.
        taken: HashMap<u64, usize>,
    }

    impl Mcp {
        /// Start the server with `conductor`, a command of the binary with its environment set.
        pub fn start(conductor: Command) -> Self {
            Self::start_with_stderr(conductor, Stdio::null())
        }

        /// [`Self::start`], with the server's stderr going to `stderr`.
        pub fn start_with_stderr(mut conductor: Command, stderr: Stdio) -> Self {
            let mut child = conductor
                .args(["mcp", "serve"])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(stderr)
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
                notifications: Vec::new(),
                replies: HashMap::new(),
                taken: HashMap::new(),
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

        /// The server's process ID.
        pub fn pid(&self) -> u32 {
            self.child.id()
        }

        /// Whether the server's process is still there.
        pub fn is_running(&mut self) -> bool {
            self.child.try_wait().unwrap().is_none()
        }

        fn send(&mut self, message: &Value) {
            writeln!(self.stdin, "{message}").unwrap();
            self.stdin.flush().unwrap();
        }

        /// Write `bytes` to the server as they are.
        pub fn write_raw(&mut self, bytes: &[u8]) {
            self.stdin.write_all(bytes).unwrap();
            self.stdin.flush().unwrap();
        }

        /// A new request ID.
        pub fn new_id(&mut self) -> u64 {
            self.next_id += 1;
            self.next_id
        }

        /// The line of a request, without its newline.
        pub fn request_line(id: u64, method: &str, params: Value) -> String {
            json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}).to_string()
        }

        /// Send a request without waiting for its reply; returns its ID.
        pub fn send_request(&mut self, method: &str, params: Value) -> u64 {
            let id = self.new_id();
            self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
            id
        }

        /// File a message the server sent.
        fn file(&mut self, line: &str) {
            let message: Value = serde_json::from_str(line).unwrap();
            match message["id"].as_u64() {
                Some(id) if message.get("method").is_none() => {
                    self.replies.entry(id).or_default().push(message)
                }
                _ => self.notifications.push(message),
            }
        }

        /// Read what the server sends for up to `timeout`, or until it stops sending.
        fn read_for(&mut self, timeout: Duration) -> Result<(), RecvTimeoutError> {
            let line = self.lines.recv_timeout(timeout)?;
            self.file(&line);
            Ok(())
        }

        /// The next reply to `id` not yet handed out, whole: its `result` or `error`.
        pub fn reply(&mut self, id: u64) -> Value {
            let deadline = Instant::now() + REPLY_TIMEOUT;
            loop {
                let taken = self.taken.get(&id).copied().unwrap_or(0);
                if let Some(reply) = self.replies.get(&id).and_then(|r| r.get(taken)) {
                    let reply = reply.clone();
                    *self.taken.entry(id).or_default() += 1;
                    return reply;
                }
                let left = deadline.saturating_duration_since(Instant::now());
                self.read_for(left).unwrap_or_else(|e| {
                    panic!("no reply to request {id} from conductor mcp serve: {e}")
                });
            }
        }

        /// How many replies to `id` arrived.
        pub fn reply_count(&self, id: u64) -> usize {
            self.replies.get(&id).map_or(0, Vec::len)
        }

        /// Read whatever the server sends within `wait`.
        pub fn drain(&mut self, wait: Duration) {
            let deadline = Instant::now() + wait;
            while let Some(left) = deadline.checked_duration_since(Instant::now()) {
                if self.read_for(left).is_err() {
                    break;
                }
            }
        }

        /// The first notification of `method`, waiting up to `timeout` for it.
        pub fn notification(&mut self, method: &str, timeout: Duration) -> Option<Value> {
            let deadline = Instant::now() + timeout;
            loop {
                if let Some(n) = self.notifications.iter().find(|n| n["method"] == method) {
                    return Some(n.clone());
                }
                let left = deadline.checked_duration_since(Instant::now())?;
                if self.read_for(left).is_err() {
                    return self
                        .notifications
                        .iter()
                        .find(|n| n["method"] == method)
                        .cloned();
                }
            }
        }

        /// Send a request and wait for its `result`; fail the test on an error.
        pub fn request(&mut self, method: &str, params: Value) -> Value {
            let id = self.send_request(method, params);
            let mut reply = self.reply(id);
            assert!(reply.get("error").is_none(), "{method}: {reply}");
            reply["result"].take()
        }

        /// Call `tool`: its `isError`, and its content with any JSON text parsed and its delays
        /// masked, as the queue's goldens have them.
        pub fn call(&mut self, tool: &str, args: Value) -> Value {
            let result = self.request("tools/call", json!({"name": tool, "arguments": args}));
            Self::content(&result)
        }

        /// The content of a `tools/call` result, as [`Self::call`] gives it.
        pub fn content(result: &Value) -> Value {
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
    use std::process::{Child, ChildStderr, Stdio};
    use std::sync::mpsc::{self, Receiver};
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
    /// names. Returns it and its port once it is the one that listens there, which may not be the
    /// first port it tried.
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
        start_server_with_env(home, config, extra_path, &[], stdout)
    }

    /// [`start_server_with`], with the variables `env` set too.
    pub fn start_server_with_env(
        home: &Path,
        config: &str,
        extra_path: &[&Path],
        env: &[(&str, &str)],
        stdout: Stdio,
    ) -> (Running, u16) {
        start_server_at(home, config, extra_path, env, stdout, None)
    }

    /// How many ports [`start_server_at`] tries before it gives up.
    const PORT_TRIES: usize = 5;

    /// [`start_server_with_env`], trying `first_port` first when it is given. A port another
    /// program took first makes it try another one, [`PORT_TRIES`] times at most. It returns only
    /// once its own server holds the listening socket, and panics at once, with the status and
    /// what the server wrote to stderr, when the server exits for another reason.
    pub fn start_server_at(
        home: &Path,
        config: &str,
        extra_path: &[&Path],
        env: &[(&str, &str)],
        stdout: Stdio,
        first_port: Option<u16>,
    ) -> (Running, u16) {
        std::fs::write(home.join("config.toml"), config).unwrap();
        let mut stdout = Some(stdout);
        let mut taken = Vec::new();
        for attempt in 0..PORT_TRIES {
            // Only a guess: another program can take it before the server binds it.
            let port = match first_port.filter(|_| attempt == 0) {
                Some(port) => port,
                None => TcpListener::bind(("127.0.0.1", 0))
                    .unwrap()
                    .local_addr()
                    .unwrap()
                    .port(),
            };
            // A later try's log goes nowhere: the test's `Stdio` can only be given once.
            let out = stdout.take().unwrap_or_else(Stdio::null);
            let mut cmd = conductor_cmd(home);
            let mut child = apply_fixed_env(&mut cmd, home, extra_path)
                .args(["server", "run"])
                .env("CONDUCTOR_PORT", port.to_string())
                .envs(env.iter().copied())
                .stdin(Stdio::null())
                .stdout(out)
                .stderr(Stdio::piped())
                .spawn()
                .expect("start conductor server run");
            let lines = forward_stderr(child.stderr.take().unwrap());
            let mut running = Running(child);
            let pid = running.0.id();
            let deadline = Instant::now() + TIMEOUT;
            loop {
                if let Some(status) = running.0.try_wait().unwrap() {
                    let stderr = collect(&lines);
                    if stderr.contains("Address already in use") {
                        taken.push(port);
                        break;
                    }
                    panic!("conductor server run exited: {status}\n{stderr}");
                }
                if TcpStream::connect(("127.0.0.1", port)).is_ok() && owns_listener(pid, port) {
                    return (running, port);
                }
                assert!(Instant::now() < deadline, "the server doesn't listen");
                std::thread::sleep(Duration::from_millis(50));
            }
        }
        panic!("conductor server run found each port it tried taken: {taken:?}");
    }

    /// Copy each line of `stderr` to the test's stderr, and send it on the channel returned.
    fn forward_stderr(stderr: ChildStderr) -> Receiver<String> {
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                eprintln!("{line}");
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        rx
    }

    /// The lines of an exited server's stderr. It waits a second at most for the pipe to end,
    /// since a process the server started may still hold it open.
    fn collect(lines: &Receiver<String>) -> String {
        let deadline = Instant::now() + Duration::from_secs(1);
        let mut text = String::new();
        while let Some(left) = deadline.checked_duration_since(Instant::now()) {
            match lines.recv_timeout(left) {
                Ok(line) => {
                    text.push_str(&line);
                    text.push('\n');
                }
                Err(_) => break,
            }
        }
        text
    }

    /// Whether the process `pid` itself holds the socket that listens on `port`, and not another
    /// test's server that took the port first.
    #[cfg(target_os = "linux")]
    fn owns_listener(pid: u32, port: u16) -> bool {
        let local = format!(":{port:04X}");
        let mut inodes = Vec::new();
        for table in ["/proc/net/tcp", "/proc/net/tcp6"] {
            let Ok(text) = std::fs::read_to_string(table) else {
                continue;
            };
            // sl local_address rem_address st tx:rx tr:when retrnsmt uid timeout inode
            for row in text.lines().skip(1) {
                let fields: Vec<&str> = row.split_whitespace().collect();
                if fields.len() > 9 && fields[1].ends_with(&local) && fields[3] == "0A" {
                    inodes.push(format!("socket:[{}]", fields[9]));
                }
            }
        }
        if inodes.is_empty() {
            return false;
        }
        let Ok(fds) = std::fs::read_dir(format!("/proc/{pid}/fd")) else {
            return false;
        };
        fds.filter_map(Result::ok)
            .filter_map(|fd| std::fs::read_link(fd.path()).ok())
            .any(|link| {
                inodes
                    .iter()
                    .any(|inode| link.as_os_str() == inode.as_str())
            })
    }

    /// Whether the process `pid` itself holds the socket that listens on `port`, and not another
    /// test's server that took the port first.
    #[cfg(target_os = "macos")]
    fn owns_listener(pid: u32, port: u16) -> bool {
        std::process::Command::new("/usr/sbin/lsof")
            .args(["-nP", "-a", "-p", &pid.to_string()])
            .arg(format!("-iTCP:{port}"))
            .args(["-sTCP:LISTEN", "-t"])
            .stderr(Stdio::null())
            .output()
            .is_ok_and(|out| out.status.success() && !out.stdout.is_empty())
    }

    /// Elsewhere the connect and a server that still runs have to do.
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    fn owns_listener(_pid: u32, _port: u16) -> bool {
        true
    }

    /// `method path` with `token`: a reader of the response's status line and what follows it.
    pub fn request(
        method: &str,
        port: u16,
        path: &str,
        token: Option<&str>,
    ) -> std::io::Result<BufReader<TcpStream>> {
        let mut stream = TcpStream::connect(("127.0.0.1", port))?;
        stream.set_read_timeout(Some(TIMEOUT))?;
        let auth = token.map_or(String::new(), |t| format!("Authorization: Bearer {t}\r\n"));
        let length = if method == "GET" {
            ""
        } else {
            "Content-Length: 0\r\n"
        };
        write!(
            stream,
            "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n{auth}{length}\
             Connection: close\r\n\r\n"
        )?;
        Ok(BufReader::new(stream))
    }

    /// `GET path` with `token`: a reader of the response's status line and what follows it.
    pub fn get(
        port: u16,
        path: &str,
        token: Option<&str>,
    ) -> std::io::Result<BufReader<TcpStream>> {
        request("GET", port, path, token)
    }

    /// The status code of `method path`, and everything after the status line.
    pub fn fetch_with(
        method: &str,
        port: u16,
        path: &str,
        token: Option<&str>,
    ) -> (String, String) {
        let mut reader = request(method, port, path, token).unwrap();
        let status = status_of(&mut reader);
        let mut rest = String::new();
        reader.read_to_string(&mut rest).unwrap();
        (status, rest)
    }

    /// The status code of `GET path`, and everything after the status line.
    pub fn fetch(port: u16, path: &str, token: Option<&str>) -> (String, String) {
        fetch_with("GET", port, path, token)
    }

    /// The status code on the response's first line.
    pub fn status_of(reader: &mut impl BufRead) -> String {
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        line.split(' ').nth(1).unwrap_or_default().to_string()
    }
}

/// A plain HTTP server that answers what the test says, for what a real one never answers.
pub mod scripted {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    /// It listens until the test process ends.
    pub struct Scripted {
        pub port: u16,
        requests: Arc<Mutex<Vec<String>>>,
    }

    impl Scripted {
        /// Answer each request with what `answer` gives for its path: a whole response.
        pub fn start(answer: impl Fn(&str) -> String + Send + 'static) -> Self {
            let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
            let port = listener.local_addr().unwrap().port();
            let requests = Arc::new(Mutex::new(Vec::new()));
            let seen = Arc::clone(&requests);
            std::thread::spawn(move || {
                for stream in listener.incoming() {
                    let Ok(mut stream) = stream else { continue };
                    let head: Vec<String> = BufReader::new(&stream)
                        .lines()
                        .map_while(Result::ok)
                        .take_while(|line| !line.is_empty())
                        .collect();
                    // Also a connection that sends nothing counts.
                    seen.lock().unwrap().push(head.join("\n"));
                    let path = head.first().and_then(|line| line.split(' ').nth(1));
                    let _ = stream.write_all(answer(path.unwrap_or_default()).as_bytes());
                }
            });
            Scripted { port, requests }
        }

        /// The head of each request so far, one connection each.
        pub fn requests(&self) -> Vec<String> {
            self.requests.lock().unwrap().clone()
        }
    }

    /// A 200 with the JSON `body`.
    pub fn json_answer(body: &str) -> String {
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
             Connection: close\r\n\r\n{body}",
            body.len()
        )
    }

    /// A 302 to `location`.
    pub fn redirect_to(location: &str) -> String {
        format!(
            "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\n\
             Connection: close\r\n\r\n"
        )
    }
}
