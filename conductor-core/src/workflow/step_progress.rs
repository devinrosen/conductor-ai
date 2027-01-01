//! What a running script step says it is doing (#4123).
//!
//! A script reports it with a line such as
//! `<<<PROGRESS>>> {"doing": "UI tests", "done": 43, "total": 74}`. runkon writes the latest one to
//! the step's `progress`, and the time of the script's last output to `last_output_at`. Every
//! surface words them here, so that they agree. They are for display only: no workflow condition
//! reads them. The one rule that does look at them is the `stalled` of a script
//! ([`super::step_delay`]).
//!
//! What a script says it waits for (`script_wait`, #4616) is worded here too:
//! [`script_wait_text`].
//!
//! What a running agent step is doing comes from its log instead: `running_step_progress`.

use chrono::{DateTime, Local, Utc};
use runkon_flow::constants::STEP_ROLE_SCRIPT;
use runkon_flow::types::{ScriptWait, StepProgress};

use super::step_log::fmt_ms;
use super::{WorkflowRun, WorkflowRunStep, WorkflowStepStatus};

/// The longest text a script's `doing` may have; more is cut and ends in `…`.
const MAX_DOING_CHARS: usize = 60;

/// What a script says it does, fit to show: control characters (escape sequences, line breaks)
/// become spaces, and white space runs collapse, so that a script can't redraw a terminal or fake
/// a line (#4123). Longer than [`MAX_DOING_CHARS`] is cut.
fn clean_doing(doing: &str) -> String {
    let flat = flatten(doing);
    if flat.chars().count() > MAX_DOING_CHARS {
        let cut: String = flat.chars().take(MAX_DOING_CHARS - 1).collect();
        format!("{}…", cut.trim_end())
    } else {
        flat
    }
}

/// `text` with its control characters as spaces and its white space runs collapsed.
fn flatten(text: &str) -> String {
    let flat: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    flat.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// What a script says it waits for, fit to show, by the rule of [`clean_doing`] but not cut:
/// runkon keeps at most 200 characters of it, and a person needs all of it (#4616).
pub fn script_wait_message(message: &str) -> String {
    flatten(message)
}

/// What a script waits for, in words: `waits for you: Allow access in the dialog on this Mac`,
/// `waits quietly for CI checks until 18:22` (the local time) or `waits quietly for CI checks`
/// without an `until`. A kind this build doesn't know gives `waits: <message>`.
pub fn script_wait_text(wait: &ScriptWait) -> String {
    let message = script_wait_message(wait.message());
    match wait {
        ScriptWait::Person { .. } => format!("waits for you: {message}"),
        ScriptWait::Quiet {
            until: Some(until), ..
        } => format!(
            "waits quietly for {message} until {}",
            until.with_timezone(&Local).format("%H:%M")
        ),
        ScriptWait::Quiet { until: None, .. } => format!("waits quietly for {message}"),
        _ => format!("waits: {message}"),
    }
}

/// [`script_wait_text`] of `step`, when it is a running script that says it waits.
pub fn step_script_wait_text(step: &WorkflowRunStep) -> Option<String> {
    if step.status != WorkflowStepStatus::Running || step.role != STEP_ROLE_SCRIPT {
        return None;
    }
    step.script_wait.as_ref().map(script_wait_text)
}

/// `UI tests · 43 of 74`; `UI tests · 43 done` without a total, and `UI tests` without a count.
/// Empty when the script reported neither a text nor a count. The text is cleaned by
/// [`clean_doing`].
pub fn progress_text(progress: &StepProgress) -> String {
    let count = match (progress.done, progress.total) {
        (Some(done), Some(total)) => format!("{done} of {total}"),
        (Some(done), None) => format!("{done} done"),
        (None, _) => String::new(),
    };
    let doing = clean_doing(&progress.doing);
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

#[cfg(test)]
mod tests {
    use super::super::step_delay::running_scripts;
    use super::*;
    use crate::test_helpers::{insert_test_wf_run, insert_test_wf_step, setup_db};
    use rusqlite::Connection;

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
    fn each_kind_of_script_wait_has_its_text() {
        let since = now();
        let person = ScriptWait::Person {
            message: "Allow access\nin the dialog on this Mac".into(),
            since_at: since,
        };
        assert_eq!(
            script_wait_text(&person),
            "waits for you: Allow access in the dialog on this Mac"
        );
        let until = since + chrono::Duration::minutes(20);
        let quiet = |until| ScriptWait::Quiet {
            message: "CI checks".into(),
            since_at: since,
            until,
        };
        let local = until.with_timezone(&Local).format("%H:%M").to_string();
        assert_eq!(
            script_wait_text(&quiet(Some(until))),
            format!("waits quietly for CI checks until {local}")
        );
        assert_eq!(
            script_wait_text(&quiet(None)),
            "waits quietly for CI checks"
        );
        // Not cut, as a progress text is.
        let long = "x".repeat(200);
        assert_eq!(script_wait_message(&long), long);
    }

    #[test]
    fn only_a_running_script_shows_its_wait() {
        let conn = setup_db();
        add_step(&conn, "s", "script", "running");
        add_step(&conn, "ended", "script", "completed");
        conn.execute(
            "UPDATE workflow_run_steps SET script_wait = '{\"kind\":\"person\",\"message\":\
             \"Allow access in the dialog on this Mac\",\"since_at\":\"2026-12-31T18:02:11Z\"}'",
            [],
        )
        .unwrap();
        let get = |id| super::super::get_step_by_id(&conn, id).unwrap().unwrap();
        assert_eq!(
            step_script_wait_text(&get("s")).as_deref(),
            Some("waits for you: Allow access in the dialog on this Mac")
        );
        assert_eq!(step_script_wait_text(&get("ended")), None);
        assert_eq!(step_script_wait_text(&step("script", "running")), None);
    }

    #[test]
    fn control_characters_and_long_text_are_cleaned() {
        assert_eq!(
            progress_text(&progress("a\x1b[2Jb\nfake  approved\r", Some(1), Some(2))),
            "a [2Jb fake approved · 1 of 2"
        );
        let long = progress_text(&progress(&"x".repeat(200), None, None));
        assert_eq!(long.chars().count(), MAX_DOING_CHARS);
        assert!(long.ends_with('…'));
        assert!(!progress_text(&progress("\x1b\n", None, None)).contains(char::is_control));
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
        let ids: Vec<&str> = running.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids, ["a", "b"]);
        assert_eq!(running[0].run_id, "run-a");
        assert_eq!(running[0].name, "verify");
        assert_eq!(
            running[0].progress,
            Some(progress("UI tests", Some(43), Some(74)))
        );
        assert_eq!(
            running[0].last_output_at.as_deref(),
            Some("2026-12-23T11:59:48Z")
        );
        assert_eq!(running[1].progress, None);
    }
}
