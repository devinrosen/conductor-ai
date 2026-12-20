//! The queue pause (#4040): hold the queue without stopping its runner.
//!
//! `conductor queue pause` stores runkon's pause: its reason, since when, until when (`--for`)
//! and whether approved items still merge (`--let-merges-finish`). While it is in force the
//! runner keeps watching its runs, recording the ones that end, resuming dead ones, giving
//! answered runs a place and running the base checks after a merge, but starts no ticket run and
//! no ticket check, and no merge unless `let_merges_finish` is set. `conductor queue resume`
//! deletes it.
//!
//! The pause is kept apart from the runner's own record, so it holds with no runner running and
//! survives `queue stop` + `queue run`. One with an `until` that has passed reads as no pause, so
//! `--for` ends it by itself.

use chrono::{DateTime, Duration, SubsecRound as _, Utc};
use runkon_queue::{Pause, PauseAllow, RunnerStore as _};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};

use super::store::Stores;
use crate::error::{ConductorError, Result};
use crate::usage::parse_time;

/// The longest reason a pause may have.
pub const PAUSE_REASON_MAX_CHARS: usize = 200;

/// The longest `--for` a pause, or a pool size set live, may have: 30 days.
pub const PAUSE_MAX_SECS: i64 = 30 * 24 * 3600;

/// The reason runkon stores for a pause without one, which it requires.
const NO_REASON: &str = "paused by `conductor queue pause`";

/// A pause in force: `conductor queue pause`, `conductor_queue_pause` or `POST /api/queue/pause`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct QueuePause {
    /// Why the queue is paused, as the person who paused it said.
    pub reason: Option<String>,
    /// When it was paused (RFC 3339).
    pub since: String,
    /// When the pause ends by itself (RFC 3339), set by `--for`; `null` until `queue resume`.
    pub until: Option<String>,
    /// Approved items still merge while paused, so the queue drains. Without it they wait too.
    pub let_merges_finish: bool,
}

impl QueuePause {
    /// Whether this pause keeps an approved item's merge from starting.
    pub fn holds_merges(&self) -> bool {
        !self.let_merges_finish
    }

    /// This pause as runkon stores it.
    pub(super) fn to_runkon(&self) -> Result<Pause> {
        let time = |text: &str| {
            parse_time(text).ok_or_else(|| {
                ConductorError::InvalidInput(format!("the pause has an unreadable time: {text:?}"))
            })
        };
        let pause = Pause::new(
            self.reason.as_deref().unwrap_or(NO_REASON),
            time(&self.since)?,
        )
        .allowing(if self.let_merges_finish {
            PauseAllow::StartedRunsAndFinishPhases
        } else {
            PauseAllow::StartedRuns
        });
        Ok(match &self.until {
            Some(until) => pause.until(time(until)?),
            None => pause,
        })
    }

    fn from_runkon(pause: &Pause) -> Self {
        QueuePause {
            reason: Some(pause.reason.clone()).filter(|r| r != NO_REASON),
            since: pause.since.to_rfc3339(),
            until: pause.until.map(|u| u.to_rfc3339()),
            let_merges_finish: matches!(
                pause.allow,
                PauseAllow::FinishPhases | PauseAllow::StartedRunsAndFinishPhases
            ),
        }
    }
}

/// What a pause asks for.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PauseRequest {
    pub reason: Option<String>,
    /// How long the pause lasts, as `--for` gives it: `30m`, `2h`, `1d`, or seconds.
    pub for_: Option<String>,
    pub let_merges_finish: bool,
}

/// Why [`parse_length`] refuses a length. [`LengthError::in_words`] words it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum LengthError {
    Unreadable,
    /// Zero or less.
    NotPositive,
    /// Over [`PAUSE_MAX_SECS`].
    TooLong,
}

impl LengthError {
    /// The refusal of the length `given`. `length` names what it is the length of, `limited` what
    /// has at most that long, and `without` what leaving `--for` out does.
    pub(super) fn in_words(
        self,
        given: &str,
        length: &str,
        limited: &str,
        without: &str,
    ) -> ConductorError {
        ConductorError::InvalidInput(match self {
            Self::Unreadable => {
                format!("can't read {length} {given:?}; give it like 30m, 2h or 1d")
            }
            Self::NotPositive => format!("{length} must be more than zero"),
            Self::TooLong => {
                format!("{limited} lasts at most 30 days; leave out --for to {without}")
            }
        })
    }
}

