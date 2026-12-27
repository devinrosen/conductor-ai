//! The cost of a headless Claude run stopped before its result (#4541).
//!
//! A run's cost reaches `agent_runs` only from the agent's `result` event, so a run stopped
//! at its turn limit, by a usage limit or by a cancel has none. Claude Code still writes a
//! `cost-state` entry to the session's transcript when its process exits. After a workflow
//! step's attempt, [`fill_stopped_run_cost`] reads this run's part of it and stores it on the
//! agent run, before the attempt's usage is added to the step. Everything here is
//! best-effort: a missing transcript or entry, or a read error, leaves the cost empty with a
//! log line and never changes how the step ends.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use rusqlite::Connection;

use super::transcript::{parse_utc, read_chunk, RunCostPart, RunCostScan};
use crate::agent::{AgentManager, AgentRunStatus, RunMetrics};

/// The longest one attempt waits for its `cost-state`, which Claude Code may write a moment
/// after the run is marked ended. When the entry is already there nothing waits.
pub(crate) const STOPPED_COST_WAIT: Duration = Duration::from_secs(3);
/// The most one read of the transcript takes; the rest comes with the next read.
const READ_CHUNK_BYTES: usize = 8 << 20;
/// How often the transcript is read again while waiting.
const POLL_INTERVAL: Duration = Duration::from_millis(200);

/// What [`fill_stopped_run_cost`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StoppedCost {
    /// Not a stopped Claude run without a cost (a result gave it one, or another runtime).
    Skipped,
    /// No session id, no Claude directory, or no transcript for the session.
    NoTranscript,
    /// The transcript has no `cost-state` with a cost from this run.
    NoEntry,
    /// The transcript or the run row could not be read.
    ReadError,
    /// This run's cost and tokens were stored.
    Stored,
}

/// The name of the directory under `projects/` that Claude Code keeps `working_dir`'s
/// transcripts in: every character but `[A-Za-z0-9]` made `-`.
fn encoded_project_dir(working_dir: &Path) -> String {
    working_dir
        .to_string_lossy()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect()
}

/// Write `data` as the transcript of `session_id` in a Claude directory, where Claude Code
/// keeps one for a run in `working_dir`. Returns the file's path.
#[cfg(test)]
pub(crate) fn write_test_transcript(
    claude_dir: &Path,
    working_dir: &Path,
    session_id: &str,
    data: &str,
) -> PathBuf {
    let project = claude_dir
        .join("projects")
        .join(encoded_project_dir(working_dir));
    std::fs::create_dir_all(&project).unwrap();
    let path = project.join(format!("{session_id}.jsonl"));
    std::fs::write(&path, data).unwrap();
    path
}

/// The transcript of `session_id`: Claude Code keeps it at
/// `<claude_dir>/projects/<cwd, every character but [A-Za-z0-9] made '-'>/<session_id>.jsonl`.
/// When it isn't there (a long path that Claude Code shortens, a symlinked cwd), each project
/// directory is looked in. A session id of anything but `[A-Za-z0-9-]` is refused, so it can't
/// name a path elsewhere.
pub(crate) fn locate_transcript(
    claude_dir: &Path,
    working_dir: &Path,
    session_id: &str,
) -> Option<PathBuf> {
    if session_id.is_empty()
        || !session_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-')
    {
        return None;
    }
    let file = format!("{session_id}.jsonl");
    let projects = claude_dir.join("projects");
    let direct = projects.join(encoded_project_dir(working_dir)).join(&file);
    if direct.exists() {
        return Some(direct);
    }
    std::fs::read_dir(&projects)
        .ok()?
        .filter_map(|e| e.ok())
        .map(|e| e.path().join(&file))
        .find(|p| p.exists())
}

