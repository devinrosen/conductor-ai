//! Usage-limit failures (#3492): detect that a run failed because Claude hit a
//! usage limit, record when it can resume (`workflow_runs.resume_after`) and,
//! with `[usage] auto_resume`, start a detached waiter that resumes it.

use std::path::PathBuf;

use chrono::{DateTime, Utc};
use rusqlite::{params, Connection};
use serde_json::Value;

use super::parse_time;
use crate::config::Config;
use crate::error::{ConductorError, Result};
use crate::workflow::run_figures::open_usage_wait;
use crate::workflow::{ConductorWorkflowRun, UsageLimitState};

/// A usage-limit failure found on a run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsageLimitHit {
    /// `"five_hour"` or `"seven_day"` when known.
    pub window: Option<&'static str>,
    /// When the rejected window resets, if known and in the future.
    pub resets_at: Option<DateTime<Utc>>,
}

fn epoch(v: &Value) -> Option<DateTime<Utc>> {
    let secs = v.as_i64().or_else(|| v.as_f64().map(|f| f as i64))?;
    DateTime::from_timestamp(secs, 0)
}

fn text_window(lower: &str) -> &'static str {
    if lower.contains("weekly") || lower.contains("7-day") || lower.contains("7 day") {
        "seven_day"
    } else {
        "five_hour"
    }
}

/// Whether `text` is a Claude usage-limit message ("You've hit your 5-hour
/// limit", "Claude AI usage limit reached|<epoch>"). The inner option is the
/// reset time when the text carries one (the legacy `|<epoch>` form).
pub fn is_usage_limit_text(text: &str) -> Option<Option<DateTime<Utc>>> {
    let lower = text.to_lowercase();
    let matched = (lower.contains("hit your") && lower.contains("limit"))
        || lower.contains("usage limit reached");
    if !matched {
        return None;
    }
    let reset = text.split('|').nth(1).and_then(|rest| {
        let digits: String = rest
            .trim_start()
            .chars()
            .take_while(char::is_ascii_digit)
            .collect();
        digits.parse::<i64>().ok().and_then(|s| {
            // Seconds, or milliseconds from some clients.
            let s = if s > 100_000_000_000 { s / 1000 } else { s };
            DateTime::from_timestamp(s, 0)
        })
    });
    Some(reset)
}

/// The window a stored `rate_limit_info` JSON reports as rejected, with its reset
/// time: a `unifiedWindows` entry whose `status` is `rejected`, else the
/// top-level `rateLimitType` when the top-level `status` is `rejected`.
pub fn rejected_window(raw: &str) -> Option<(&'static str, Option<DateTime<Utc>>)> {
    let info: Value = serde_json::from_str(raw).ok()?;
    let windows = info.get("unifiedWindows").filter(|w| w.is_object());
    for name in ["five_hour", "seven_day"] {
        if let Some(w) = windows.and_then(|w| w.get(name)) {
            if w.get("status").and_then(Value::as_str) == Some("rejected") {
                return Some((name, w.get("resetsAt").and_then(epoch)));
            }
        }
    }
    if info.get("status").and_then(Value::as_str) == Some("rejected") {
        let name = match info.get("rateLimitType").and_then(Value::as_str) {
            Some("seven_day") | Some("seven_day_opus") | Some("seven_day_sonnet") => "seven_day",
            _ => "five_hour",
        };
        let resets = info
            .get("resetsAt")
            .and_then(epoch)
            .or_else(|| windows.and_then(|w| w.get(name)?.get("resetsAt").and_then(epoch)));
        return Some((name, resets));
    }
    None
}

