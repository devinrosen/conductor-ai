//! The queue's pauses as `queue_actions` keeps them (#4700): the one place that knows how a pause
//! row is written and read back.
//!
//! The queue keeps only the pause in force ([`super::pause`]). So that the milestone report can
//! say when the queue was paused, each `queue pause` and `queue resume` (the CLI, MCP and the API)
//! adds a row: a `pause` row has the reason as its note and the end time and the except list as
//! its detail, JSON like `{"until": "<time>", "except": ["<ticket>"]}`. A pause from before #4700 has no row.

use chrono::{DateTime, Utc};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};

use super::actor::{pause_actions_until, record_action, ActionRecord, Caller, QueueActionKind};
use super::pause::{read_pause_at, QueuePause};
use crate::error::Result;
use crate::usage::parse_time;

/// What a `pause` row's detail holds, as JSON: `{"until": "<time>", "except": ["<ticket>"]}`.
/// Each key is left out when it is empty.
#[derive(Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct PauseDetail {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    until: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    except: Vec<String>,
}

/// Record that `by` paused the queue at `now`, with the reason, the end time and the except list
/// of the pause in force then. When no pause can be read it is logged and nothing is recorded.
pub fn record_pause(conn: &Connection, by: impl Into<Caller>, now: DateTime<Utc>) {
    let pause = match read_pause_at(conn, now) {
        Ok(Some(pause)) => pause,
        Ok(None) => {
            tracing::warn!("queue: recording a pause, but no pause is in force");
            return;
        }
        Err(e) => {
            tracing::warn!("queue: recording a pause, reading it: {e}");
            return;
        }
    };
    let record = ActionRecord {
        detail: pause_detail(&pause),
        ..ActionRecord::default()
    };
    record_action(
        conn,
        by,
        QueueActionKind::Pause,
        record.with_note(pause.reason.as_deref()),
        now,
    );
}

/// Record that `by` ended the queue's pause at `now`.
pub fn record_resume(conn: &Connection, by: impl Into<Caller>, now: DateTime<Utc>) {
    record_action(
        conn,
        by,
        QueueActionKind::Resume,
        ActionRecord::default(),
        now,
    );
}

/// The detail of a pause row: its end time and the tickets it leaves out, `None` for a plain
/// pause with no end. [`parse_detail`] reads it back.
fn pause_detail(pause: &QueuePause) -> Option<String> {
    let detail = PauseDetail {
        until: pause.until.clone(),
        except: pause.except.clone(),
    };
    if detail == PauseDetail::default() {
        return None;
    }
    match serde_json::to_string(&detail) {
        Ok(json) => Some(json),
        Err(e) => {
            tracing::warn!("queue: a pause row's detail can't be written: {e}");
            None
        }
    }
}

/// The end time and the except list in a pause row's `detail`, as [`pause_detail`] writes them.
/// A detail or an end time that can't be read is logged and left out.
fn parse_detail(detail: Option<&str>) -> (Option<DateTime<Utc>>, Vec<String>) {
    let Some(text) = detail else {
        return (None, Vec::new());
    };
    let parsed: PauseDetail = match serde_json::from_str(text) {
        Ok(parsed) => parsed,
        Err(e) => {
            tracing::warn!(
                detail = text,
                "queue: a pause row's detail can't be read: {e}"
            );
            return (None, Vec::new());
        }
    };
    let until = parsed.until.as_deref().and_then(|time| {
        let until = parse_time(time);
        if until.is_none() {
            tracing::warn!(time, "queue: a pause row's end time that can't be read");
        }
        until
    });
    (until, parsed.except)
}

/// A time the queue was paused, from the `pause` and `resume` rows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PauseSpan {
    pub(crate) from: DateTime<Utc>,
    /// When it ended: by itself (`--for`), by a resume or by the next pause. `None` while it is
    /// in force.
    pub(crate) to: Option<DateTime<Utc>>,
    /// Why, as the person who paused said; `None` without a reason.
    pub(crate) reason: Option<String>,
    /// The tickets it left out (`--except`).
    pub(crate) except: Vec<String>,
}

