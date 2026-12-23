//! What a running script step says it is doing (#4123).
//!
//! A script reports it with a line such as
//! `<<<PROGRESS>>> {"doing": "UI tests", "done": 43, "total": 74}`. runkon writes the latest one to
//! the step's `progress`, and the time of the script's last output to `last_output_at`. Every
//! surface words them here, so that they agree. They are for display only: no workflow condition
//! reads them. The one rule that does look at them is the `stalled` of a script
//! ([`super::step_delay`]).
//!
//! What a running agent step is doing comes from its log instead: `running_step_progress`.

use chrono::{DateTime, Local, Utc};
use runkon_flow::constants::STEP_ROLE_SCRIPT;
use runkon_flow::types::StepProgress;
use rusqlite::Connection;

use super::manager::parse_step_progress;
use super::step_log::fmt_ms;
use super::{WorkflowRun, WorkflowRunStep, WorkflowStepStatus};
use crate::db::query_collect;
use crate::error::Result;

/// `UI tests · 43 of 74`; `UI tests · 43 done` without a total, and `UI tests` without a count.
/// Empty when the script reported neither a text nor a count.
pub fn progress_text(progress: &StepProgress) -> String {
    let count = match (progress.done, progress.total) {
        (Some(done), Some(total)) => format!("{done} of {total}"),
        (Some(done), None) => format!("{done} done"),
        (None, _) => String::new(),
    };
    let doing = progress.doing.trim();
    if doing.is_empty() || count.is_empty() {
        format!("{doing}{count}")
    } else {
        format!("{doing} · {count}")
    }
}

/// What a running script step reported, in words.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScriptProgress {
    /// [`progress_text`], never empty.
    pub text: String,
    /// `last output 12s ago`; `None` when the time isn't known.
    pub last_output: Option<String>,
}

/// What `step` reported as of `now`. `None` unless it is a running script that reported progress.
pub fn script_progress(step: &WorkflowRunStep, now: DateTime<Utc>) -> Option<ScriptProgress> {
    if step.status != WorkflowStepStatus::Running || step.role != STEP_ROLE_SCRIPT {
        return None;
    }
    let text = progress_text(step.progress.as_ref()?);
    let last_output = output_time(step.last_output_at.as_deref()).map(|at| {
        let ago = (now - at).num_milliseconds().max(0);
        format!("last output {} ago", fmt_ms(ago))
    });
    (!text.is_empty()).then_some(ScriptProgress { text, last_output })
}

/// [`script_progress`] as one line: `UI tests · 43 of 74 (last output 12s ago)`.
pub fn script_progress_line(step: &WorkflowRunStep, now: DateTime<Utc>) -> Option<String> {
    let ScriptProgress { text, last_output } = script_progress(step, now)?;
    Some(with_note(text, last_output))
}

/// `UI tests · 43 of 74 (last output 14:03:12)`, with the local time: for a text that is kept or
/// sent on, in which an age would go stale. `None` when there is nothing to show.
pub(crate) fn progress_line_with_clock(
    progress: &StepProgress,
    last_output_at: Option<&str>,
) -> Option<String> {
    let text = progress_text(progress);
    let at = output_time(last_output_at).map(|at| {
        format!(
            "last output {}",
            at.with_timezone(&Local).format("%H:%M:%S")
        )
    });
    (!text.is_empty()).then(|| with_note(text, at))
}

fn output_time(stored: Option<&str>) -> Option<DateTime<Utc>> {
    stored.and_then(WorkflowRun::parse_stored_time)
}

fn with_note(text: String, note: Option<String>) -> String {
    match note {
        Some(note) => format!("{text} ({note})"),
        None => text,
    }
}

/// A script step that runs now, with what it reported.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunningScript {
    pub run_id: String,
    pub step_id: String,
    pub step_name: String,
    pub progress: Option<StepProgress>,
    pub last_output_at: Option<String>,
}

