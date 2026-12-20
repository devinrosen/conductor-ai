//! The detached usage-limit waiter behind `conductor workflow resume <id> --after <ts>`
//! (#3492): claim the run, sleep until its window resets (re-checking the run),
//! run the usage admission check and resume it from the failed step.

use std::time::Duration;

use chrono::{DateTime, Utc};
use rusqlite::Connection;

use super::parse_time;
use crate::config::Config;
use crate::error::{ConductorError, Result};
use crate::workflow::manager::usage_resume::{self, UsageResumeState};
use crate::workflow::WorkflowResult;

/// How often the waiter re-reads the run while it sleeps.
const SLICE: Duration = Duration::from_secs(15);
/// Admission refusals in a row before the waiter gives up.
const MAX_REFUSALS: u32 = 5;
/// Re-check delay when a refusal names no future reset time.
const DEFAULT_RETRY_SECS: i64 = 15 * 60;

/// Time source, injected so tests run instantly.
pub trait WaiterClock {
    fn now(&self) -> DateTime<Utc>;
    fn sleep(&self, d: Duration);
}

pub struct SystemClock;

impl WaiterClock for SystemClock {
    fn now(&self) -> DateTime<Utc> {
        Utc::now()
    }
    fn sleep(&self, d: Duration) {
        std::thread::sleep(d);
    }
}

/// How a waiter ended.
#[derive(Debug)]
pub enum WaiterOutcome {
    /// The waiter could not claim the run; the text says why.
    NotClaimed(String),
    /// The run was resumed, cancelled or deleted while the waiter slept.
    Abandoned(String),
    /// The waiter resumed the run.
    Resumed(Box<WorkflowResult>),
    /// Admission refused the resume [`MAX_REFUSALS`] times in a row; the run keeps
    /// its `resume_after` but has no waiter.
    GaveUp(String),
}

enum RunCheck {
    Mine,
    Gone,
    NotFailed(String),
    Other,
}

fn check_run(conn: &Connection, run_id: &str, pid: u32) -> Result<RunCheck> {
    Ok(match usage_resume::get_usage_resume_state(conn, run_id)? {
        None => RunCheck::Gone,
        Some(st) if st.status != "failed" => RunCheck::NotFailed(st.status),
        Some(st) if st.waiter_pid == Some(i64::from(pid)) => RunCheck::Mine,
        Some(_) => RunCheck::Other,
    })
}

/// The reset time to wait for after an admission refusal: the latest future
/// `resets_at` among the windows that were over their threshold.
pub(crate) fn refusal_reset(
    d: &super::admission::AdmissionDecision,
    now: DateTime<Utc>,
) -> Option<DateTime<Utc>> {
    let future = |w: &super::admission::WindowCheck| {
        w.resets_at
            .as_deref()
            .and_then(parse_time)
            .filter(|t| *t > now)
    };
    let windows: Vec<_> = [&d.five_hour, &d.seven_day].into_iter().flatten().collect();
    windows
        .iter()
        .filter(|w| w.projected_pct > w.threshold_pct)
        .filter_map(|w| future(w))
        .max()
        .or_else(|| windows.iter().filter_map(|w| future(w)).max())
}