/// The times the queue was paused, from the rows up to `until`, oldest first. A pause ends at its
/// own end time, at the next pause (which begins a span of its own) or at a resume, whichever
/// comes first. A resume with no pause before it is left out.
pub(crate) fn pause_spans(conn: &Connection, until: DateTime<Utc>) -> Result<Vec<PauseSpan>> {
    let mut spans = Vec::new();
    let mut open: Option<PauseSpan> = None;
    for row in pause_actions_until(conn, until)? {
        let Some(at) = parse_time(&row.at) else {
            tracing::warn!(
                id = row.id,
                at = row.at,
                "queue: a pause row's time can't be read"
            );
            continue;
        };
        if let Some(mut span) = open.take() {
            span.to = Some(span.to.map_or(at, |end| end.min(at)));
            spans.push(span);
        }
        if row.kind == QueueActionKind::Pause {
            let (to, except) = parse_detail(row.detail.as_deref());
            open = Some(PauseSpan {
                from: at,
                to,
                reason: row.note,
                except,
            });
        }
    }
    spans.extend(open);
    Ok(spans)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::queue::{actions_between, pause_queue, resume_queue, Actor, PauseRequest};
    use crate::test_helpers::create_test_conn;
    use chrono::Duration;

    fn t(min: i64) -> DateTime<Utc> {
        "2026-12-30T10:00:00Z".parse::<DateTime<Utc>>().unwrap() + Duration::minutes(min)
    }

    /// Pause with `request` at minute `min` and record it.
    fn pause(conn: &Connection, request: PauseRequest, min: i64) {
        pause_queue(conn, &request, t(min)).unwrap();
        record_pause(conn, Caller::person(), t(min));
    }

    fn resume(conn: &Connection, min: i64) {
        resume_queue(conn, t(min)).unwrap();
        record_resume(conn, Caller::person(), t(min));
    }

    fn reason(text: &str) -> PauseRequest {
        PauseRequest {
            reason: Some(text.into()),
            ..Default::default()
        }
    }

    #[test]
    fn a_pause_row_has_the_reason_the_end_and_the_except_list() {
        let conn = create_test_conn();
        pause(&conn, reason("release"), 0);
        pause(
            &conn,
            PauseRequest {
                for_: Some("30m".into()),
                except: vec!["12".into(), "alpha#3".into()],
                ..Default::default()
            },
            10,
        );
        pause(&conn, PauseRequest::default(), 50);
        resume(&conn, 60);

        let rows = actions_between(&conn, t(0), t(60), None).unwrap();
        let seen: Vec<_> = rows
            .iter()
            .map(|r| (r.kind, r.actor, r.note.as_deref(), r.detail.clone()))
            .collect();
        let until = t(40).to_rfc3339();
        assert_eq!(
            seen,
            [
                (QueueActionKind::Pause, Actor::Person, Some("release"), None),
                (
                    QueueActionKind::Pause,
                    Actor::Person,
                    None,
                    Some(format!(
                        r#"{{"until":"{until}","except":["12","alpha#3"]}}"#
                    ))
                ),
                (QueueActionKind::Pause, Actor::Person, None, None),
                (QueueActionKind::Resume, Actor::Person, None, None),
            ]
        );
        assert!(rows.iter().all(|r| r.repo_id.is_none()));
    }

    #[test]
    fn with_no_pause_in_force_nothing_is_recorded() {
        let conn = create_test_conn();
        record_pause(&conn, Caller::person(), t(0));
        assert!(actions_between(&conn, t(0), t(1), None).unwrap().is_empty());
    }

    #[test]
    fn the_detail_reads_back() {
        let pause = QueuePause {
            reason: None,
            since: t(0).to_rfc3339(),
            until: Some(t(30).to_rfc3339()),
            until_conductor: None,
            let_merges_finish: false,
            except: vec!["7".into()],
            paused_runs: Vec::new(),
        };
        let detail = pause_detail(&pause);
        assert_eq!(
            parse_detail(detail.as_deref()),
            (Some(t(30)), vec!["7".into()])
        );
        assert_eq!(parse_detail(None), (None, Vec::new()));
        assert_eq!(parse_detail(Some("nonsense")), (None, Vec::new()));
    }

    #[test]
    fn a_spec_with_spaces_or_separators_reads_back_whole() {
        let pause = QueuePause {
            reason: None,
            since: t(0).to_rfc3339(),
            until: None,
            until_conductor: None,
            let_merges_finish: false,
            except: vec!["a b".into(), "x; except y".into()],
            paused_runs: Vec::new(),
        };
        let detail = pause_detail(&pause);
        assert_eq!(
            parse_detail(detail.as_deref()),
            (None, vec!["a b".into(), "x; except y".into()])
        );
    }

    #[test]
    fn the_rows_fold_into_the_times_the_queue_was_paused() {
        let conn = create_test_conn();
        // A resume with no pause before it.
        record_resume(&conn, Caller::person(), t(-5));
        pause(&conn, reason("one"), 0);
        resume(&conn, 10);
        pause(&conn, reason("two"), 20);
        // A second pause ends the first there.
        pause(&conn, reason("three"), 30);
        resume(&conn, 40);
        // A pause for a while ends by itself, before the next row.
        pause(
            &conn,
            PauseRequest {
                for_: Some("10m".into()),
                ..Default::default()
            },
            50,
        );
        pause(&conn, reason("still"), 90);

        let spans = pause_spans(&conn, t(100)).unwrap();
        let seen: Vec<_> = spans
            .iter()
            .map(|s| (s.from, s.to, s.reason.as_deref()))
            .collect();
        assert_eq!(
            seen,
            [
                (t(0), Some(t(10)), Some("one")),
                (t(20), Some(t(30)), Some("two")),
                (t(30), Some(t(40)), Some("three")),
                (t(50), Some(t(60)), None),
                (t(90), None, Some("still")),
            ]
        );
        // Only the rows up to the time asked for.
        assert_eq!(pause_spans(&conn, t(25)).unwrap().len(), 2);
        assert_eq!(pause_spans(&conn, t(25)).unwrap()[1].to, None);
    }
}