/// Store the cost and tokens of `run_id`'s own part of its session's last `cost-state`, when
/// the run is a Claude run that ended without a result and so without a cost.
///
/// A run with a cost, or `completed`, keeps what its result gave it, so it is counted once.
/// Other runtimes are left alone. The transcript is read again every [`POLL_INTERVAL`] until
/// the entry is there or `wait` has run out; the connection is not held meanwhile. Never
/// fails: what went wrong is logged and the cost stays empty.
pub(crate) fn fill_stopped_run_cost(
    conn: &Mutex<Connection>,
    run_id: &str,
    step_name: &str,
    working_dir: &Path,
    claude_dir: Option<&Path>,
    wait: Duration,
) -> StoppedCost {
    let run = match conn.lock() {
        Ok(c) => AgentManager::new(&c).get_run(run_id),
        Err(_) => {
            tracing::warn!("step '{step_name}': lock poisoned; cost of run {run_id} left empty");
            return StoppedCost::ReadError;
        }
    };
    let run = match run {
        Ok(Some(run)) => run,
        Ok(None) => return StoppedCost::Skipped,
        Err(e) => {
            tracing::warn!("step '{step_name}': cannot read run {run_id}: {e}; cost left empty");
            return StoppedCost::ReadError;
        }
    };
    if run.cost_usd.is_some() || run.status == AgentRunStatus::Completed || run.runtime != "claude"
    {
        return StoppedCost::Skipped;
    }
    let Some(since) = parse_utc(&run.started_at) else {
        tracing::warn!(
            "step '{step_name}': run {run_id} has an unreadable start time {:?}; cost left empty",
            run.started_at
        );
        return StoppedCost::ReadError;
    };
    let path = match (run.session_id.as_deref(), claude_dir) {
        (Some(sid), Some(dir)) => locate_transcript(dir, working_dir, sid),
        _ => None,
    };
    let Some(path) = path else {
        tracing::info!(
            "step '{step_name}': no transcript for run {run_id} (session {:?}); cost left empty",
            run.session_id
        );
        return StoppedCost::NoTranscript;
    };

    // Each read takes only what was appended since the last, so waiting costs the new bytes.
    let deadline = Instant::now() + wait;
    let mut scan = RunCostScan::new(since);
    let mut offset = 0;
    let part = loop {
        loop {
            let chunk = match read_chunk(&path, offset, READ_CHUNK_BYTES) {
                Ok(c) => c,
                Err(e) => {
                    tracing::warn!(
                        "step '{step_name}': cannot read transcript {} of run {run_id}: {e}; cost left empty",
                        path.display()
                    );
                    return StoppedCost::ReadError;
                }
            };
            if chunk.start < offset {
                scan.reset();
            }
            scan.feed(&chunk.bytes);
            offset = chunk.end;
            if chunk.end == chunk.start {
                break;
            }
        }
        match scan.finish() {
            RunCostPart::Found(cs) => break cs,
            RunCostPart::NoEntry => {
                let now = Instant::now();
                if now >= deadline {
                    tracing::info!(
                        "step '{step_name}': no cost-state for run {run_id} in {}; cost left empty",
                        path.display()
                    );
                    return StoppedCost::NoEntry;
                }
                std::thread::sleep(POLL_INTERVAL.min(deadline - now));
            }
        }
    };

    let metrics = RunMetrics {
        cost_usd: part.cost_usd,
        num_turns: None,
        duration_ms: None,
        input_tokens: Some(part.tokens.input),
        output_tokens: Some(part.tokens.output),
        cache_read_input_tokens: Some(part.tokens.cache_read),
        cache_creation_input_tokens: Some(part.tokens.cache_creation),
    };
    let stored = match conn.lock() {
        Ok(c) => AgentManager::new(&c)
            .set_run_metrics(run_id, &metrics)
            .map_err(|e| e.to_string()),
        Err(_) => Err("lock poisoned".to_string()),
    };
    match stored {
        Ok(()) => {
            tracing::info!(
                "step '{step_name}': run {run_id} stopped without a result; cost ${:.4} taken from its transcript",
                part.cost_usd.unwrap_or(0.0)
            );
            StoppedCost::Stored
        }
        Err(e) => {
            tracing::warn!("step '{step_name}': cannot store the cost of run {run_id}: {e}");
            StoppedCost::ReadError
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAX_TURNS: &str = include_str!("testdata/stopped-max-turns.jsonl");
    const USAGE_LIMIT: &str = include_str!("testdata/stopped-usage-limit.jsonl");
    const CANCELLED: &str = include_str!("testdata/stopped-cancelled.jsonl");
    const RESUMED: &str = include_str!("testdata/stopped-resumed.jsonl");

    const WORK_DIR: &str = "/work/conductor-ai/feat-1";

    /// `(cost, input, output, cache_read, cache_creation)` of a row.
    type Usage = (
        Option<f64>,
        Option<i64>,
        Option<i64>,
        Option<i64>,
        Option<i64>,
    );

    /// A database with step `st1` and its agent run `ar1` of `status`, `runtime` and
    /// `session_id`, started at `started_at`, with no cost.
    fn db(
        status: &str,
        runtime: Option<&str>,
        session_id: Option<&str>,
        started_at: &str,
    ) -> Mutex<Connection> {
        let conn = crate::test_helpers::create_test_conn_fk_off();
        crate::test_helpers::insert_test_wf_step(
            &conn,
            "st1",
            "wr",
            "impl",
            "actor",
            "failed",
            0,
            "2026-12-02T10:00:00Z",
            Some("ar1"),
            None,
        );
        conn.execute(
            "INSERT INTO agent_runs (id, prompt, status, started_at, runtime, session_id) \
             VALUES ('ar1', 'p', ?1, ?2, ?3, ?4)",
            rusqlite::params![status, started_at, runtime, session_id],
        )
        .unwrap();
        Mutex::new(conn)
    }

    /// A Claude directory holding `data` as the transcript of `sid` under the encoded cwd.
    fn claude_dir_with(sid: &str, data: &str) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        write_test_transcript(dir.path(), Path::new(WORK_DIR), sid, data);
        dir
    }

    fn usage(conn: &Mutex<Connection>, table: &str, id: &str) -> Usage {
        conn.lock()
            .unwrap()
            .query_row(
                &format!(
                    "SELECT cost_usd, input_tokens, output_tokens, cache_read_input_tokens, \
                     cache_creation_input_tokens FROM {table} WHERE id = ?1"
                ),
                [id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .unwrap()
    }

    fn status(conn: &Mutex<Connection>) -> String {
        conn.lock()
            .unwrap()
            .query_row("SELECT status FROM agent_runs WHERE id = 'ar1'", [], |r| {
                r.get(0)
            })
            .unwrap()
    }

    fn fill(conn: &Mutex<Connection>, dir: &Path, wait: Duration) -> StoppedCost {
        fill_stopped_run_cost(conn, "ar1", "impl", Path::new(WORK_DIR), Some(dir), wait)
    }

    fn add_to_step(conn: &Mutex<Connection>) {
        crate::workflow::add_step_metrics_from_agent_run(&conn.lock().unwrap(), "st1", "ar1")
            .unwrap();
    }

    /// Fill a stopped run of `status` from `fixture` and copy its usage onto the step.
    fn stopped_run_gets(fixture: &str, sid: &str, status_: &str, started_at: &str, want: Usage) {
        let conn = db(status_, Some("claude"), Some(sid), started_at);
        let dir = claude_dir_with(sid, fixture);
        assert_eq!(fill(&conn, dir.path(), Duration::ZERO), StoppedCost::Stored);
        assert_eq!(usage(&conn, "agent_runs", "ar1"), want);
        assert_eq!(status(&conn), status_, "the run's status is unchanged");
        add_to_step(&conn);
        assert_eq!(usage(&conn, "workflow_run_steps", "st1"), want);
    }

    #[test]
    fn a_run_stopped_at_its_turn_limit_gets_its_cost_state() {
        stopped_run_gets(
            MAX_TURNS,
            "11111111-2222-3333-4444-555555555501",
            "failed",
            "2026-12-02T10:00:00Z",
            (
                Some(12.3456),
                Some(1500),
                Some(22000),
                Some(3_400_000),
                Some(210_000),
            ),
        );
    }

    #[test]
    fn a_run_stopped_by_a_usage_limit_gets_its_cost_state() {
        stopped_run_gets(
            USAGE_LIMIT,
            "11111111-2222-3333-4444-555555555502",
            "failed",
            "2026-12-03T14:00:00Z",
            (
                Some(9.125),
                Some(1200),
                Some(14050),
                Some(2_600_000),
                Some(150_000),
            ),
        );
    }

    #[test]
    fn a_cancelled_run_gets_its_cost_state() {
        stopped_run_gets(
            CANCELLED,
            "11111111-2222-3333-4444-555555555503",
            "cancelled",
            "2026-12-04T08:30:00+00:00",
            (
                Some(1.75),
                Some(250),
                Some(3200),
                Some(410_000),
                Some(45_000),
            ),
        );
    }

    #[test]
    fn a_run_that_resumed_a_session_gets_only_its_own_part() {
        // The earlier process ($4.5) ran from 09:00; this run started at 11:00.
        stopped_run_gets(
            RESUMED,
            "11111111-2222-3333-4444-555555555504",
            "failed",
            "2026-12-05T11:00:00Z",
            (
                Some(6.5),
                Some(800),
                Some(11000),
                Some(1_800_000),
                Some(50_000),
            ),
        );
    }

    #[test]
    fn the_stream_tokens_of_a_stopped_run_are_replaced_by_the_cost_state_ones() {
        let sid = "11111111-2222-3333-4444-555555555501";
        let conn = db("failed", Some("claude"), Some(sid), "2026-12-02T10:00:00Z");
        conn.lock()
            .unwrap()
            .execute(
                "UPDATE agent_runs SET input_tokens = 7, output_tokens = 8, num_turns = 30 WHERE id = 'ar1'",
                [],
            )
            .unwrap();
        let dir = claude_dir_with(sid, MAX_TURNS);
        assert_eq!(fill(&conn, dir.path(), Duration::ZERO), StoppedCost::Stored);
        assert_eq!(usage(&conn, "agent_runs", "ar1").1, Some(1500));
        let turns: i64 = conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT num_turns FROM agent_runs WHERE id = 'ar1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(turns, 30, "the turn count is kept");
    }

    const EMPTY: Usage = (None, None, None, None, None);

    /// The run's cost stays empty, its status as it was, and the step gets nothing.
    fn left_empty(conn: &Mutex<Connection>) {
        assert_eq!(usage(conn, "agent_runs", "ar1"), EMPTY);
        assert_eq!(status(conn), "failed");
        add_to_step(conn);
        assert_eq!(usage(conn, "workflow_run_steps", "st1"), EMPTY);
    }

    #[test]
    fn no_transcript_leaves_the_cost_empty() {
        let sid = "11111111-2222-3333-4444-555555555509";
        let conn = db("failed", Some("claude"), Some(sid), "2026-12-02T10:00:00Z");
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            fill(&conn, dir.path(), Duration::from_millis(50)),
            StoppedCost::NoTranscript
        );
        left_empty(&conn);

        // No session id, and no Claude directory.
        let conn = db("failed", Some("claude"), None, "2026-12-02T10:00:00Z");
        assert_eq!(
            fill(&conn, dir.path(), Duration::ZERO),
            StoppedCost::NoTranscript
        );
        left_empty(&conn);
        let conn = db("failed", Some("claude"), Some(sid), "2026-12-02T10:00:00Z");
        assert_eq!(
            fill_stopped_run_cost(
                &conn,
                "ar1",
                "impl",
                Path::new(WORK_DIR),
                None,
                Duration::ZERO
            ),
            StoppedCost::NoTranscript
        );
        left_empty(&conn);
    }

    #[test]
    fn no_entry_leaves_the_cost_empty_after_a_short_wait() {
        let sid = "11111111-2222-3333-4444-555555555501";
        // The transcript without its cost-state line.
        let without: String = MAX_TURNS
            .lines()
            .filter(|l| !l.contains("\"cost-state\""))
            .map(|l| format!("{l}\n"))
            .collect();
        let conn = db("failed", Some("claude"), Some(sid), "2026-12-02T10:00:00Z");
        let dir = claude_dir_with(sid, &without);
        let started = Instant::now();
        assert_eq!(
            fill(&conn, dir.path(), Duration::from_millis(250)),
            StoppedCost::NoEntry
        );
        let took = started.elapsed();
        assert!(took >= Duration::from_millis(250), "waited {took:?}");
        assert!(took < Duration::from_secs(2), "waited {took:?}");
        left_empty(&conn);
    }

    #[test]
    fn an_entry_that_comes_late_is_waited_for() {
        let sid = "11111111-2222-3333-4444-555555555501";
        let without: String = MAX_TURNS
            .lines()
            .filter(|l| !l.contains("\"cost-state\""))
            .map(|l| format!("{l}\n"))
            .collect();
        let conn = db("failed", Some("claude"), Some(sid), "2026-12-02T10:00:00Z");
        let dir = claude_dir_with(sid, &without);
        let path = locate_transcript(dir.path(), Path::new(WORK_DIR), sid).unwrap();
        let writer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            std::fs::write(&path, MAX_TURNS).unwrap();
        });
        assert_eq!(
            fill(&conn, dir.path(), Duration::from_secs(5)),
            StoppedCost::Stored
        );
        writer.join().unwrap();
        assert_eq!(usage(&conn, "agent_runs", "ar1").0, Some(12.3456));
    }

    #[test]
    fn a_transcript_that_grows_and_then_shrinks_while_waiting_is_read_from_its_new_bytes() {
        let sid = "11111111-2222-3333-4444-555555555501";
        let (head, cost) = MAX_TURNS.split_at(MAX_TURNS.find("{\"type\":\"cost-state\"").unwrap());
        let conn = db("failed", Some("claude"), Some(sid), "2026-12-02T10:00:00Z");
        let dir = claude_dir_with(sid, head);
        let path = locate_transcript(dir.path(), Path::new(WORK_DIR), sid).unwrap();
        let cost = cost.to_string();
        let writer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            use std::io::Write;
            let mut f = std::fs::OpenOptions::new()
                .append(true)
                .open(&path)
                .unwrap();
            f.write_all(cost.as_bytes()).unwrap();
        });
        assert_eq!(
            fill(&conn, dir.path(), Duration::from_secs(5)),
            StoppedCost::Stored
        );
        writer.join().unwrap();
        assert_eq!(usage(&conn, "agent_runs", "ar1").0, Some(12.3456));
    }

    #[test]
    fn an_unreadable_transcript_leaves_the_cost_empty() {
        let sid = "11111111-2222-3333-4444-555555555501";
        // A directory where the file should be.
        let conn = db("failed", Some("claude"), Some(sid), "2026-12-02T10:00:00Z");
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(
            dir.path()
                .join("projects")
                .join(encoded_project_dir(Path::new(WORK_DIR)))
                .join(format!("{sid}.jsonl")),
        )
        .unwrap();
        assert_eq!(
            fill(&conn, dir.path(), Duration::from_millis(50)),
            StoppedCost::ReadError
        );
        left_empty(&conn);

        // Garbage, and a cost-state whose cost isn't a number.
        let conn = db("failed", Some("claude"), Some(sid), "2026-12-02T10:00:00Z");
        let garbage = "\u{0}\u{1}not json\n[1,2]\n{\"type\":\"cost-state\",\"totalCostUSD\":\"lots\",\"timestamp\":5}\n{\"type\":";
        let dir = claude_dir_with(sid, garbage);
        assert_eq!(
            fill(&conn, dir.path(), Duration::from_millis(50)),
            StoppedCost::NoEntry
        );
        left_empty(&conn);

        // A start time that can't be read.
        let conn = db("failed", Some("claude"), Some(sid), "yesterday");
        let dir = claude_dir_with(sid, MAX_TURNS);
        assert_eq!(
            fill(&conn, dir.path(), Duration::ZERO),
            StoppedCost::ReadError
        );
        left_empty(&conn);
    }

    #[test]
    fn a_completed_run_keeps_its_result_cost_and_is_counted_once() {
        let sid = "11111111-2222-3333-4444-555555555501";
        let conn = db(
            "completed",
            Some("claude"),
            Some(sid),
            "2026-12-02T10:00:00Z",
        );
        conn.lock()
            .unwrap()
            .execute(
                "UPDATE agent_runs SET cost_usd = 0.75, input_tokens = 40 WHERE id = 'ar1'",
                [],
            )
            .unwrap();
        let dir = claude_dir_with(sid, MAX_TURNS);
        assert_eq!(
            fill(&conn, dir.path(), Duration::ZERO),
            StoppedCost::Skipped
        );
        assert_eq!(
            usage(&conn, "agent_runs", "ar1"),
            (Some(0.75), Some(40), None, None, None)
        );
        add_to_step(&conn);
        assert_eq!(
            usage(&conn, "workflow_run_steps", "st1"),
            (Some(0.75), Some(40), None, None, None)
        );

        // A failed run whose result still gave it a cost keeps that too.
        let conn = db("failed", Some("claude"), Some(sid), "2026-12-02T10:00:00Z");
        conn.lock()
            .unwrap()
            .execute("UPDATE agent_runs SET cost_usd = 0.25 WHERE id = 'ar1'", [])
            .unwrap();
        assert_eq!(
            fill(&conn, dir.path(), Duration::ZERO),
            StoppedCost::Skipped
        );
        assert_eq!(usage(&conn, "agent_runs", "ar1").0, Some(0.25));
    }

    #[test]
    fn another_runtime_is_left_alone() {
        let sid = "11111111-2222-3333-4444-555555555501";
        let conn = db("failed", Some("gemini"), Some(sid), "2026-12-02T10:00:00Z");
        let dir = claude_dir_with(sid, MAX_TURNS);
        assert_eq!(
            fill(&conn, dir.path(), Duration::ZERO),
            StoppedCost::Skipped
        );
        left_empty(&conn);
    }

    #[test]
    fn locate_transcript_looks_in_the_cwd_dir_then_every_project() {
        let sid = "abc-123";
        let dir = tempfile::tempdir().unwrap();
        let file = write_test_transcript(dir.path(), Path::new(WORK_DIR), sid, "{}\n");
        assert_eq!(
            locate_transcript(dir.path(), Path::new(WORK_DIR), sid),
            Some(file.clone())
        );
        // Another cwd: found by the scan.
        assert_eq!(
            locate_transcript(dir.path(), Path::new("/elsewhere/x"), sid),
            Some(file)
        );
        assert_eq!(
            locate_transcript(dir.path(), Path::new(WORK_DIR), "abc-999"),
            None
        );
        // Not a session id: never a path.
        for bad in ["", "../abc-123", "abc/123", "abc.123", "abc 123"] {
            assert_eq!(
                locate_transcript(dir.path(), Path::new(WORK_DIR), bad),
                None
            );
        }
        // No projects directory at all.
        let empty = tempfile::tempdir().unwrap();
        assert_eq!(
            locate_transcript(empty.path(), Path::new(WORK_DIR), sid),
            None
        );
    }
}