/// Wait for `after` (plus up to `[usage] auto_resume_jitter_secs`) and resume run
/// `run_id`, which `pid` (this process) claims first. `resume` does the resume,
/// with the usage admission check on; an
/// [`ConductorError::UsageAdmissionRefused`] from it re-arms the waiter for the
/// refusing window's reset.
pub fn run_waiter(
    conn: &Connection,
    config: &Config,
    run_id: &str,
    after: DateTime<Utc>,
    pid: u32,
    clock: &dyn WaiterClock,
    resume: &mut dyn FnMut() -> Result<WorkflowResult>,
) -> Result<WaiterOutcome> {
    // Claim: only a failed run whose `resume_after` is the time we were given.
    let row = usage_resume::get_usage_resume_state(conn, run_id)?;
    let stored = match row {
        None => return Ok(WaiterOutcome::NotClaimed("the run does not exist".into())),
        Some(st) if st.status != "failed" => {
            return Ok(WaiterOutcome::NotClaimed(format!(
                "the run is {}, not failed",
                st.status
            )))
        }
        Some(UsageResumeState {
            resume_after: None, ..
        }) => {
            return Ok(WaiterOutcome::NotClaimed(
                "the run has no pending usage resume (it was resumed)".into(),
            ))
        }
        Some(UsageResumeState {
            resume_after: Some(s),
            ..
        }) => s,
    };
    if parse_time(&stored) != Some(after) {
        return Ok(WaiterOutcome::NotClaimed(format!(
            "the run's resume time is now {stored}, not the one this waiter was started for"
        )));
    }
    let claimed = usage_resume::claim_usage_waiter(conn, run_id, &stored, pid)?;
    if !claimed {
        return Ok(WaiterOutcome::NotClaimed(
            "another waiter already holds the run".into(),
        ));
    }

    let jitter_max = config.usage.auto_resume_jitter_secs;
    let jitter = if jitter_max == 0 {
        0
    } else {
        let nanos = u64::from(clock.now().timestamp_subsec_nanos());
        (nanos ^ u64::from(pid).wrapping_mul(2_654_435_761)) % (jitter_max + 1)
    };

    let mut target = after;
    let mut refusals = 0u32;
    loop {
        let deadline = target + chrono::Duration::seconds(jitter as i64);
        loop {
            match check_run(conn, run_id, pid)? {
                RunCheck::Mine => {}
                RunCheck::Gone => {
                    return Ok(WaiterOutcome::Abandoned("the run was deleted".into()))
                }
                RunCheck::NotFailed(s) => {
                    return Ok(WaiterOutcome::Abandoned(format!(
                        "the run is {s}; it was resumed or cancelled"
                    )))
                }
                RunCheck::Other => {
                    return Ok(WaiterOutcome::Abandoned(
                        "the run was resumed or handed to another waiter".into(),
                    ))
                }
            }
            let now = clock.now();
            if now >= deadline {
                break;
            }
            let left = (deadline - now).to_std().unwrap_or(SLICE);
            clock.sleep(left.min(SLICE));
        }

        // Hand off: from here the resume owns the run.
        let handed = usage_resume::hand_off_usage_resume(conn, run_id, pid)?;
        if !handed {
            return Ok(WaiterOutcome::Abandoned(
                "the run was resumed or cancelled at the last moment".into(),
            ));
        }

        match resume() {
            Ok(r) => return Ok(WaiterOutcome::Resumed(Box::new(r))),
            Err(ConductorError::UsageAdmissionRefused(d)) => {
                // Admission runs before any status change, so the run is as it was:
                // put the claim back and wait for the next reset.
                refusals += 1;
                let now = clock.now();
                target = refusal_reset(&d, now)
                    .unwrap_or_else(|| now + chrono::Duration::seconds(DEFAULT_RETRY_SECS));
                let give_up = refusals >= MAX_REFUSALS;
                usage_resume::restore_usage_resume(
                    conn,
                    run_id,
                    &target.to_rfc3339(),
                    if give_up { None } else { Some(pid) },
                )?;
                if give_up {
                    return Ok(WaiterOutcome::GaveUp(d.message.clone()));
                }
            }
            Err(e) => return Err(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_helpers::{create_test_conn_fk_off as create_test_conn, insert_test_wf_run};
    use std::cell::{Cell, RefCell};

    const PID: u32 = 4242;

    struct FakeClock {
        now: Cell<DateTime<Utc>>,
        sleeps: RefCell<Vec<Duration>>,
        on_sleep: RefCell<Option<Box<dyn FnMut()>>>,
    }

    impl FakeClock {
        fn new(now: DateTime<Utc>) -> Self {
            Self {
                now: Cell::new(now),
                sleeps: RefCell::new(vec![]),
                on_sleep: RefCell::new(None),
            }
        }
    }

    impl WaiterClock for FakeClock {
        fn now(&self) -> DateTime<Utc> {
            self.now.get()
        }
        fn sleep(&self, d: Duration) {
            self.sleeps.borrow_mut().push(d);
            self.now
                .set(self.now.get() + chrono::Duration::from_std(d).unwrap());
            if let Some(f) = self.on_sleep.borrow_mut().as_mut() {
                f();
            }
        }
    }

    fn at(secs: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(1_796_200_000 + secs, 0).unwrap()
    }

    fn config() -> Config {
        let mut c = Config::default();
        c.usage.auto_resume_jitter_secs = 0;
        c
    }

    fn pending_run(conn: &Connection, after: DateTime<Utc>) {
        insert_test_wf_run(conn, "r1", "wf", "failed", Some("limit"));
        conn.execute(
            "UPDATE workflow_runs SET resume_after = ?1",
            [after.to_rfc3339()],
        )
        .unwrap();
    }

    fn done() -> WorkflowResult {
        WorkflowResult {
            workflow_run_id: "r1".into(),
            workflow_name: "wf".into(),
            all_succeeded: true,
            total_duration_ms: 0,
            extensions: Default::default(),
            suspended: None,
        }
    }

    fn col(conn: &Connection, c: &str) -> Option<i64> {
        conn.query_row(
            &format!("SELECT {c} FROM workflow_runs WHERE id = 'r1'"),
            [],
            |r| r.get(0),
        )
        .unwrap()
    }

    #[test]
    fn sleeps_in_slices_then_resumes() {
        let conn = create_test_conn();
        pending_run(&conn, at(40));
        let clock = FakeClock::new(at(0));
        let mut calls = 0;
        let out = run_waiter(&conn, &config(), "r1", at(40), PID, &clock, &mut || {
            calls += 1;
            Ok(done())
        })
        .unwrap();
        assert!(matches!(out, WaiterOutcome::Resumed(_)));
        assert_eq!(calls, 1);
        assert_eq!(clock.now.get(), at(40));
        assert_eq!(
            clock.sleeps.borrow().as_slice(),
            &[SLICE, SLICE, Duration::from_secs(10)]
        );
        assert_eq!(col(&conn, "usage_limit_resumes"), Some(1));
        // The pid stays until the resume marks the run running, so a watcher sees the
        // hand-off window as a resume under way.
        assert_eq!(col(&conn, "resume_waiter_pid"), Some(i64::from(PID)));
        assert_eq!(col_text(&conn, "resume_after"), None);
    }

    #[test]
    fn claim_fails_when_resume_after_differs_or_run_is_not_failed() {
        let conn = create_test_conn();
        pending_run(&conn, at(40));
        let clock = FakeClock::new(at(0));
        let mut never = || -> Result<WorkflowResult> { panic!("must not resume") };
        let out = run_waiter(&conn, &config(), "r1", at(99), PID, &clock, &mut never).unwrap();
        assert!(matches!(out, WaiterOutcome::NotClaimed(_)));
        conn.execute("UPDATE workflow_runs SET status = 'cancelled'", [])
            .unwrap();
        let out = run_waiter(&conn, &config(), "r1", at(40), PID, &clock, &mut never).unwrap();
        assert!(matches!(out, WaiterOutcome::NotClaimed(_)));
        let out = run_waiter(&conn, &config(), "nope", at(40), PID, &clock, &mut never).unwrap();
        assert!(matches!(out, WaiterOutcome::NotClaimed(_)));
    }

    fn exits_when(change: &'static str) {
        let clock = FakeClock::new(at(0));
        // The change is applied by a hook that runs inside the sleep, through a
        // second handle to a file DB.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("w.db");
        crate::test_helpers::seed_test_db_file(&path);
        let conn = Connection::open(&path).unwrap();
        pending_run(&conn, at(100));
        let other = Connection::open(&path).unwrap();
        *clock.on_sleep.borrow_mut() = Some(Box::new(move || {
            other.execute(change, []).unwrap();
        }));
        let mut never = || -> Result<WorkflowResult> { panic!("must not resume") };
        let out = run_waiter(&conn, &config(), "r1", at(100), PID, &clock, &mut never).unwrap();
        assert!(matches!(out, WaiterOutcome::Abandoned(_)), "{out:?}");
        assert!(clock.now.get() < at(100));
    }

    #[test]
    fn exits_when_cancelled_resumed_or_deleted_during_the_sleep() {
        exits_when("UPDATE workflow_runs SET status = 'cancelled', resume_after = NULL");
        exits_when("UPDATE workflow_runs SET status = 'running', resume_after = NULL");
        exits_when("UPDATE workflow_runs SET resume_waiter_pid = NULL, resume_after = NULL");
        exits_when("DELETE FROM workflow_runs");
    }

    #[test]
    fn an_admission_refusal_re_arms_then_gives_up() {
        let conn = create_test_conn();
        pending_run(&conn, at(0));
        let clock = FakeClock::new(at(0));
        let mut calls = 0u32;
        let out = run_waiter(&conn, &config(), "r1", at(0), PID, &clock, &mut || {
            calls += 1;
            let mut d = refusal();
            if calls == 1 {
                d.five_hour.as_mut().unwrap().resets_at = Some(at(30).to_rfc3339());
            }
            Err(ConductorError::UsageAdmissionRefused(Box::new(d)))
        })
        .unwrap();
        assert!(matches!(out, WaiterOutcome::GaveUp(_)));
        assert_eq!(calls, MAX_REFUSALS);
        // The run keeps a resume time, has no waiter and no automatic resume is counted.
        assert!(col_text(&conn, "resume_after").is_some());
        assert_eq!(col(&conn, "resume_waiter_pid"), None);
        assert_eq!(col(&conn, "usage_limit_resumes"), Some(0));
    }

    fn col_text(conn: &Connection, c: &str) -> Option<String> {
        conn.query_row(
            &format!("SELECT {c} FROM workflow_runs WHERE id = 'r1'"),
            [],
            |r| r.get(0),
        )
        .unwrap()
    }

    fn refusal() -> super::super::admission::AdmissionDecision {
        use super::super::admission::*;
        AdmissionDecision {
            admitted: false,
            forced: false,
            reason: AdmissionReason::FiveHourOver,
            workflow: "wf".into(),
            repo_id: None,
            size: RunSize {
                cost_usd: 1.0,
                duration_secs: 60,
                samples: 0,
                source: RunSizeSource::Default,
            },
            five_hour: Some(WindowCheck {
                estimated_pct: 95.0,
                k: 1.0,
                projected_points: 5.0,
                projected_pct: 100.0,
                threshold_pct: 90.0,
                resets_at: Some(at(600).to_rfc3339()),
                resets_at_local: None,
            }),
            seven_day: None,
            checked_at: at(0).to_rfc3339(),
            probed: false,
            probe_error: None,
            message: "over the 5-hour threshold".into(),
        }
    }

    /// A refusal by the 7-day window, with no 5-hour check.
    fn seven_day_refusal(
        resets_at: Option<DateTime<Utc>>,
    ) -> super::super::admission::AdmissionDecision {
        use super::super::admission::*;
        AdmissionDecision {
            reason: AdmissionReason::SevenDayOver,
            five_hour: None,
            seven_day: Some(WindowCheck {
                estimated_pct: 96.0,
                k: 0.5,
                projected_points: 0.5,
                projected_pct: 96.5,
                threshold_pct: 95.0,
                resets_at: resets_at.map(|t| t.to_rfc3339()),
                resets_at_local: None,
            }),
            message: "over the 7-day threshold".into(),
            ..refusal()
        }
    }

    #[test]
    fn refusal_reset_is_the_seven_day_reset_without_a_five_hour_check() {
        let reset = at(400_000);
        assert_eq!(
            refusal_reset(&seven_day_refusal(Some(reset)), at(0)),
            Some(reset)
        );
        assert_eq!(refusal_reset(&seven_day_refusal(None), at(0)), None);
    }
}
