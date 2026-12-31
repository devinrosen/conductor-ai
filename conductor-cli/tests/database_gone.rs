//! A queue runner and `queue serve-outside` whose database is gone end themselves with exit code
//! 77 (#4701): the real binary, in a scratch home that polls every second. That one failed look
//! changes nothing, and the server's own look, are tested in-process in conductor-core and
//! conductor-server.
#![cfg(unix)]

use std::io::{BufRead, BufReader, Read};
use std::path::PathBuf;
use std::process::{Child, ExitStatus, Stdio};
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use conductor_core::db::DATABASE_GONE_EXIT_CODE;
use conductor_core::queue::runner::runner_status;
use conductor_core::queue::seed_outside_run_waiting_in_process;
use conductor_core::test_helpers::{insert_test_repo, insert_test_worktree, open_test_db_file};

mod common;

use common::conductor_cmd;

conductor_core::isolate_test_home!();

/// How long a process may take to start, and to hold its claim.
const START: Duration = Duration::from_secs(60);

/// `[queue] poll_secs` in these homes.
const POLL: Duration = Duration::from_secs(1);

/// Room for a loaded machine on top of three polls.
const MARGIN: Duration = Duration::from_secs(2);

/// How long a test waits for an exit before it kills the process, so that a failure says how long
/// it took instead of hanging.
const GIVE_UP: Duration = Duration::from_secs(30);

/// A scratch home whose config polls every [`POLL`]. Removing it under the process is the point
/// of these tests, so it is removed at the end whatever is left of it.
struct Home {
    dir: PathBuf,
}

impl Home {
    fn new() -> Self {
        // Canonical, as SQLite names the file it opened (macOS's temp folder is a symlink).
        let dir = tempfile::tempdir().unwrap().keep().canonicalize().unwrap();
        std::fs::write(dir.join("config.toml"), "[queue]\npoll_secs = 1\n").unwrap();
        Self { dir }
    }

    fn db(&self) -> PathBuf {
        self.dir.join("conductor.db")
    }

    fn delete(&self) {
        std::fs::remove_dir_all(&self.dir).unwrap();
    }

    /// Put another SQLite database at the path of the home's, as a restored backup is: it keeps
    /// no journal beside it. Returns its bytes.
    fn replace_database(&self) -> Vec<u8> {
        let other = self.dir.join("restored.db");
        {
            let conn = rusqlite::Connection::open(&other).unwrap();
            conn.execute_batch(
                "PRAGMA journal_mode = DELETE;
                 CREATE TABLE restored (x INTEGER);
                 INSERT INTO restored VALUES (1);",
            )
            .unwrap();
        }
        let bytes = std::fs::read(&other).unwrap();
        std::fs::rename(&other, self.db()).unwrap();
        bytes
    }

