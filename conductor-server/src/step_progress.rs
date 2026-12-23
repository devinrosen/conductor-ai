//! Notices when a running script step reports other progress (#4123).
//!
//! The workflow engine is another process, so the server polls for it: in a task of its own, with
//! its own connection, because the other pollers can wait on a hook's `git` (#4305).

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use conductor_core::error::Result;
use conductor_core::workflow::{running_scripts, StepProgress};
use rusqlite::Connection;
use tokio::time::MissedTickBehavior;

use crate::events::{ConductorEvent, EventBus};

/// How often the server looks.
const POLL_INTERVAL: Duration = Duration::from_secs(1);

/// The least time between two events of one step.
const EVENT_INTERVAL: Duration = Duration::from_secs(2);

/// What clients know of one step.
#[derive(Default)]
struct Known {
    progress: Option<StepProgress>,
    /// When its last event went out.
    sent: Option<Instant>,
}

/// Compares the progress of the running script steps with what it last announced.
#[derive(Default)]
pub struct StepProgressWatcher {
    /// By step ID; `None` until the first poll.
    known: Option<HashMap<String, Known>>,
}

impl StepProgressWatcher {
    /// The events to emit at `now`: one for each step whose progress changed, unless its last one
    /// is less than [`EVENT_INTERVAL`] old. Then the change waits, and the newest progress goes out
    /// at a later poll. A new output time alone is no change. The first poll only records, and a
    /// failed one keeps what is recorded.
    pub fn poll(&mut self, conn: &Connection, now: Instant) -> Result<Vec<ConductorEvent>> {
        let steps = running_scripts(conn)?;
        let mut before = self.known.take();
        let mut known = HashMap::with_capacity(steps.len());
        let mut events = Vec::new();
        for step in steps {
            let mut state = match &mut before {
                Some(before) => before.remove(&step.step_id).unwrap_or_default(),
                None => Known {
                    progress: step.progress.clone(),
                    sent: None,
                },
            };
            match step.progress {
                // Cleared when its run was resumed: whatever it reports next is news.
                None => state.progress = None,
                Some(progress) => {
                    let may_send = state
                        .sent
                        .is_none_or(|sent| now.duration_since(sent) >= EVENT_INTERVAL);
                    if may_send && state.progress.as_ref() != Some(&progress) {
                        state.progress = Some(progress.clone());
                        state.sent = Some(now);
                        events.push(ConductorEvent::WorkflowStepProgress {
                            run_id: step.run_id,
                            step_id: step.step_id.clone(),
                            step_name: step.step_name,
                            progress,
                            last_output_at: step.last_output_at,
                        });
                    }
                }
            }
            known.insert(step.step_id, state);
        }
        // The steps that no longer run are left out.
        self.known = Some(known);
        Ok(events)
    }
}

