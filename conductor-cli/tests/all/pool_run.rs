//! `conductor queue pool run` (#4153): the real binary around real commands. Which place counts as
//! a command's own, and what happens to one that ran out, are tested in conductor-core.
#![cfg(unix)]

use std::io::Write;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use conductor_core::queue::{self, QueueState};
use conductor_core::test_helpers::{
    git_fixture, git_rev, insert_test_repo, insert_test_wf_run, insert_test_worktree,
    open_test_db_file, write_fixture,
};
use conductor_core::workflow::step_env::{RUN_ID_ENV, STEP_ENV};
use rusqlite::Connection;
use serde_json::{json, Value};

use crate::common;

use common::{apply_fixed_env, conductor_cmd};

/// How long anything here may take: a waiting command asks for its place every 5 s, and an ended
/// one has 10 s.
const TIMEOUT: Duration = Duration::from_secs(40);

/// Poll `done` until it gives a value; fail the test with `what` after [`TIMEOUT`].
fn wait_for<T>(what: &str, mut done: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        if let Some(value) = done() {
            return value;
        }
        assert!(Instant::now() < deadline, "not in time: {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Whether the process `pid` is gone.
fn gone(pid: libc::pid_t) -> bool {
    // SAFETY: signal 0 only checks that the process exists.
    let ret = unsafe { libc::kill(pid, 0) };
    ret != 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
}

fn send(pid: u32, signal: libc::c_int) {
    // SAFETY: a plain signal to a child this test started and hasn't waited for.
    let ret = unsafe { libc::kill(libc::pid_t::try_from(pid).unwrap(), signal) };
    assert_eq!(ret, 0, "signal {signal} to {pid}");
}

/// A wrapper that runs in the background. Dropped, it is ended with its command.
struct Running(Option<Child>);

impl Running {
    fn pid(&self) -> u32 {
        self.0.as_ref().unwrap().id()
    }

    /// Wait for it to end.
    fn output(mut self) -> Output {
        wait_for("the wrapper ends", || {
            self.0.as_mut().unwrap().try_wait().unwrap()
        });
        self.0.take().unwrap().wait_with_output().unwrap()
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            if matches!(child.try_wait(), Ok(None)) {
                send(child.id(), libc::SIGTERM);
                let _ = child.wait();
            }
        }
    }
}

struct Home {
    dir: tempfile::TempDir,
    conn: Connection,
}

impl Home {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let conn = open_test_db_file(&dir.path().join("conductor.db"));
        Home { dir, conn }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    /// `conductor queue pool run simulator <args>`.
    fn pool_run(&self, args: &[&str]) -> Command {
        let mut cmd = conductor_cmd(self.dir.path());
        cmd.args(["queue", "pool", "run", "simulator"]).args(args);
        cmd
    }

    /// The script `script` with a place in the pool.
    fn wrapped(&self, script: &str) -> Command {
        self.pool_run(&["--", "/bin/sh", "-c", script])
    }

    /// Run `cmd` in the background.
    fn start(&self, mut cmd: Command) -> Running {
        let cmd = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        Running(Some(cmd.spawn().unwrap()))
    }

    /// Start a command that has the place until the file `go` exists.
    fn hold_until(&self, go: &str) -> Running {
        let held = self.path("held");
        let script = format!(
            ": > '{}'; while [ ! -e '{}' ]; do sleep 0.1; done",
            held.display(),
            self.path(go).display()
        );
        let running = self.start(self.wrapped(&script));
        wait_for("the first command starts", || held.exists().then_some(()));
        running
    }

    /// `queue pool list --json`'s view of the pool.
    fn pool(&self) -> Value {
        let out = conductor_cmd(self.dir.path())
            .args(["queue", "pool", "list", "--json"])
            .output()
            .unwrap();
        simulator_pool(&out.stdout)
    }

    /// The label of the command that `cmd` wraps, while it has the place, and the wrapper's PID.
    /// `cmd` runs until the file `go` exists, and must then end well and print nothing.
    fn label_while_it_runs(&self, cmd: Command, go: &str) -> (String, u32) {
        let running = self.start(cmd);
        let pid = running.pid();
        let label = wait_for("the command has the place", || {
            let pool = self.pool();
            Some(pool["holders"][0]["label"].as_str()?.to_string())
        });
        std::fs::write(self.path(go), "").unwrap();
        let out = running.output();
        assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
        assert_eq!(text(&out.stderr), "");
        (label, pid)
    }

    /// A script that runs until the file `go` exists.
    fn until(&self, go: &str) -> String {
        format!(
            "while [ ! -e '{}' ]; do sleep 0.1; done",
            self.path(go).display()
        )
    }

    fn count(&self, entries: &str) -> usize {
        self.pool()[entries].as_array().map_or(0, Vec::len)
    }

    /// A run of the queue item for ticket `label`, in the item's phase `state`.
    fn item_run(&self, label: &str, state: QueueState, run: &str) {
        let workflow = match state {
            QueueState::Merging => "verify-and-merge",
            _ => "ticket-to-pr",
        };
        insert_test_wf_run(&self.conn, run, workflow, "running", None);
        let item = queue::insert_item(&self.conn, "r1", label);
        queue::edit_item(&self.conn, &item, |item| {
            item.state = state;
            match state {
                QueueState::Merging => item.merge_run_id = Some(run.to_string()),
                _ => item.workflow_run_id = Some(run.to_string()),
            }
        })
        .unwrap();
    }
}

/// The pool in the output of `queue pool list --json`; null when it isn't there.
fn simulator_pool(list: &[u8]) -> Value {
    let list: Value = serde_json::from_slice(list).unwrap();
    let pools = list["pools"].as_array().unwrap();
    pools
        .iter()
        .find(|pool| pool["key"] == "simulator")
        .cloned()
        .unwrap_or(Value::Null)
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// The PID that a script wrote to `file`, once its line is complete.
fn read_pid(file: &Path) -> libc::pid_t {
    wait_for("the script writes its PID", || {
        let text = std::fs::read_to_string(file).ok()?;
        text.strip_suffix('\n')?.trim().parse().ok()
    })
}

/// Three commands at once: outside a run, in an agent step and in a merge's acceptance check.
/// Each fails when it finds another one running.
#[test]
fn commands_take_turns_in_a_run_and_outside() {
    let home = Home::new();
    home.item_run("41", QueueState::Running, "ticket-run");
    home.item_run("42", QueueState::Merging, "merge-run");
    let script = format!(
        "mkdir '{0}' || exit 9; sleep 0.5; rmdir '{0}'",
        home.path("busy").display()
    );
    let in_step = |run: Option<(&str, &str)>| {
        let mut cmd = home.wrapped(&script);
        if let Some((run, step)) = run {
            cmd.env(RUN_ID_ENV, run).env(STEP_ENV, step);
        }
        home.start(cmd)
    };
    let running = [
        in_step(None),
        in_step(Some(("ticket-run", "implement"))),
        in_step(Some(("merge-run", "verify-acceptance"))),
    ];
    for running in running {
        let out = running.output();
        assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    }
    assert_eq!(home.count("holders"), 0);
}

#[test]
fn a_command_starts_at_once_when_its_run_has_the_place() {
    let home = Home::new();
    insert_test_wf_run(&home.conn, "root", "ticket-to-pr", "running", None);
    // The `conductor` it runs reads the real clock: the place, taken at that clock, lasts hours.
    let now = chrono::Utc::now();
    queue::give_step_a_place_at(&home.conn, "simulator", "root", "suite", now);

    let mut own = home.pool_run(&["--max-wait", "1s", "--", "echo", "ran"]);
    let out = own.env(RUN_ID_ENV, "root").output().unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), "ran\n");
    assert_eq!(home.count("holders"), 1, "the run keeps its place");

    let mut other = home.pool_run(&["--max-wait", "1s", "--", "echo", "ran"]);
    let out = other.env(RUN_ID_ENV, "another").output().unwrap();
    assert_eq!(out.status.code(), Some(75));
}