    /// A run started outside the queue that waits for a place in its own process, so that
    /// `queue serve-outside` goes on serving instead of ending at its first poll.
    fn seed_outside_waiter(&self) {
        let conn = open_test_db_file(&self.db());
        insert_test_repo(&conn, "r1", "alpha", "/tmp/alpha");
        insert_test_worktree(&conn, "w1", "r1", "feat-test", "/tmp/ws/feat-test");
        let until = chrono::Utc::now() + chrono::Duration::hours(1);
        seed_outside_run_waiting_in_process(&conn, "w1", "small", until);
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// A started `conductor` process, killed when the test is done with it, however it ends.
struct Process {
    child: Child,
    stderr: Option<JoinHandle<String>>,
}

impl Process {
    /// Start `conductor <args>` in `home` and wait for its first line, which starts with `started`.
    fn start(home: &Home, args: &[&str], started: &'static str) -> Self {
        let mut child = conductor_cmd(&home.dir)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stderr = child.stderr.take().unwrap();
        let stderr = std::thread::spawn(move || {
            let mut text = String::new();
            let _ = stderr.read_to_string(&mut text);
            text
        });
        let (tx, rx) = mpsc::channel();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        std::thread::spawn(move || {
            for line in stdout.lines() {
                let Ok(line) = line else { break };
                if line.starts_with(started) {
                    let _ = tx.send(());
                }
            }
        });
        let mut process = Self {
            child,
            stderr: Some(stderr),
        };
        if rx.recv_timeout(START).is_err() {
            process.kill();
            panic!("`{}` didn't start: {}", args.join(" "), process.stderr());
        }
        process
    }

    fn pid(&self) -> u32 {
        self.child.id()
    }

    /// Wait until it has exited; after [`GIVE_UP`] kill it and fail with its stderr. Returns its
    /// status and how long it took.
    fn wait_exit(&mut self) -> (ExitStatus, Duration) {
        let since = Instant::now();
        while since.elapsed() < GIVE_UP {
            if let Some(status) = self.child.try_wait().unwrap() {
                return (status, since.elapsed());
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        self.kill();
        panic!(
            "still running after {}s; stderr: {}",
            GIVE_UP.as_secs(),
            self.stderr()
        );
    }

    fn kill(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }

    /// All it wrote on stderr. Only once it has exited.
    fn stderr(&mut self) -> String {
        self.stderr
            .take()
            .map(|reader| reader.join().unwrap())
            .unwrap_or_default()
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        self.kill();
    }
}

/// Poll `done` until it holds; fail the test with `what` after [`START`].
fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + START;
    while !done() {
        assert!(Instant::now() < deadline, "not within {START:?}: {what}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// `queue run --foreground` in `home`, once it holds the runner's claim and has polled.
fn start_runner(home: &Home) -> Process {
    let runner = Process::start(
        home,
        &["queue", "run", "--foreground"],
        "Queue runner starting",
    );
    let (db, pid) = (home.db(), runner.pid());
    wait_for("the runner holds its claim", || {
        conductor_core::db::open_database(&db)
            .ok()
            .and_then(|conn| runner_status(&conn).ok())
            .is_some_and(|status| status.running && status.pid == Some(pid))
    });
    runner
}

/// `queue serve-outside` in `home`, once it has recorded itself as the server at a poll.
fn start_serve_outside(home: &Home) -> Process {
    home.seed_outside_waiter();
    let server = Process::start(
        home,
        &["queue", "serve-outside"],
        "Serving waiting runs started outside the queue",
    );
    let (db, pid) = (home.db(), server.pid());
    wait_for("serve-outside serves", || {
        conductor_core::db::open_database(&db)
            .ok()
            .and_then(|conn| runner_status(&conn).ok())
            .is_some_and(|status| status.outside_runner.is_some_and(|o| o.pid == pid))
    });
    server
}

/// The process ended with exit code 77, within three polls, and said `line` on stderr.
fn assert_ended(process: &mut Process, line: &str) {
    let (status, took) = process.wait_exit();
    let stderr = process.stderr();
    assert_eq!(
        status.code(),
        Some(DATABASE_GONE_EXIT_CODE),
        "{status:?}; stderr: {stderr}"
    );
    assert!(
        took <= POLL * 3 + MARGIN,
        "it took {took:?}, more than three polls of {POLL:?}; stderr: {stderr}"
    );
    assert!(
        stderr.lines().any(|l| l == line),
        "no line {line:?} on stderr: {stderr}"
    );
}

#[test]
fn a_runner_whose_home_is_deleted_ends_within_three_polls_and_says_why() {
    let home = Home::new();
    let mut runner = start_runner(&home);
    home.delete();
    let line = format!(
        "the database {} is gone: queue runner (pid {}) ends. Start it again with `conductor \
         queue run`",
        home.db().display(),
        runner.pid()
    );
    assert_ended(&mut runner, &line);
    assert!(!home.db().exists(), "no new database at the path");
}

#[test]
fn a_runner_whose_database_is_replaced_ends_and_leaves_the_new_file_as_it_is() {
    let home = Home::new();
    let mut runner = start_runner(&home);
    let bytes = home.replace_database();
    let line = format!(
        "the database {} was replaced by another file: queue runner (pid {}) ends. Start it \
         again with `conductor queue run`",
        home.db().display(),
        runner.pid()
    );
    assert_ended(&mut runner, &line);
    assert_eq!(
        std::fs::read(home.db()).unwrap(),
        bytes,
        "the new file changed"
    );
}

#[test]
fn serve_outside_whose_home_is_deleted_ends_within_three_polls_and_says_why() {
    let home = Home::new();
    let mut server = start_serve_outside(&home);
    home.delete();
    let line = format!(
        "the database {} is gone: queue serve-outside (pid {}) ends.",
        home.db().display(),
        server.pid()
    );
    assert_ended(&mut server, &line);
    assert!(!home.db().exists(), "no new database at the path");
}

#[test]
fn serve_outside_whose_database_is_replaced_ends_and_leaves_the_new_file_as_it_is() {
    let home = Home::new();
    let mut server = start_serve_outside(&home);
    let bytes = home.replace_database();
    let line = format!(
        "the database {} was replaced by another file: queue serve-outside (pid {}) ends.",
        home.db().display(),
        server.pid()
    );
    assert_ended(&mut server, &line);
    assert_eq!(
        std::fs::read(home.db()).unwrap(),
        bytes,
        "the new file changed"
    );
}