/// Emit [`ConductorEvent::WorkflowStepProgress`] on `events` for the changes in the database
/// `db_path`, for as long as the server runs.
pub async fn forward_step_progress(db_path: PathBuf, events: EventBus) {
    let mut interval = tokio::time::interval(POLL_INTERVAL);
    interval.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut own_conn: Option<Connection> = None;
    let mut watcher = StepProgressWatcher::default();
    loop {
        interval.tick().await;
        let path = db_path.clone();
        let polled = tokio::task::spawn_blocking(move || {
            let conn = match own_conn {
                Some(conn) => conn,
                None => match conductor_core::db::open_database(&path) {
                    Ok(conn) => conn,
                    Err(e) => return (None, watcher, Err(e)),
                },
            };
            let found = watcher.poll(&conn, Instant::now());
            (Some(conn), watcher, found)
        })
        .await;
        match polled {
            Ok((conn, kept, found)) => {
                own_conn = conn;
                watcher = kept;
                match found {
                    Ok(found) => found.into_iter().for_each(|event| events.emit(event)),
                    Err(e) => tracing::warn!("step progress watcher failed: {e}"),
                }
            }
            Err(e) => {
                tracing::warn!("step progress watcher panicked: {e}");
                own_conn = None;
                watcher = StepProgressWatcher::default();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use conductor_core::test_helpers::{create_test_conn, insert_test_wf_run, insert_test_wf_step};

    struct Fixture {
        conn: Connection,
        watcher: StepProgressWatcher,
        start: Instant,
    }

    impl Fixture {
        /// Run `run1`, with no step yet.
        fn new() -> Self {
            let conn = create_test_conn();
            insert_test_wf_run(&conn, "run1", "wf", "running", None);
            Fixture {
                conn,
                watcher: StepProgressWatcher::default(),
                start: Instant::now(),
            }
        }

        fn step(&self, id: &str) {
            let started = "2026-01-01T00:00:00Z";
            insert_test_wf_step(
                &self.conn, id, "run1", "verify", "script", "running", 0, started, None, None,
            );
        }

        fn set(&self, id: &str, column: &str, value: Option<&str>) {
            let sql = format!("UPDATE workflow_run_steps SET {column} = ?2 WHERE id = ?1");
            self.conn
                .execute(&sql, rusqlite::params![id, value])
                .unwrap();
        }

        fn report(&self, id: &str, done: u64) {
            let json = format!(r#"{{"doing":"UI tests","done":{done},"total":74}}"#);
            self.set(id, "progress", Some(&json));
        }

        /// The step and the count of each event of a poll `ms` after the start.
        fn poll(&mut self, ms: u64) -> Vec<(String, u64)> {
            let now = self.start + Duration::from_millis(ms);
            let events = self.watcher.poll(&self.conn, now).unwrap();
            events
                .into_iter()
                .map(|event| match event {
                    ConductorEvent::WorkflowStepProgress {
                        run_id,
                        step_id,
                        step_name,
                        progress,
                        ..
                    } => {
                        assert_eq!((run_id.as_str(), step_name.as_str()), ("run1", "verify"));
                        assert_eq!(
                            (progress.doing.as_str(), progress.total),
                            ("UI tests", Some(74))
                        );
                        (step_id, progress.done.unwrap())
                    }
                    other => panic!("unexpected event {other:?}"),
                })
                .collect()
        }
    }

    fn event(step: &str, done: u64) -> Vec<(String, u64)> {
        vec![(step.to_string(), done)]
    }

    #[test]
    fn ten_changes_within_a_second_give_at_most_two_events_and_the_last_arrives() {
        let mut f = Fixture::new();
        f.step("s1");
        assert!(f.poll(0).is_empty());
        let mut seen = Vec::new();
        for i in 1..=10 {
            f.report("s1", i);
            seen.extend(f.poll(i * 100));
        }
        assert_eq!(seen, event("s1", 1));
        assert!(f.poll(2099).is_empty(), "2 s since the event at 100 ms");
        assert_eq!(f.poll(2100), event("s1", 10));
        assert!(f.poll(9000).is_empty(), "nothing changed");
    }

    #[test]
    fn the_first_poll_only_records() {
        let mut f = Fixture::new();
        f.step("s1");
        f.report("s1", 1);
        assert!(f.poll(0).is_empty());
        assert!(f.poll(1000).is_empty());
        // A step that starts later sends its first progress, and has a limit of its own.
        f.report("s1", 2);
        f.step("s2");
        f.report("s2", 7);
        let both = [event("s1", 2), event("s2", 7)].concat();
        assert_eq!(f.poll(1100), both);
    }

    #[test]
    fn a_new_output_time_alone_sends_nothing() {
        let mut f = Fixture::new();
        f.step("s1");
        f.report("s1", 1);
        f.poll(0);
        f.set("s1", "last_output_at", Some("2026-01-01T00:01:00Z"));
        assert!(f.poll(5000).is_empty());
    }

    #[test]
    fn an_ended_step_is_dropped() {
        let mut f = Fixture::new();
        f.step("s1");
        f.poll(0);
        f.report("s1", 1);
        assert_eq!(f.poll(1000), event("s1", 1));
        f.report("s1", 2);
        f.set("s1", "status", Some("completed"));
        assert!(f.poll(5000).is_empty());
        assert!(f.watcher.known.as_ref().unwrap().is_empty());
    }

    #[test]
    fn progress_reported_again_after_a_resume_is_news() {
        let mut f = Fixture::new();
        f.step("s1");
        f.report("s1", 1);
        f.poll(0);
        f.set("s1", "progress", None);
        assert!(f.poll(1000).is_empty());
        f.report("s1", 1);
        assert_eq!(f.poll(2000), event("s1", 1));
    }

    #[test]
    fn a_failed_poll_keeps_what_it_knows() {
        let mut f = Fixture::new();
        f.step("s1");
        f.poll(0);
        let no_tables = Connection::open_in_memory().unwrap();
        assert!(f.watcher.poll(&no_tables, f.start).is_err());
        f.report("s1", 1);
        assert_eq!(f.poll(1000), event("s1", 1));
    }
}