/// The real `merged-suites.sh`, as the step that has the pool's only place, runs a suite that
/// takes a place in the same pool (#4403).
#[test]
fn a_suite_of_merged_suites_uses_the_place_of_its_step() {
    let home = Home::new();
    let step = "merged-base-suites";
    insert_test_wf_run(&home.conn, "root", "merge-prepared", "running", None);
    // The `conductor` it runs reads the real clock: the place, taken at that clock, lasts hours.
    let now = chrono::Utc::now();
    queue::give_step_a_place_at(&home.conn, "simulator", "root", step, now);

    let conductor = conductor_cmd(home.dir.path());
    let conductor = Path::new(conductor.get_program());
    // The suite's command lists the pool while it runs. Both files are outside the checkout,
    // which has to stay clean.
    let (suite, listed) = (home.path("ui-test.sh"), home.path("listed.json"));
    let script = format!(
        "'{0}' queue pool run simulator --max-wait 1s -- '{0}' queue pool list --json > '{1}'\n",
        conductor.display(),
        listed.display()
    );
    std::fs::write(&suite, script).unwrap();

    let checkout = tempfile::tempdir().unwrap();
    let repo = checkout.path();
    let config = format!(
        "[commands]\n\n[[test_when]]\npaths = [\"ui/**\"]\nrun = \"sh '{}'\"\n",
        suite.display()
    );
    git_fixture(repo, &["init", "-q"]);
    write_fixture(repo, ".conductor/verify.toml", config);
    git_fixture(repo, &["add", "-A"]);
    git_fixture(repo, &["commit", "-q", "-m", "base"]);
    git_fixture(repo, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
    let from = git_rev(repo, "HEAD");
    write_fixture(repo, "ui/NewTests.swift", "new\n");
    git_fixture(repo, &["add", "-A"]);
    git_fixture(repo, &["commit", "-q", "-m", "change"]);

    let merged_suites =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../.conductor/scripts/merged-suites.sh");
    let mut cmd = Command::new("bash");
    let out = apply_fixed_env(&mut cmd, home.dir.path(), &[])
        .arg(merged_suites)
        .current_dir(repo)
        .env(RUN_ID_ENV, "root")
        .env(STEP_ENV, step)
        .env("MERGED_FROM", from)
        .env("HEAD_SHA", git_rev(repo, "HEAD"))
        .env("BASE_BRANCH", "main")
        .env("ON_FAIL", "report")
        .env("VERIFY_CONFIG_CONDUCTOR", conductor)
        .output()
        .unwrap();
    let said = format!("{}{}", text(&out.stdout), text(&out.stderr));
    assert_eq!(out.status.code(), Some(0), "{said}");
    let stdout = text(&out.stdout);
    let result = stdout
        .split_once("<<<FLOW_OUTPUT>>>")
        .and_then(|(_, rest)| rest.split_once("<<<END_FLOW_OUTPUT>>>"))
        .map(|(result, _)| result)
        .unwrap_or_else(|| panic!("no result: {said}"));
    let result: Value = serde_json::from_str(result).unwrap();
    assert_eq!(result["markers"], json!([]), "{said}");
    let passed = result["suites_passed"].as_str().unwrap();
    assert!(passed.contains("ui-test.sh"), "{said}");

    let own = json!({"kind": "run", "run_id": "root", "step": step});
    let during = simulator_pool(&std::fs::read(&listed).unwrap());
    for (when, pool) in [("during", during), ("after", home.pool())] {
        let holders = pool["holders"].as_array().unwrap();
        assert_eq!(holders.len(), 1, "{when}: {pool}");
        assert_eq!(holders[0]["holder"], own, "{when}");
        assert_eq!(pool["waiters"], json!([]), "{when}");
    }
}

#[test]
fn input_output_and_exit_code_are_the_commands_own() {
    let home = Home::new();
    let mut cmd = home.wrapped("cat; echo problem >&2; exit 3");
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"passed on\n")
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(3));
    assert_eq!(text(&out.stdout), "passed on\n");
    assert_eq!(text(&out.stderr), "problem\n");

    // One that a signal ends has the shell's exit code for it.
    let out = home.wrapped("kill -KILL $$").output().unwrap();
    assert_eq!(out.status.code(), Some(137));
    assert_eq!(home.count("holders"), 0);
}

