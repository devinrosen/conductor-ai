//! `conductor mcp serve` goes on as a newly installed build, on the same pipes and without a
//! new handshake (#4699). Each test copies the binary to a folder of its own, starts the server
//! from there and replaces the file, as `cargo install` does.
//!
//! "Another build" is the binary with its commit rewritten to another one of the same length, so
//! its `--version`, its process record and its answers name that commit. Linux only: on macOS a
//! changed binary loses its code signature.
#![cfg(target_os = "linux")]

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use conductor_core::test_helpers::{insert_test_wf_run, open_test_db_file};
use serde_json::{json, Value};

mod common;

use common::apply_fixed_env;
use common::mcp::Mcp;

conductor_core::isolate_test_home!();

/// How long a switch, or a notification after it, may take.
const SWITCH_TIMEOUT: Duration = Duration::from_secs(60);

const RUN_ID: &str = "swap-test-run";

/// The built `conductor`. Under a nextest archive (CI's split Test jobs) the compile-time path is
/// the build job's and doesn't exist here: `NEXTEST_BIN_EXE_conductor` names the extracted copy.
fn built_exe() -> std::path::PathBuf {
    std::env::var_os("NEXTEST_BIN_EXE_conductor")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from(env!("CARGO_BIN_EXE_conductor")))
}

/// The commit of the built binary, or `None` when it was built outside git.
fn own_sha() -> Option<String> {
    let out = Command::new(built_exe())
        .arg("--version")
        .output()
        .unwrap();
    let text = String::from_utf8(out.stdout).unwrap();
    let inner = text.rsplit_once('(')?.1;
    let sha = inner.split_whitespace().next()?.to_string();
    (sha.len() >= 7 && sha.chars().all(|c| c.is_ascii_hexdigit())).then_some(sha)
}

/// Another commit of the same length.
fn other_sha(sha: &str) -> String {
    sha.chars()
        .map(|c| std::char::from_digit((c.to_digit(16).unwrap() + 1) % 16, 16).unwrap())
        .collect()
}

/// The built binary with every occurrence of its commit rewritten to [`other_sha`]. Made once.
fn other_build(sha: &str) -> &'static [u8] {
    static BYTES: OnceLock<Vec<u8>> = OnceLock::new();
    BYTES.get_or_init(|| {
        let mut bytes = std::fs::read(built_exe()).unwrap();
        let (from, to) = (sha.as_bytes(), other_sha(sha));
        let mut at = 0;
        let mut found = 0;
        while let Some(i) = bytes[at..].windows(from.len()).position(|w| w == from) {
            let start = at + i;
            bytes[start..start + from.len()].copy_from_slice(to.as_bytes());
            at = start + from.len();
            found += 1;
        }
        assert!(found > 0, "the binary doesn't hold its commit {sha}");
        bytes
    })
}

/// A conductor home, and a folder with the "installed" binary the server runs from.
struct Install {
    home: tempfile::TempDir,
    bin: tempfile::TempDir,
    sha: String,
}

impl Install {
    /// `None`, and the test passes with a note, when the binary has no commit to rewrite.
    fn new() -> Option<Self> {
        let Some(sha) = own_sha() else {
            eprintln!("skipped: the binary was built without a git commit");
            return None;
        };
        let home = tempfile::tempdir().unwrap();
        let bin = tempfile::tempdir().unwrap();
        let exe = bin.path().join("conductor");
        if std::fs::hard_link(built_exe(), &exe).is_err() {
            std::fs::copy(built_exe(), &exe).unwrap();
        }
        // The database the server opens, with a run that is still going.
        let conn = open_test_db_file(&home.path().join("conductor.db"));
        insert_test_wf_run(&conn, RUN_ID, "swap-test", "running", None);
        Some(Install { home, bin, sha })
    }

    fn exe(&self) -> PathBuf {
        self.bin.path().join("conductor")
    }