/// Look through the agent runs of `workflow_run_id`'s tree (the run and every child
/// workflow run) that started at or after `since` for a usage-limit failure: a
/// failed agent run whose text says so, or a stored reading with a rejected window.
/// `resets_at` is kept only when it is after `now`.
pub fn detect_usage_limit(
    conn: &Connection,
    workflow_run_id: &str,
    since: DateTime<Utc>,
    now: DateTime<Utc>,
) -> Result<Option<UsageLimitHit>> {
    let mut stmt = conn.prepare(
        "WITH RECURSIVE tree(id, parent_run_id) AS ( \
         SELECT id, parent_run_id FROM workflow_runs WHERE id = ?1 \
         UNION ALL \
         SELECT w.id, w.parent_run_id FROM workflow_runs w \
         JOIN tree t ON w.parent_workflow_run_id = t.id) \
         SELECT a.id, a.status, a.result_text, a.started_at FROM agent_runs a \
         WHERE a.parent_run_id IN (SELECT parent_run_id FROM tree) \
         ORDER BY a.started_at DESC",
    )?;
    let agents = stmt
        .query_map([workflow_run_id], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, String>(3)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    let future = |d: Option<DateTime<Utc>>| d.filter(|d| *d > now);
    let mut found: Option<UsageLimitHit> = None;
    // Keep the first hit that has a reset time; otherwise the first hit.
    let mut consider = |hit: UsageLimitHit| {
        let keep = matches!(&found, Some(f) if f.resets_at.is_some() || hit.resets_at.is_none());
        if !keep {
            found = Some(hit);
        }
    };

    for (agent_id, status, text, started_at) in agents {
        if parse_time(&started_at).is_none_or(|t| t < since) {
            continue;
        }
        let mut rd = conn.prepare(
            "SELECT raw, five_hour_resets_at, seven_day_resets_at FROM usage_readings \
             WHERE agent_run_id = ?1 ORDER BY observed_at DESC, id DESC",
        )?;
        let readings = rd
            .query_map(params![agent_id], |r| {
                Ok((
                    r.get::<_, Option<String>>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, Option<String>>(2)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;

        // The newest reading's reset for a window, used when the signal has none.
        let reading_reset = |window: &str| {
            readings.iter().find_map(|(_, five, seven)| {
                let s = if window == "seven_day" { seven } else { five };
                future(s.as_deref().and_then(parse_time))
            })
        };

        for (raw, _, _) in &readings {
            if let Some((window, resets)) = raw.as_deref().and_then(rejected_window) {
                consider(UsageLimitHit {
                    window: Some(window),
                    resets_at: future(resets).or_else(|| reading_reset(window)),
                });
            }
        }
        if status == "failed" {
            if let Some(reset) = text.as_deref().and_then(is_usage_limit_text) {
                let window = text_window(&text.as_deref().unwrap_or("").to_lowercase());
                consider(UsageLimitHit {
                    window: Some(window),
                    resets_at: future(reset).or_else(|| reading_reset(window)),
                });
            }
        }
    }
    Ok(found)
}

/// Starts the waiter for a run (a test double records the calls).
pub trait WaiterSpawner {
    fn spawn(&self, run_id: &str, resume_after: &str) -> Result<()>;
}

/// Spawns `conductor workflow resume <id> --after <ts>` detached from this process.
pub struct DetachedWaiterSpawner {
    /// Directory holding the `conductor` binary; `conductor` on `PATH` when absent.
    pub conductor_bin_dir: Option<PathBuf>,
    /// The database the run lives in, passed down as `CONDUCTOR_DB_PATH`.
    pub db_path: PathBuf,
}

impl WaiterSpawner for DetachedWaiterSpawner {
    #[cfg(unix)]
    fn spawn(&self, run_id: &str, resume_after: &str) -> Result<()> {
        use std::os::unix::process::CommandExt;
        use std::process::{Command, Stdio};

        let exe = self
            .conductor_bin_dir
            .as_ref()
            .map(|d| d.join("conductor"))
            .filter(|p| p.exists())
            .unwrap_or_else(|| PathBuf::from("conductor"));
        let log_dir = self
            .db_path
            .parent()
            .map(|p| p.join("logs"))
            .unwrap_or_else(|| PathBuf::from("logs"));
        let log_path = log_dir.join(format!("usage-waiter-{run_id}.log"));
        let io_err = |what: &str, path: &std::path::Path, e: std::io::Error| {
            ConductorError::Workflow(format!(
                "usage waiter for run {run_id} not started: failed to {what} {path:?}: {e}"
            ))
        };
        std::fs::create_dir_all(&log_dir).map_err(|e| io_err("create log dir", &log_dir, e))?;
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)
            .map_err(|e| io_err("open log", &log_path, e))?;
        let log_err = log
            .try_clone()
            .map_err(|e| io_err("duplicate log handle for", &log_path, e))?;

        let mut cmd = Command::new(&exe);
        cmd.args(["workflow", "resume", run_id, "--after", resume_after])
            .env("CONDUCTOR_DB_PATH", &self.db_path)
            .stdin(Stdio::null())
            .stdout(Stdio::from(log))
            .stderr(Stdio::from(log_err));
        // SAFETY: setsid is async-signal-safe; it detaches the waiter from the
        // caller's session so it outlives a closed terminal or a killed TUI.
        unsafe {
            cmd.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
        // Not waited on: the waiter runs until the window resets.
        cmd.spawn().map_err(|e| {
            ConductorError::Workflow(format!("failed to start usage waiter {exe:?}: {e}"))
        })?;
        Ok(())
    }

    #[cfg(not(unix))]
    fn spawn(&self, _run_id: &str, _resume_after: &str) -> Result<()> {
        tracing::warn!("usage auto_resume is not supported on this platform");
        Ok(())
    }
}

/// Called after a top-level run's engine returned a failure. If the run is
/// `failed` and a usage limit caused it with a known future reset time, records
/// `resume_after` on it and, when `[usage] auto_resume` is on and the run has
/// auto-resumed fewer than `auto_resume_max` times, starts a waiter.
pub fn record_usage_limit_failure(
    conn: &Connection,
    config: &Config,
    run_id: &str,
    since: DateTime<Utc>,
    now: DateTime<Utc>,
    spawner: &dyn WaiterSpawner,
) -> Result<Option<UsageLimitHit>> {
    let Some(run) = crate::workflow::get_workflow_run(conn, run_id)? else {
        return Ok(None);
    };
    if run.status != crate::workflow::WorkflowRunStatus::Failed {
        return Ok(None);
    }
    let Some(hit) = detect_usage_limit(conn, run_id, since, now)? else {
        return Ok(None);
    };
    // Before the return below: a person can resume a run whose reset time is unknown. Without a
    // resume the wait stays open, and covers none of the run.
    let stopped_at = run.ended_at.clone().unwrap_or_else(|| now.to_rfc3339());
    if let Err(e) = open_usage_wait(conn, run_id, &stopped_at) {
        tracing::warn!(run_id, "could not record the run's usage-limit pause: {e}");
    }
    let Some(resets_at) = hit.resets_at else {
        tracing::warn!(
            run_id,
            "run failed on a usage limit but no reset time is known"
        );
        return Ok(None);
    };
    let resume_after = resets_at.to_rfc3339();
    let auto_resumes =
        crate::workflow::manager::usage_resume::record_usage_limit(conn, run_id, &resume_after)?;
    if config.usage.auto_resume && auto_resumes < i64::from(config.usage.auto_resume_max) {
        spawner.spawn(run_id, &resume_after)?;
    }
    Ok(Some(hit))
}

/// Whether a waiter is running that resumes the run after the reset.
pub(crate) fn waiter_is_alive(limit: &UsageLimitState) -> bool {
    limit
        .waiter_pid
        .and_then(|pid| u32::try_from(pid).ok())
        .is_some_and(crate::process_utils::pid_is_alive)
}

/// What the cancel of `run_id`, which waited for a usage reset, did, to follow the run's name in a
/// sentence. A queue item's ticket run stays failed, any other run is cancelled
/// ([`cancel_run`](crate::workflow::cancel_run)).
pub fn cancelled_wait_message(conn: &Connection, run_id: &str) -> &'static str {
    let failed = crate::workflow::get_workflow_run(conn, run_id)
        .ok()
        .flatten()
        .is_some_and(|run| run.status == crate::workflow::WorkflowRunStatus::Failed);
    if failed {
        "no longer waits for its usage reset. It stays failed, and its queue item can be retried \
         after the queue runner's next poll (see `conductor queue status`)."
    } else {
        "cancelled; its pending usage-limit waiter was stopped."
    }
}

/// One line about a run's pending usage-limit resume, for `run-show`,
/// `workflow active`, `conductor_get_run` and the TUI.
pub fn render_usage_limit(run: &ConductorWorkflowRun, now: DateTime<Utc>) -> Option<String> {
    let limit = run.usage_limit.as_ref()?;
    let at = parse_time(&limit.resume_after)?;
    let when = super::admission::local_time(&at);
    let secs = (at - now).num_seconds();
    let rel = if secs > 0 {
        let (h, m) = (secs / 3600, (secs % 3600) / 60);
        if h > 0 {
            format!("in {h}h{m:02}m")
        } else {
            format!("in {m}m")
        }
    } else {
        "now".to_string()
    };
    let waiter = match limit.waiter_pid {
        Some(pid) if waiter_is_alive(limit) => format!("waiter pid {pid}"),
        Some(_) => "no waiter is running".to_string(),
        None => format!(
            "no waiter is running; run `conductor workflow resume {}` after then",
            run.id
        ),
    };
    let head = if limit.waiter_pid.is_some() {
        "resumes after"
    } else {
        "can resume after"
    };
    Some(format!("Usage limit: {head} {when} ({rel}), {waiter}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_helpers::{create_test_conn_fk_off as create_test_conn, insert_test_wf_run};
    use std::cell::RefCell;

    #[derive(Default)]
    struct Recorder(RefCell<Vec<(String, String)>>);
    impl WaiterSpawner for Recorder {
        fn spawn(&self, run_id: &str, resume_after: &str) -> Result<()> {
            self.0
                .borrow_mut()
                .push((run_id.to_string(), resume_after.to_string()));
            Ok(())
        }
    }

    fn at(secs: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(1_796_200_000 + secs, 0).unwrap()
    }

    fn add_agent(conn: &Connection, id: &str, parent: &str, status: &str, text: &str, t: i64) {
        conn.execute(
            "INSERT INTO agent_runs (id, worktree_id, prompt, status, result_text, started_at, \
             parent_run_id) VALUES (?1, 'w', 'p', ?2, ?3, ?4, ?5)",
            params![id, status, text, at(t).to_rfc3339(), parent],
        )
        .unwrap();
    }

    fn add_reading(conn: &Connection, agent: &str, raw: &str, observed: i64) {
        conn.execute(
            "INSERT INTO usage_readings (id, observed_at, agent_run_id, raw) \
             VALUES (?1, ?2, ?3, ?4)",
            params![crate::new_id(), at(observed).to_rfc3339(), agent, raw],
        )
        .unwrap();
    }

    fn rejected_raw(resets: i64) -> String {
        serde_json::json!({
            "status": "rejected", "rateLimitType": "five_hour",
            "unifiedWindows": {"five_hour": {"status": "rejected",
                "resetsAt": at(resets).timestamp(), "utilization": 1.0}}
        })
        .to_string()
    }

    #[test]
    fn text_detection() {
        assert_eq!(
            is_usage_limit_text("You've hit your 5-hour limit · resets 6pm"),
            Some(None)
        );
        assert_eq!(
            is_usage_limit_text("You've hit your weekly limit"),
            Some(None)
        );
        assert_eq!(
            is_usage_limit_text("Claude AI usage limit reached|1796203600"),
            Some(Some(at(3600)))
        );
        assert_eq!(is_usage_limit_text("compilation failed"), None);
    }

    #[test]
    fn rejected_window_from_readings() {
        let (w, r) = rejected_window(&rejected_raw(100)).unwrap();
        assert_eq!((w, r), ("five_hour", Some(at(100))));
        let legacy = format!(
            r#"{{"status":"rejected","rateLimitType":"seven_day","resetsAt":{}}}"#,
            at(5).timestamp()
        );
        assert_eq!(rejected_window(&legacy), Some(("seven_day", Some(at(5)))));
        assert_eq!(
            rejected_window(r#"{"status":"allowed_warning","rateLimitType":"five_hour"}"#),
            None
        );
        assert_eq!(rejected_window(r#"{"status":"allowed"}"#), None);
    }

    fn failed_run(conn: &Connection) {
        insert_test_wf_run(conn, "r1", "wf", "failed", Some("boom"));
        conn.execute(
            "UPDATE workflow_runs SET parent_run_id = 'p1' WHERE id = 'r1'",
            [],
        )
        .unwrap();
    }

    fn auto_config(max: u32) -> Config {
        let mut c = Config::default();
        c.usage.auto_resume = true;
        c.usage.auto_resume_max = max;
        c
    }

    fn resume_after_of(conn: &Connection) -> Option<String> {
        conn.query_row(
            "SELECT resume_after FROM workflow_runs WHERE id='r1'",
            [],
            |r| r.get(0),
        )
        .unwrap()
    }

    #[test]
    fn records_resume_after_from_a_rejected_reading() {
        let conn = create_test_conn();
        failed_run(&conn);
        add_agent(&conn, "a1", "p1", "failed", "boom", 10);
        add_reading(&conn, "a1", &rejected_raw(3600), 11);
        let rec = Recorder::default();
        let hit = record_usage_limit_failure(&conn, &Config::default(), "r1", at(0), at(20), &rec)
            .unwrap()
            .unwrap();
        assert_eq!(hit.resets_at, Some(at(3600)));
        assert_eq!(resume_after_of(&conn), Some(at(3600).to_rfc3339()));
        // auto_resume is off by default: nothing is spawned.
        assert!(rec.0.borrow().is_empty());
        let run = crate::workflow::get_workflow_run(&conn, "r1")
            .unwrap()
            .unwrap();
        assert!(render_usage_limit(&run, at(20))
            .unwrap()
            .contains("can resume after"));
    }

    #[test]
    fn records_from_error_text_with_the_latest_reading_reset() {
        let conn = create_test_conn();
        failed_run(&conn);
        add_agent(
            &conn,
            "a1",
            "p1",
            "failed",
            "You've hit your 5-hour limit",
            10,
        );
        add_reading(
            &conn,
            "a1",
            &serde_json::json!({"status":"allowed","rateLimitType":"five_hour",
                "unifiedWindows":{"five_hour":{"status":"allowed","resetsAt":at(900).timestamp()}}})
            .to_string(),
            5,
        );
        conn.execute(
            "UPDATE usage_readings SET five_hour_resets_at = ?1",
            [at(900).to_rfc3339()],
        )
        .unwrap();
        let rec = Recorder::default();
        let hit = record_usage_limit_failure(&conn, &auto_config(3), "r1", at(0), at(20), &rec)
            .unwrap()
            .unwrap();
        assert_eq!(hit.window, Some("five_hour"));
        assert_eq!(
            rec.0.borrow().as_slice(),
            &[("r1".to_string(), at(900).to_rfc3339())]
        );
    }

    #[test]
    fn a_detected_limit_opens_a_wait_even_without_a_reset_time() {
        let conn = create_test_conn();
        failed_run(&conn);
        conn.execute(
            "UPDATE workflow_runs SET ended_at = ?1",
            [at(15).to_rfc3339()],
        )
        .unwrap();
        let waits = || -> Vec<(String, String, bool)> {
            crate::db::query_collect(
                &conn,
                "SELECT run_id, started_at, ended_at IS NULL FROM conductor_usage_waits",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap()
        };
        let rec = Recorder::default();
        let run = || {
            record_usage_limit_failure(&conn, &Config::default(), "r1", at(0), at(20), &rec)
                .unwrap()
        };
        // Another failure is no pause.
        add_agent(&conn, "a0", "p1", "failed", "boom", 5);
        assert!(run().is_none());
        assert!(waits().is_empty());

        add_agent(&conn, "a1", "p1", "failed", "You've hit your limit", 10);
        assert!(run().is_none());
        let since = at(15).to_rfc3339();
        assert_eq!(waits(), [("r1".to_string(), since.clone(), true)]);
        crate::workflow::mark_run_resuming(&conn, "r1").unwrap();
        assert_eq!(waits(), [("r1".to_string(), since, false)]);
    }

    #[test]
    fn ignores_earlier_executions_other_statuses_and_unknown_resets() {
        let conn = create_test_conn();
        failed_run(&conn);
        // Started before this execution.
        add_agent(&conn, "a0", "p1", "failed", "boom", -100);
        add_reading(&conn, "a0", &rejected_raw(3600), -99);
        let rec = Recorder::default();
        let run = |now| {
            record_usage_limit_failure(&conn, &auto_config(3), "r1", at(0), now, &rec).unwrap()
        };
        assert!(run(at(20)).is_none());
        // Text with no reset time anywhere: nothing recorded.
        add_agent(&conn, "a1", "p1", "failed", "You've hit your limit", 10);
        assert!(run(at(20)).is_none());
        assert_eq!(resume_after_of(&conn), None);
        // A reset in the past is not recorded either.
        add_reading(&conn, "a1", &rejected_raw(5), 11);
        assert!(run(at(20)).is_none());
        // A run that is not failed is left alone.
        add_reading(&conn, "a1", &rejected_raw(3600), 12);
        conn.execute("UPDATE workflow_runs SET status = 'completed'", [])
            .unwrap();
        assert!(run(at(20)).is_none());
        assert!(rec.0.borrow().is_empty());
    }

    #[test]
    fn auto_resume_max_stops_the_waiter() {
        let conn = create_test_conn();
        failed_run(&conn);
        add_agent(&conn, "a1", "p1", "failed", "boom", 10);
        add_reading(&conn, "a1", &rejected_raw(3600), 11);
        conn.execute("UPDATE workflow_runs SET usage_limit_resumes = 3", [])
            .unwrap();
        let rec = Recorder::default();
        let hit =
            record_usage_limit_failure(&conn, &auto_config(3), "r1", at(0), at(20), &rec).unwrap();
        assert!(hit.is_some());
        assert!(resume_after_of(&conn).is_some());
        assert!(rec.0.borrow().is_empty());
    }

    #[test]
    fn finds_a_hit_in_a_child_workflow() {
        let conn = create_test_conn();
        failed_run(&conn);
        insert_test_wf_run(&conn, "child", "inner", "failed", None);
        conn.execute(
            "UPDATE workflow_runs SET parent_run_id = 'pc', parent_workflow_run_id = 'r1' \
             WHERE id = 'child'",
            [],
        )
        .unwrap();
        add_agent(&conn, "a1", "pc", "failed", "boom", 10);
        add_reading(&conn, "a1", &rejected_raw(3600), 11);
        let hit = detect_usage_limit(&conn, "r1", at(0), at(20))
            .unwrap()
            .unwrap();
        assert_eq!(hit.resets_at, Some(at(3600)));
    }

    #[test]
    fn render_without_a_state_is_none() {
        let conn = create_test_conn();
        failed_run(&conn);
        let run = crate::workflow::get_workflow_run(&conn, "r1")
            .unwrap()
            .unwrap();
        assert!(render_usage_limit(&run, at(0)).is_none());
    }

    #[test]
    fn resume_clears_the_pending_state_and_cancel_stops_it() {
        let conn = create_test_conn();
        failed_run(&conn);
        conn.execute(
            "UPDATE workflow_runs SET resume_after = ?1, resume_waiter_pid = 999999999",
            [at(3600).to_rfc3339()],
        )
        .unwrap();
        // Cancel on a pending usage resume: cancelled, state cleared.
        crate::workflow::cancel_run(&conn, "r1", "Cancelled by user").unwrap();
        let (status, after, pid): (String, Option<String>, Option<i64>) = conn
            .query_row(
                "SELECT status, resume_after, resume_waiter_pid FROM workflow_runs",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!((status.as_str(), after, pid), ("cancelled", None, None));
        assert!(cancelled_wait_message(&conn, "r1").starts_with("cancelled;"));

        // A plain failed run keeps the terminal-state error.
        insert_test_wf_run(&conn, "r2", "wf", "failed", None);
        assert!(crate::workflow::cancel_run(&conn, "r2", "x").is_err());

        // A manual resume clears the columns.
        insert_test_wf_run(&conn, "r3", "wf", "failed", None);
        conn.execute(
            "UPDATE workflow_runs SET resume_after = ?1, resume_waiter_pid = 5 WHERE id = 'r3'",
            [at(3600).to_rfc3339()],
        )
        .unwrap();
        crate::workflow::mark_run_resuming(&conn, "r3").unwrap();
        let run = crate::workflow::get_workflow_run(&conn, "r3")
            .unwrap()
            .unwrap();
        assert!(run.usage_limit.is_none());
    }
}