/// A `--for` (`30m`, `2h`, `1d`, `90s` or plain seconds) in seconds. Refused when it can't be
/// read, is zero or is longer than [`PAUSE_MAX_SECS`].
pub(super) fn parse_length(s: &str) -> std::result::Result<i64, LengthError> {
    let trimmed = s.trim();
    let secs = match trimmed.strip_suffix('d') {
        Some(days) => days
            .parse::<i64>()
            .ok()
            .and_then(|d| d.checked_mul(24 * 3600)),
        None => crate::workflow::helpers::parse_gate_timeout_secs(trimmed),
    };
    match secs {
        None => Err(LengthError::Unreadable),
        Some(secs) if secs <= 0 => Err(LengthError::NotPositive),
        Some(secs) if secs > PAUSE_MAX_SECS => Err(LengthError::TooLong),
        Some(secs) => Ok(secs),
    }
}

/// [`parse_length`] of a pause.
pub fn parse_pause_for(s: &str) -> Result<i64> {
    parse_length(s).map_err(|e| {
        e.in_words(
            s,
            "the pause length",
            "a pause",
            "pause until `conductor queue resume`",
        )
    })
}

/// The pause in force at `now`: `None` when there is none or its `until` has passed.
pub fn read_pause_at(conn: &Connection, now: DateTime<Utc>) -> Result<Option<QueuePause>> {
    let stored = Stores::on(conn)?.queue.pause()?;
    Ok(stored
        .filter(|p| p.is_active(now))
        .map(|p| QueuePause::from_runkon(&p)))
}

/// The pause in force now.
pub fn read_pause(conn: &Connection) -> Result<Option<QueuePause>> {
    read_pause_at(conn, Utc::now())
}

/// Pause the queue at `now`, replacing any pause already in force (its reason, length and
/// merge setting; `since` starts again). Returns the stored pause.
pub fn pause_queue(
    conn: &Connection,
    request: &PauseRequest,
    now: DateTime<Utc>,
) -> Result<QueuePause> {
    let reason = request
        .reason
        .as_deref()
        .map(str::trim)
        .filter(|r| !r.is_empty())
        .map(str::to_string);
    if reason
        .as_deref()
        .is_some_and(|r| r.chars().count() > PAUSE_REASON_MAX_CHARS)
    {
        return Err(ConductorError::InvalidInput(format!(
            "the reason is longer than {PAUSE_REASON_MAX_CHARS} characters"
        )));
    }
    // The stored precision, so that the answer is what a later read gives.
    let now = now.trunc_subsecs(6);
    let until = match request.for_.as_deref() {
        Some(s) => Some((now + Duration::seconds(parse_pause_for(s)?)).to_rfc3339()),
        None => None,
    };
    let pause = QueuePause {
        reason,
        since: now.to_rfc3339(),
        until,
        let_merges_finish: request.let_merges_finish,
    };
    Stores::on(conn)?
        .queue
        .set_paused(Some(pause.to_runkon()?), now)?;
    Ok(pause)
}