#[test]
fn a_command_that_cannot_start_exits_as_in_a_shell() {
    let home = Home::new();
    let missing = home.path("missing").display().to_string();
    let out = home.pool_run(&["--", &missing]).output().unwrap();
    assert_eq!(out.status.code(), Some(127));
    assert!(text(&out.stderr).contains(&missing));

    std::fs::write(home.path("plain.txt"), "no program").unwrap();
    let plain = home.path("plain.txt").display().to_string();
    let out = home.pool_run(&["--", &plain]).output().unwrap();
    assert_eq!(out.status.code(), Some(126));
    assert_eq!(home.count("holders"), 0);
}

#[test]
fn a_wrong_pool_or_wait_is_refused() {
    let home = Home::new();
    let ran = home.path("ran").display().to_string();
    for pool in ["agent", "check", "merge:alpha/main", "sim*"] {
        let out = conductor_cmd(home.dir.path())
            .args(["queue", "pool", "run", pool, "--", "touch", &ran])
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(1), "{pool}");
        assert!(text(&out.stderr).contains(pool), "{}", text(&out.stderr));
    }
    let mut cmd = home.pool_run(&["--max-wait", "soon", "--", "touch", &ran]);
    let out = cmd.output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(text(&out.stderr).contains("--max-wait"));
    assert!(!home.path("ran").exists());
}

