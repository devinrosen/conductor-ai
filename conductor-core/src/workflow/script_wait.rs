//! The running script steps that say they wait for a person (#4616).
//!
//! runkon stores what a script says it waits for on its running step row (`script_wait`) and
//! clears it when the step ends. A wait of the kind `person` is a request to a person: the queue
//! item's ([`crate::queue::person_request`]) or, outside the queue, the run's
//! ([`crate::waits::ScriptWaitSource`]). This module reads those waits; the JSON rule is
//! runkon's ([`ScriptWait::from_json`]).

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use rusqlite::Connection;

use super::step_delay::{running_scripts, running_steps_in_trees, RunningStep};
use super::ScriptWait;
use crate::error::Result;

/// A running script step that waits for a person. `queue wait` gives it as an item's
/// `script_wait`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct PersonScriptWait {
    pub step_id: String,
    /// The run that has the step.
    pub run_id: String,
    pub step_name: String,
    /// What the person has to do, as the script said it.
    pub message: String,
    /// When the wait started. The same wait sent again keeps it, so it tells one wait from the
    /// next.
    #[serde(serialize_with = "in_seconds")]
    pub since_at: DateTime<Utc>,
}

impl PersonScriptWait {
    /// The wait of `step`, when it is a running script that waits for a person.
    pub(crate) fn of_step(step: &RunningStep) -> Option<Self> {
        if step.role != "script" {
            return None;
        }
        match step.script_wait.as_ref()? {
            ScriptWait::Person { message, since_at } => Some(Self {
                step_id: step.id.clone(),
                run_id: step.run_id.clone(),
                step_name: step.name.clone(),
                message: message.clone(),
                since_at: *since_at,
            }),
            _ => None,
        }
    }

    /// `since_at` as the requests write a time, RFC 3339 in whole seconds.
    pub fn since(&self) -> String {
        whole_seconds(&self.since_at)
    }
}

/// A time as the requests write one, RFC 3339 in whole seconds.
fn in_seconds<S: serde::Serializer>(
    at: &DateTime<Utc>,
    s: S,
) -> std::result::Result<S::Ok, S::Error> {
    s.serialize_str(&whole_seconds(at))
}

/// `at` as RFC 3339 in whole seconds.
fn whole_seconds(at: &DateTime<Utc>) -> String {
    at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

/// Orders `waits`, the oldest first.
fn sort_oldest_first(waits: &mut [PersonScriptWait]) {
    waits.sort_by(|a, b| (a.since_at, &a.step_id).cmp(&(b.since_at, &b.step_id)));
}

/// The person waits of the running steps `steps_by_root`, as [`running_steps_in_trees`] reads
/// them: root → its waits, the oldest first. A root without one isn't in the map.
pub(crate) fn person_script_waits_of(
    steps_by_root: &HashMap<String, Vec<RunningStep>>,
) -> HashMap<String, Vec<PersonScriptWait>> {
    steps_by_root
        .iter()
        .filter_map(|(root, steps)| {
            let mut waits: Vec<PersonScriptWait> =
                steps.iter().filter_map(PersonScriptWait::of_step).collect();
            sort_oldest_first(&mut waits);
            (!waits.is_empty()).then(|| (root.clone(), waits))
        })
        .collect()
}

/// The person waits of the running script steps in the trees of `roots`, in one query however
/// many there are: root → its waits, the oldest first. A step of a run that isn't running isn't
/// read. A root without one isn't in the map.
pub(crate) fn person_script_waits_in_trees(
    conn: &Connection,
    roots: &[&str],
) -> Result<HashMap<String, Vec<PersonScriptWait>>> {
    Ok(person_script_waits_of(&running_steps_in_trees(
        conn, roots,
    )?))
}

/// The oldest person wait in the tree of `root`, if any.
pub(crate) fn oldest_person_script_wait(
    conn: &Connection,
    root: &str,
) -> Result<Option<PersonScriptWait>> {
    Ok(person_script_waits_in_trees(conn, &[root])?
        .remove(root)
        .and_then(|waits| waits.into_iter().next()))
}

/// The person waits of every running script step, of any run, the oldest first: one query, and
/// nothing else is read when none waits. The callers keep those of running runs.
pub(crate) fn person_script_waits(conn: &Connection) -> Result<Vec<PersonScriptWait>> {
    let mut waits: Vec<PersonScriptWait> = running_scripts(conn)?
        .iter()
        .filter_map(PersonScriptWait::of_step)
        .collect();
    sort_oldest_first(&mut waits);
    Ok(waits)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_helpers::{
        create_test_conn_fk_off, insert_test_wf_run, insert_test_wf_step, place_test_wf_run,
    };

    const PERSON: &str = r#"{"kind":"person","message":"Allow access in the dialog on this Mac","since_at":"2026-12-31T18:02:11Z"}"#;
    const QUIET: &str =
        r#"{"kind":"quiet","message":"CI checks","since_at":"2026-12-31T18:02:11Z","until":null}"#;

    fn script(conn: &Connection, id: &str, run: &str, wait: Option<&str>) {
        let started = "2026-12-31T18:00:00Z";
        insert_test_wf_step(
            conn, id, run, id, "script", "running", 0, started, None, None,
        );
        conn.execute(
            "UPDATE workflow_run_steps SET script_wait = ?2 WHERE id = ?1",
            rusqlite::params![id, wait],
        )
        .unwrap();
    }

    #[test]
    fn only_a_running_script_that_waits_for_a_person_is_read() {
        let conn = create_test_conn_fk_off();
        insert_test_wf_run(&conn, "root", "ticket-to-pr", "running", None);
        insert_test_wf_run(&conn, "child", "verify", "running", None);
        place_test_wf_run(&conn, "child", Some("root"), "w1");
        script(&conn, "s1", "child", Some(PERSON));
        script(&conn, "s2", "root", Some(QUIET));
        script(&conn, "s3", "root", None);

        let waits = person_script_waits_in_trees(&conn, &["root"]).unwrap();
        let root = &waits["root"];
        assert_eq!(root.len(), 1, "{root:?}");
        assert_eq!(
            (root[0].step_id.as_str(), root[0].run_id.as_str()),
            ("s1", "child")
        );
        assert_eq!(root[0].message, "Allow access in the dialog on this Mac");
        assert_eq!(root[0].since(), "2026-12-31T18:02:11Z");
        assert_eq!(person_script_waits(&conn).unwrap(), root.clone());

        // Cleared, or the step ended: gone.
        conn.execute(
            "UPDATE workflow_run_steps SET script_wait = NULL WHERE id = 's1'",
            [],
        )
        .unwrap();
        assert!(person_script_waits_in_trees(&conn, &["root"])
            .unwrap()
            .is_empty());
        assert!(person_script_waits(&conn).unwrap().is_empty());
    }
}