/// End the pause. Returns the pause that was in force at `now`, `None` when there was none (an
/// expired one is deleted too).
pub fn resume_queue(conn: &Connection, now: DateTime<Utc>) -> Result<Option<QueuePause>> {
    let in_force = read_pause_at(conn, now)?;
    Stores::on(conn)?.queue.set_paused(None, now)?;
    Ok(in_force)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_helpers::create_test_conn;

    fn at(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }

    fn schema_version(conn: &Connection) -> String {
        conn.query_row(
            "SELECT value FROM _conductor_meta WHERE key = 'schema_version'",
            [],
            |r| r.get(0),
        )
        .unwrap()
    }

    #[test]
    fn a_pause_round_trips_and_resume_removes_it() {
        let conn = create_test_conn();
        let now = at("2026-12-17T10:00:00Z");
        let version = schema_version(&conn);
        assert_eq!(read_pause_at(&conn, now).unwrap(), None);

        let pause = pause_queue(
            &conn,
            &PauseRequest {
                reason: Some("  cutting 0.34.2 ".into()),
                for_: Some("2h".into()),
                let_merges_finish: true,
            },
            now,
        )
        .unwrap();
        assert_eq!(pause.reason.as_deref(), Some("cutting 0.34.2"));
        assert_eq!(pause.since, now.to_rfc3339());
        assert_eq!(
            pause.until.as_deref(),
            Some(at("2026-12-17T12:00:00Z").to_rfc3339().as_str())
        );
        assert!(!pause.holds_merges());
        assert_eq!(read_pause_at(&conn, now).unwrap(), Some(pause.clone()));
        assert_eq!(
            schema_version(&conn),
            version,
            "never touches schema_version"
        );

        assert_eq!(resume_queue(&conn, now).unwrap(), Some(pause));
        assert_eq!(read_pause_at(&conn, now).unwrap(), None);
        assert_eq!(resume_queue(&conn, now).unwrap(), None, "nothing to resume");
        assert_eq!(schema_version(&conn), version);
    }

    #[test]
    fn pausing_again_replaces_the_pause() {
        let conn = create_test_conn();
        let first = at("2026-12-17T10:00:00Z");
        pause_queue(
            &conn,
            &PauseRequest {
                reason: Some("one".into()),
                for_: Some("30m".into()),
                let_merges_finish: true,
            },
            first,
        )
        .unwrap();
        let later = at("2026-12-17T10:10:00Z");
        let second = pause_queue(&conn, &PauseRequest::default(), later).unwrap();
        assert_eq!(
            second,
            QueuePause {
                reason: None,
                since: later.to_rfc3339(),
                until: None,
                let_merges_finish: false,
            }
        );
        assert!(second.holds_merges());
        assert_eq!(read_pause_at(&conn, later).unwrap(), Some(second));
    }

    #[test]
    fn a_pause_for_a_while_ends_by_itself() {
        let conn = create_test_conn();
        let now = at("2026-12-17T10:00:00Z");
        pause_queue(
            &conn,
            &PauseRequest {
                for_: Some("30m".into()),
                ..Default::default()
            },
            now,
        )
        .unwrap();
        let before = at("2026-12-17T10:29:59Z");
        let after = at("2026-12-17T10:30:00Z");
        assert!(read_pause_at(&conn, before).unwrap().is_some());
        assert_eq!(read_pause_at(&conn, after).unwrap(), None);
        assert_eq!(resume_queue(&conn, after).unwrap(), None, "already over");
    }

    #[test]
    fn bad_pauses_are_refused() {
        let conn = create_test_conn();
        let now = at("2026-12-17T10:00:00Z");
        for for_ in ["0m", "soon", "", "31d", "-1h"] {
            let r = pause_queue(
                &conn,
                &PauseRequest {
                    for_: Some(for_.into()),
                    ..Default::default()
                },
                now,
            );
            assert!(
                matches!(r, Err(ConductorError::InvalidInput(_))),
                "{for_:?}: {r:?}"
            );
        }
        let long = "x".repeat(PAUSE_REASON_MAX_CHARS + 1);
        assert!(matches!(
            pause_queue(
                &conn,
                &PauseRequest {
                    reason: Some(long),
                    ..Default::default()
                },
                now
            ),
            Err(ConductorError::InvalidInput(_))
        ));
        assert_eq!(read_pause_at(&conn, now).unwrap(), None, "nothing stored");
    }

    #[test]
    fn a_refused_pause_length_says_why() {
        for (length, words) in [
            ("soon", "can't read the pause length \"soon\""),
            ("0m", "the pause length must be more than zero"),
            (
                "31d",
                "a pause lasts at most 30 days; leave out --for to pause until",
            ),
        ] {
            let message = parse_pause_for(length).unwrap_err().to_string();
            assert!(message.contains(words), "{words:?} in {message}");
        }
    }

    #[test]
    fn pause_lengths_parse() {
        assert_eq!(parse_pause_for("30m").unwrap(), 1800);
        assert_eq!(parse_pause_for("2h").unwrap(), 7200);
        assert_eq!(parse_pause_for("1d").unwrap(), 86400);
        assert_eq!(parse_pause_for("90s").unwrap(), 90);
        assert_eq!(parse_pause_for("600").unwrap(), 600);
    }
}