#[test]
fn a_command_in_a_registered_worktree_shows_it_or_its_label() {
    let home = Home::new();
    let worktree = home.path("fix-12-parser");
    let inside = worktree.join("src");
    std::fs::create_dir_all(&inside).unwrap();
    insert_test_repo(&home.conn, "r1", "my-repo", "/tmp/my-repo");
    let path = worktree.to_str().unwrap();
    insert_test_worktree(&home.conn, "w1", "r1", "fix-12-parser", path);

    let mut cmd = home.wrapped(&home.until("go-1"));
    cmd.current_dir(&inside);
    let (label, pid) = home.label_while_it_runs(cmd, "go-1");
    assert_eq!(label, format!("my-repo/fix-12-parser (sh, pid {pid})"));

    let script = home.until("go-2");
    let args = ["--label", "Test the\tparser", "--", "sh", "-c", &script];
    let mut cmd = home.pool_run(&args);
    cmd.current_dir(&inside);
    let (label, pid) = home.label_while_it_runs(cmd, "go-2");
    assert_eq!(label, format!("Test the parser (sh, pid {pid})"));
}

/// The worktree's row names a repo that isn't there, so the lookup fails.
#[test]
fn a_failed_worktree_lookup_leaves_the_plain_label() {
    let home = Home::new();
    let worktree = home.path("orphan");
    std::fs::create_dir(&worktree).unwrap();
    home.conn
        .pragma_update(None, "foreign_keys", "off")
        .unwrap();
    let path = worktree.to_str().unwrap();
    insert_test_worktree(&home.conn, "w1", "no-such-repo", "orphan", path);

    let mut cmd = home.wrapped(&home.until("go"));
    cmd.current_dir(&worktree);
    let (label, pid) = home.label_while_it_runs(cmd, "go");
    assert_eq!(label, format!("sh (pid {pid})"));
}

/// The pool is full, so a refusal that came after the wait would not come at all.
#[test]
fn an_empty_label_is_refused_before_the_wait() {
    let home = Home::new();
    let first = home.hold_until("go");
    let ran = home.path("ran").display().to_string();
    for label in ["", "   "] {
        let args = ["--label", label, "--", "touch", &ran];
        let out = home.start(home.pool_run(&args)).output();
        assert_eq!(out.status.code(), Some(1), "{label:?}");
        let said = text(&out.stderr);
        assert!(said.contains("--label"), "{said}");
        assert!(!said.contains("waiting for a place"), "{said}");
    }
    assert!(!home.path("ran").exists());

    std::fs::write(home.path("go"), "").unwrap();
    assert_eq!(first.output().status.code(), Some(0));
}