    fn other(&self) -> String {
        other_sha(&self.sha)
    }

    fn stderr_path(&self) -> PathBuf {
        self.home.path().join("mcp.stderr")
    }

    /// The server, started from the installed file over pipes, its stderr in a file.
    fn start(&self) -> Mcp {
        let mut cmd = Command::new(self.exe());
        apply_fixed_env(&mut cmd, self.home.path(), &[]);
        let stderr = std::fs::File::create(self.stderr_path()).unwrap();
        Mcp::start_with_stderr(cmd, Stdio::from(stderr))
    }

    fn stderr(&self) -> String {
        std::fs::read_to_string(self.stderr_path()).unwrap_or_default()
    }

    /// Put `bytes` in place of the installed file, by a rename as an install does.
    fn install(&self, bytes: &[u8]) {
        let tmp = self.bin.path().join(".conductor.new");
        std::fs::write(&tmp, bytes).unwrap();
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755)).unwrap();
        // A process's start time comes in whole seconds of the boot time, so a file written
        // within a second of the start may look older than it. An install is always newer.
        let later = std::time::SystemTime::now() + Duration::from_secs(3600);
        std::fs::File::options()
            .write(true)
            .open(&tmp)
            .unwrap()
            .set_modified(later)
            .unwrap();
        std::fs::rename(&tmp, self.exe()).unwrap();
    }

    fn install_other_build(&self) {
        self.install(other_build(&self.sha));
    }

    /// The commit the process record of `pid` names.
    fn recorded_sha(&self, pid: u32) -> String {
        let path = self.home.path().join(format!("processes/{pid}.json"));
        let record: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        assert_eq!(record["pid"], pid);
        assert_eq!(record["kind"], "mcp");
        record["git_sha"].as_str().unwrap().to_string()
    }

    /// Wait until the process record of `pid` names `sha`.
    fn wait_for_record(&self, pid: u32, sha: &str) {
        let deadline = Instant::now() + SWITCH_TIMEOUT;
        while self.recorded_sha(pid) != sha {
            assert!(
                Instant::now() < deadline,
                "the record of {pid} doesn't name {sha}; stderr: {}",
                self.stderr()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn complete_run(&self) {
        let conn =
            conductor_core::db::open_database(&self.home.path().join("conductor.db")).unwrap();
        let status = conductor_core::workflow::WorkflowRunStatus::Completed;
        conductor_core::workflow::update_workflow_status(&conn, RUN_ID, status, None, None)
            .unwrap();
    }
}

/// The text of `conductor_get_run` for the test's run. The build that answers names itself in it
/// when it is stale: `(this process)`, with its commit and the one on disk.
fn get_run(mcp: &mut Mcp) -> String {
    let reply = mcp.call("conductor_get_run", json!({"run_id": RUN_ID}));
    assert_eq!(reply["isError"], false, "{reply}");
    reply["content"][0].as_str().unwrap().to_string()
}

fn list_changed(mcp: &Mcp) -> Vec<String> {
    mcp.notifications
        .iter()
        .filter_map(|n| n["method"].as_str())
        .filter(|m| m.ends_with("/list_changed"))
        .map(String::from)
        .collect()
}

/// A request after the file was replaced is answered by the new build, on the same pipes and the
/// same process, which tells the client that the tools and resources changed.
#[test]
fn a_request_after_an_install_is_answered_by_the_new_build() {
    let Some(t) = Install::new() else { return };
    let mut mcp = t.start();
    let pid = mcp.pid();
    let before = get_run(&mut mcp);
    assert!(!before.contains("(this process)"), "{before}");
    assert_eq!(t.recorded_sha(pid), t.sha);
    assert!(list_changed(&mcp).is_empty());

    t.install_other_build();
    let after = get_run(&mut mcp);

    // The new build answered: it registered over the same PID, isn't stale, and said so.
    assert_eq!(t.recorded_sha(pid), t.other());
    assert!(!after.contains("(this process)"), "{after}");
    assert!(after.contains(RUN_ID), "{after}");
    assert!(mcp.is_running());
    assert_eq!(mcp.pid(), pid);
    let line = format!(
        "conductor mcp serve: continuing as build {} (from {})",
        t.other(),
        t.sha
    );
    for method in [
        "notifications/tools/list_changed",
        "notifications/resources/list_changed",
    ] {
        assert!(
            mcp.notification(method, SWITCH_TIMEOUT).is_some(),
            "no {method}; stderr: {}",
            t.stderr()
        );
    }
    assert!(t.stderr().contains(&line), "{}", t.stderr());
    // Without a new `initialize`, the client goes on as before.
    let tools = mcp.request("tools/list", json!({}));
    assert!(
        tools["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|tool| tool["name"] == "conductor_get_run"),
        "{tools}"
    );
    assert_eq!(list_changed(&mcp).len(), 2, "{:?}", mcp.notifications);
}

/// A call that is being answered when the file is replaced holds the switch off and gets its
/// answer, once; the switch comes with the next request.
#[test]
fn a_request_being_answered_during_the_install_gets_its_answer() {
    let Some(t) = Install::new() else { return };
    let mut mcp = t.start();
    let pid = mcp.pid();
    let wait = mcp.send_request(
        "tools/call",
        json!({"name": "conductor_wait_run", "arguments": {
            "run_id": RUN_ID, "timeout_secs": 300, "stall_after_secs": 100_000_000,
        }}),
    );
    // Answered after the wait was read, as the server reads in order.
    get_run(&mut mcp);
    t.install_other_build();

    // The old build answers, as something is being answered.
    let meanwhile = get_run(&mut mcp);
    assert!(meanwhile.contains("(this process)"), "{meanwhile}");
    assert!(
        meanwhile.contains(&format!("build {} → {}", t.sha, t.other())),
        "{meanwhile}"
    );
    assert_eq!(t.recorded_sha(pid), t.sha);
    assert!(list_changed(&mcp).is_empty());

    t.complete_run();
    let answer = mcp.reply(wait);
    assert!(answer.get("error").is_none(), "{answer}");
    let text = Mcp::content(&answer["result"]);
    assert!(text.to_string().contains("completed"), "{text}");

    // Now nothing is being answered: the next request switches.
    let after = get_run(&mut mcp);
    assert!(!after.contains("(this process)"), "{after}");
    assert_eq!(t.recorded_sha(pid), t.other());
    mcp.drain(Duration::from_secs(1));
    assert_eq!(mcp.reply_count(wait), 1, "the wait was answered twice");
}

/// Requests written back to back, the first of which starts the switch and some split across
/// writes, are each answered once.
#[test]
fn requests_written_back_to_back_around_the_switch_are_answered_once_each() {
    let Some(t) = Install::new() else { return };
    let mut mcp = t.start();
    let pid = mcp.pid();
    t.install_other_build();

    let ids: Vec<u64> = (0..20).map(|_| mcp.new_id()).collect();
    let mut bytes = Vec::new();
    for (i, id) in ids.iter().enumerate() {
        let line = if i % 2 == 0 {
            Mcp::request_line(*id, "ping", json!({}))
        } else {
            Mcp::request_line(
                *id,
                "tools/call",
                json!({"name": "conductor_list_repos", "arguments": {}}),
            )
        };
        bytes.extend_from_slice(line.as_bytes());
        bytes.push(b'\n');
    }
    // Split inside a line, so the first part ends with half a request.
    let split = bytes.len() / 2 + 7;
    mcp.write_raw(&bytes[..split]);
    std::thread::sleep(Duration::from_millis(200));
    mcp.write_raw(&bytes[split..]);

    for id in &ids {
        let reply = mcp.reply(*id);
        assert!(reply.get("error").is_none(), "{reply}");
    }
    t.wait_for_record(pid, &t.other());
    assert!(
        mcp.notification("notifications/tools/list_changed", SWITCH_TIMEOUT)
            .is_some(),
        "no switch; stderr: {}",
        t.stderr()
    );
    mcp.drain(Duration::from_secs(1));
    for id in &ids {
        assert_eq!(mcp.reply_count(*id), 1, "request {id}");
    }
    assert!(mcp.is_running());
}

/// A file that doesn't start, or doesn't read this build's handoff, changes nothing. A good build
/// installed after it is switched to.
#[test]
fn a_new_file_that_does_not_start_changes_nothing() {
    let Some(t) = Install::new() else { return };
    let mut mcp = t.start();
    let pid = mcp.pid();
    let fake = "f00dfeed"
        .get(..t.sha.len())
        .unwrap_or("f00dfeed")
        .to_string();
    let variants = [
        (
            "a file that exits at once",
            "#!/bin/sh\nexit 1\n".to_string(),
        ),
        (
            "a build without the handoff",
            format!(
                "#!/bin/sh\ncase \"$1\" in --version) echo 'conductor 0.52.0 ({fake} \
                 2026-01-01T00:00:00Z)';; *) exit 2;; esac\n"
            ),
        ),
    ];
    for (what, script) in &variants {
        t.install(script.as_bytes());
        let text = get_run(&mut mcp);
        assert!(text.contains("(this process)"), "{what}: {text}");
        assert_eq!(t.recorded_sha(pid), t.sha, "{what}");
        assert!(mcp.is_running(), "{what}");
        // A second request doesn't try the file again, and doesn't switch either.
        get_run(&mut mcp);
        assert_eq!(t.recorded_sha(pid), t.sha, "{what}");
    }
    mcp.drain(Duration::from_millis(500));
    assert!(list_changed(&mcp).is_empty(), "{:?}", mcp.notifications);
    assert!(
        t.stderr().contains("can't take over this connection"),
        "{}",
        t.stderr()
    );

    t.install_other_build();
    let text = get_run(&mut mcp);
    assert!(!text.contains("(this process)"), "{text}");
    assert_eq!(t.recorded_sha(pid), t.other());
    assert!(mcp
        .notification("notifications/tools/list_changed", SWITCH_TIMEOUT)
        .is_some());
}

/// A subscription to a run made before the switch reports the run's end after it.
#[test]
fn a_run_subscription_from_before_the_switch_reports_the_runs_end() {
    let Some(t) = Install::new() else { return };
    let mut mcp = t.start();
    let pid = mcp.pid();
    let uri = format!("conductor://run/{RUN_ID}");
    mcp.request("resources/subscribe", json!({"uri": uri}));

    t.install_other_build();
    get_run(&mut mcp);
    assert_eq!(t.recorded_sha(pid), t.other());
    assert!(
        mcp.notification("notifications/resources/list_changed", SWITCH_TIMEOUT)
            .is_some(),
        "{}",
        t.stderr()
    );
    assert!(
        !mcp.notifications
            .iter()
            .any(|n| n["method"] == "notifications/resources/updated"),
        "the run hasn't ended yet"
    );

    t.complete_run();
    let updated = mcp
        .notification("notifications/resources/updated", SWITCH_TIMEOUT)
        .unwrap_or_else(|| panic!("no resources/updated; stderr: {}", t.stderr()));
    assert_eq!(updated["params"]["uri"], uri);
}

/// The installed file is the one the server runs from, so a test can't pass by running another.
#[test]
fn the_server_runs_from_the_installed_file() {
    let Some(t) = Install::new() else { return };
    let mcp = t.start();
    let path = t.home.path().join(format!("processes/{}.json", mcp.pid()));
    let record: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let exe = Path::new(record["exe"].as_str().unwrap()).to_path_buf();
    assert_eq!(exe, t.exe().canonicalize().unwrap());
}
