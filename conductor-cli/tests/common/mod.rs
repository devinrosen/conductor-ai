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