/// The script and the process it left in the background both end, and the next command can start.
#[test]
fn a_signal_ends_the_command_and_frees_the_place() {
    let home = Home::new();
    let (script_pid, background_pid) = (home.path("script.pid"), home.path("background.pid"));
    let running = home.start(home.wrapped(&format!(
        "sleep 600 & echo $! > '{}'; echo $$ > '{}'; wait",
        background_pid.display(),
        script_pid.display()
    )));
    let (script, background) = (read_pid(&script_pid), read_pid(&background_pid));
    assert_eq!(home.count("holders"), 1);

    send(running.pid(), libc::SIGTERM);
    let out = running.output();
    assert_eq!(out.status.code(), Some(143), "{}", text(&out.stderr));
    wait_for("the command's processes end", || {
        (gone(script) && gone(background)).then_some(())
    });
    assert_eq!(home.count("holders"), 0);
}

#[test]
fn a_signal_while_waiting_runs_nothing_and_leaves_the_line() {
    let home = Home::new();
    let first = home.hold_until("go");
    let ran = home.path("ran");
    let waiting = home.start(home.wrapped(&format!(": > '{}'", ran.display())));
    wait_for("the second command waits", || {
        (home.count("waiters") == 1).then_some(())
    });

    send(waiting.pid(), libc::SIGINT);
    let out = waiting.output();
    assert_eq!(out.status.code(), Some(130), "{}", text(&out.stderr));
    assert_eq!(home.count("waiters"), 0);
    assert!(!ran.exists());

    std::fs::write(home.path("go"), "").unwrap();
    assert_eq!(first.output().status.code(), Some(0));
}

/// Nothing gives back the place of a wrapper that is killed. Its lease ends soon, and then the
/// next command takes it, with no queue runner there.
#[test]
fn the_place_of_a_killed_wrapper_runs_out() {
    let home = Home::new();
    // It ends by itself, for macOS, where nothing ends it with its wrapper.
    let killed = home.hold_until("go");
    send(killed.pid(), libc::SIGKILL);
    let status = {
        let mut killed = killed;
        let mut child = killed.0.take().unwrap();
        child.wait().unwrap()
    };
    assert_eq!(status.signal(), Some(libc::SIGKILL));
    std::fs::write(home.path("go"), "").unwrap();
    assert_eq!(home.count("holders"), 1);

    // Both times are the wrapper's, from its own clock, so the length of its lease doesn't
    // depend on what the clock does meanwhile (#4448).
    let (lease, granted): (String, String) = home
        .conn
        .query_row(
            "SELECT lease_until, granted_at FROM runkon_pool_places WHERE pool = 'simulator'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    let time = |s: &str| chrono::DateTime::parse_from_rfc3339(s).unwrap();
    let left = time(&lease) - time(&granted);
    assert!(left <= chrono::Duration::seconds(60), "{left}");

    home.conn
        .execute(
            "UPDATE runkon_pool_places SET lease_until = '2026-01-01T00:00:00.000Z' \
             WHERE pool = 'simulator'",
            [],
        )
        .unwrap();
    let out = home.start(home.wrapped("echo ran")).output();
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), "ran\n");
}

#[test]
fn a_full_pool_gives_up_after_max_wait() {
    let home = Home::new();
    let first = home.hold_until("go");
    let ran = home.path("ran").display().to_string();
    let mut cmd = home.pool_run(&["--max-wait", "1s", "--", "touch", &ran]);
    let out = cmd.output().unwrap();
    assert_eq!(out.status.code(), Some(75));
    let said = text(&out.stderr);
    // Who has the place, and that the command didn't run.
    assert!(said.contains("sh (pid "), "{said}");
    assert!(said.contains("--max-wait"), "{said}");
    assert_eq!(text(&out.stdout), "");
    assert!(!home.path("ran").exists());
    assert_eq!((home.count("holders"), home.count("waiters")), (1, 0));

    std::fs::write(home.path("go"), "").unwrap();
    assert_eq!(first.output().status.code(), Some(0));
}