/// Every running script step, of any run.
pub fn running_scripts(conn: &Connection) -> Result<Vec<RunningScript>> {
    query_collect(
        conn,
        "SELECT id, workflow_run_id, step_name, progress, last_output_at \
         FROM workflow_run_steps WHERE status = 'running' AND role = 'script' ORDER BY id",
        [],
        |r| {
            let step_id: String = r.get(0)?;
            let progress: Option<String> = r.get(3)?;
            Ok(RunningScript {
                run_id: r.get(1)?,
                step_name: r.get(2)?,
                progress: parse_step_progress(progress.as_deref(), &step_id),
                last_output_at: r.get(4)?,
                step_id,
            })
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_helpers::{insert_test_wf_run, insert_test_wf_step, setup_db};

    fn progress(doing: &str, done: Option<u64>, total: Option<u64>) -> StepProgress {
        StepProgress {
            doing: doing.into(),
            done,
            total,
        }
    }

    fn now() -> DateTime<Utc> {
        WorkflowRun::parse_stored_time("2026-12-23T12:00:00Z").unwrap()
    }

    /// The step of a run with one step of `role`, which has reported `UI tests`, 43 of 74.
    fn step(role: &str, status: &str) -> WorkflowRunStep {
        let conn = setup_db();
        add_step(&conn, "s", role, status);
        super::super::get_step_by_id(&conn, "s").unwrap().unwrap()
    }

    fn add_step(conn: &Connection, id: &str, role: &str, status: &str) {
        let run = format!("run-{id}");
        insert_test_wf_run(conn, &run, "wf", "running", None);
        let started = "2026-12-23T11:00:00Z";
        insert_test_wf_step(
            conn, id, &run, "verify", role, status, 0, started, None, None,
        );
        conn.execute(
            "UPDATE workflow_run_steps SET last_output_at = '2026-12-23T11:59:48Z', \
             progress = '{\"doing\":\"UI tests\",\"done\":43,\"total\":74}' WHERE id = ?1",
            [id],
        )
        .unwrap();
    }

    #[test]
    fn each_shape_of_progress_has_its_text() {
        for (reported, text) in [
            (
                progress("UI tests", Some(43), Some(74)),
                "UI tests · 43 of 74",
            ),
            (progress("UI tests", Some(43), None), "UI tests · 43 done"),
            (progress("UI tests", None, Some(74)), "UI tests"),
            (progress("UI tests", None, None), "UI tests"),
            (progress("", Some(43), Some(74)), "43 of 74"),
            (progress(" ", None, None), ""),
        ] {
            assert_eq!(progress_text(&reported), text, "{reported:?}");
        }
    }

    #[test]
    fn a_running_script_shows_its_progress_and_its_last_output() {
        let mut s = step("script", "running");
        assert_eq!(
            script_progress_line(&s, now()).as_deref(),
            Some("UI tests · 43 of 74 (last output 12s ago)")
        );
        // A clock that is behind the script's.
        let before = now() - chrono::Duration::minutes(5);
        assert_eq!(
            script_progress_line(&s, before).as_deref(),
            Some("UI tests · 43 of 74 (last output 0s ago)")
        );
        for unknown in [None, Some("soon".to_string())] {
            s.last_output_at = unknown;
            assert_eq!(
                script_progress_line(&s, now()).as_deref(),
                Some("UI tests · 43 of 74")
            );
        }
    }

    #[test]
    fn any_other_step_shows_none() {
        assert_eq!(
            script_progress_line(&step("script", "completed"), now()),
            None
        );
        assert_eq!(script_progress_line(&step("actor", "running"), now()), None);
        // It printed, but reported nothing.
        let mut s = step("script", "running");
        s.progress = None;
        assert_eq!(script_progress_line(&s, now()), None);
        s.progress = Some(progress("", None, None));
        assert_eq!(script_progress_line(&s, now()), None);
    }

    #[test]
    fn a_kept_text_has_the_time_of_the_last_output() {
        let at = "2026-12-23T11:59:48Z";
        let local = WorkflowRun::parse_stored_time(at)
            .unwrap()
            .with_timezone(&Local)
            .format("%H:%M:%S");
        let reported = progress("UI tests", Some(43), Some(74));
        assert_eq!(
            progress_line_with_clock(&reported, Some(at)),
            Some(format!("UI tests · 43 of 74 (last output {local})"))
        );
        assert_eq!(
            progress_line_with_clock(&reported, None).as_deref(),
            Some("UI tests · 43 of 74")
        );
        assert_eq!(
            progress_line_with_clock(&progress("", None, None), Some(at)),
            None
        );
    }

    #[test]
    fn running_scripts_leaves_out_other_steps_and_reads_bad_progress_as_none() {
        let conn = setup_db();
        add_step(&conn, "a", "script", "running");
        add_step(&conn, "b", "script", "running");
        add_step(&conn, "ended", "script", "completed");
        add_step(&conn, "agent", "actor", "running");
        conn.execute(
            "UPDATE workflow_run_steps SET progress = 'not json' WHERE id = 'b'",
            [],
        )
        .unwrap();
        let running = running_scripts(&conn).unwrap();
        let ids: Vec<&str> = running.iter().map(|s| s.step_id.as_str()).collect();
        assert_eq!(ids, ["a", "b"]);
        assert_eq!(
            running[0],
            RunningScript {
                run_id: "run-a".into(),
                step_id: "a".into(),
                step_name: "verify".into(),
                progress: Some(progress("UI tests", Some(43), Some(74))),
                last_output_at: Some("2026-12-23T11:59:48Z".into()),
            }
        );
        assert_eq!(running[1].progress, None);
    }
}