#[test]
fn a_wrapper_in_a_wrapped_command_does_not_wait_for_it() {
    let home = Home::new();
    let conductor = conductor_cmd(home.dir.path());
    let script = format!(
        "'{}' queue pool run simulator --max-wait 1s -- echo inner",
        Path::new(conductor.get_program()).display()
    );
    let out = home.wrapped(&script).output().unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), "inner\n");
}

#[test]
fn the_pool_list_and_the_status_show_who_has_the_place_and_who_waits() {
    let home = Home::new();
    let first = home.hold_until("go");
    home.item_run("41", QueueState::Running, "ticket-run");
    let mut cmd = home.pool_run(&["--", "echo", "second"]);
    cmd.env(RUN_ID_ENV, "ticket-run").env(STEP_ENV, "implement");
    let second = home.start(cmd);
    wait_for("the second command waits", || {
        (home.count("waiters") == 1).then_some(())
    });

    let pool = home.pool();
    let holder = &pool["holders"][0];
    assert_eq!(holder["holder"]["kind"], "process");
    let label = holder["label"].as_str().unwrap();
    assert!(label.starts_with("sh (pid "), "{label}");
    assert!(
        label.ends_with(&format!("(pid {})", first.pid())),
        "{label}"
    );
    let waiter = pool["waiters"][0]["label"].as_str().unwrap();
    assert_eq!(waiter, "echo (ticket-to-pr at implement)");

    let status = |args: &[&str]| {
        let mut cmd = conductor_cmd(home.dir.path());
        let out = cmd.args(["queue", "status"]).args(args).output().unwrap();
        text(&out.stdout)
    };
    let shown = status(&[]);
    assert!(shown.contains("Pool simulator: has a place: sh"), "{shown}");
    assert!(shown.contains("Pool simulator: waits: echo ("), "{shown}");
    let json: Value = serde_json::from_str(&status(&["--json"])).unwrap();
    let processes = json["runner"]["pool_processes"].as_array().unwrap();
    let has_place: Vec<_> = processes.iter().map(|p| p["has_place"].clone()).collect();
    assert_eq!(has_place, [true, false]);

    std::fs::write(home.path("go"), "").unwrap();
    assert_eq!(first.output().status.code(), Some(0));
    let out = second.output();
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(text(&out.stdout), "second\n");
    let said = text(&out.stderr);
    assert!(said.contains("waiting for a place in the pool simulator"));
}

/// What `queue pool list --json` says of a command (#4808): the run, step and purpose it was
/// started with, as conductor-core's list has them, none of its arguments, and nothing kept once it
/// ended.
#[test]
fn the_pool_list_says_which_run_and_step_a_command_is_for() {
    let home = Home::new();
    home.item_run("41", QueueState::Running, "ticket-run");
    let script = home.until("go");
    let args = [
        "--label",
        "Test the parser",
        "--",
        "/bin/sh",
        "-c",
        &script,
        "--token=s3cret",
    ];
    let mut cmd = home.pool_run(&args);
    cmd.env(RUN_ID_ENV, "ticket-run").env(STEP_ENV, "implement");
    let running = home.start(cmd);
    let holder = wait_for("the command has the place", || {
        home.pool()["holders"].get(0).cloned()
    });
    let want = json!({
        "program": "sh",
        "purpose": "Test the parser",
        "run_id": "ticket-run",
        "step": "implement",
    });
    assert_eq!(holder["command"], want, "{holder}");
    let config = conductor_core::config::Config::default();
    let core =
        queue::pools::pool_overview_json(&home.conn, &config.queue, chrono::Utc::now()).unwrap();
    let pool = core["pools"].as_array().unwrap();
    let pool = pool.iter().find(|p| p["key"] == "simulator").unwrap();
    assert_eq!(pool["holders"][0]["holder"], holder["holder"]);
    assert_eq!(pool["holders"][0]["command"], holder["command"]);
    let shown = holder.to_string();
    for hidden in ["s3cret", "--token", "while"] {
        assert!(!shown.contains(hidden), "{hidden} in {shown}");
    }

    std::fs::write(home.path("go"), "").unwrap();
    let out = running.output();
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    let rows: i64 = home
        .conn
        .query_row("SELECT COUNT(*) FROM queue_pool_commands", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(rows, 0, "the ended command left its row");
}
