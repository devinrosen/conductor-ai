//! The queue pause (#4040): hold the queue without stopping its runner.
//!
//! `conductor queue pause` stores one JSON value under [`PAUSE_KEY`] in `_conductor_meta`
//! (no migration): its reason, since when, until when (`--for`) and whether approved items
//! still merge (`--let-merges-finish`). While it is in force the runner keeps watching its runs,
//! recording the ones that end, recovering dead engines, giving answered runs a slot and running
//! the base checks after a merge, but starts no ticket run and no ticket check, and no merge
//! unless `let_merges_finish` is set. `conductor queue resume` deletes it.
//!
//! The value is kept apart from the `queue_runner` row, so it holds with no runner running and
//! survives `queue stop` + `queue run`. A pause with an `until` that has passed reads as no
//! pause, so `--for` ends it by itself; the runner also deletes it then ([`clear_expired`]).
//! A value that can't be read holds the queue: someone meant to hold it.

use chrono::{DateTime, Duration, Utc};
use rusqlite::{named_params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use crate::error::{ConductorError, Result};
use crate::usage::parse_time;

/// The `_conductor_meta` key the pause is stored under.
pub const PAUSE_KEY: &str = "queue_pause";

/// The longest reason a pause may have.
pub const PAUSE_REASON_MAX_CHARS: usize = 200;

/// The longest `--for` a pause may have: 30 days.
pub const PAUSE_MAX_SECS: i64 = 30 * 24 * 3600;

/// The `since` of a stored pause that can't be read.
const UNREADABLE_SINCE: &str = "1970-01-01T00:00:00+00:00";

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

    /// Whether the pause has ended by itself at `now`.
    fn expired_at(&self, now: DateTime<Utc>) -> bool {
        self.until
            .as_deref()
            .and_then(parse_time)
            .is_some_and(|until| until <= now)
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

/// `s` (`30m`, `2h`, `1d`, `90s` or plain seconds) in seconds. Refused when it can't be read, is
/// zero or is longer than [`PAUSE_MAX_SECS`].
pub fn parse_pause_for(s: &str) -> Result<i64> {
    let trimmed = s.trim();
    let secs = match trimmed.strip_suffix('d') {
        Some(days) => days
            .parse::<i64>()
            .ok()
            .and_then(|d| d.checked_mul(24 * 3600)),
        None => crate::workflow::helpers::parse_gate_timeout_secs(trimmed),
    };
    let Some(secs) = secs else {
        return Err(ConductorError::InvalidInput(format!(
            "can't read the pause length {s:?}; give it like 30m, 2h or 1d"
        )));
    };
    if secs <= 0 {
        return Err(ConductorError::InvalidInput(
            "a pause length must be more than zero".to_string(),
        ));
    }
    if secs > PAUSE_MAX_SECS {
        return Err(ConductorError::InvalidInput(
            "a pause lasts at most 30 days; leave out --for to pause until `conductor queue \
             resume`"
                .to_string(),
        ));
    }
    Ok(secs)
}

/// The stored value, read as is: `None` when absent. A value that can't be parsed reads as a
/// pause with no length and a reason that says so.
fn read_stored(conn: &Connection) -> Result<Option<QueuePause>> {
    let raw: Option<String> = conn
        .query_row(
            "SELECT value FROM _conductor_meta WHERE key = :key",
            named_params! { ":key": PAUSE_KEY },
            |r| r.get(0),
        )
        .optional()?;
    let Some(raw) = raw else { return Ok(None) };
    match serde_json::from_str::<QueuePause>(&raw) {
        Ok(p) => Ok(Some(p)),
        Err(e) => {
            tracing::warn!("queue: the stored queue pause can't be read ({e}); holding the queue");
            Ok(Some(QueuePause {
                reason: Some(
                    "the stored pause can't be read; `conductor queue resume` clears it"
                        .to_string(),
                ),
                since: UNREADABLE_SINCE.to_string(),
                until: None,
                let_merges_finish: false,
            }))
        }
    }
}

/// The pause in force at `now`: `None` when there is none or its `until` has passed.
pub fn read_pause_at(conn: &Connection, now: DateTime<Utc>) -> Result<Option<QueuePause>> {
    Ok(read_stored(conn)?.filter(|p| !p.expired_at(now)))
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
    let value = serde_json::to_string(&pause)
        .map_err(|e| ConductorError::InvalidInput(format!("storing the pause: {e}")))?;
    conn.execute(
        "INSERT OR REPLACE INTO _conductor_meta (key, value) VALUES (:key, :value)",
        named_params! { ":key": PAUSE_KEY, ":value": value },
    )?;
    Ok(pause)
}

/// End the pause. Returns the pause that was in force at `now`, `None` when there was none (an
/// expired one is deleted too).
pub fn resume_queue(conn: &Connection, now: DateTime<Utc>) -> Result<Option<QueuePause>> {
    let in_force = read_pause_at(conn, now)?;
    conn.execute(
        "DELETE FROM _conductor_meta WHERE key = :key",
        named_params! { ":key": PAUSE_KEY },
    )?;
    Ok(in_force)
}

/// Delete a pause whose `until` has passed at `now`. True when one was deleted.
pub(super) fn clear_expired(conn: &Connection, now: DateTime<Utc>) -> Result<bool> {
    let Some(stored) = read_stored(conn)? else {
        return Ok(false);
    };
    if !stored.expired_at(now) {
        return Ok(false);
    }
    conn.execute(
        "DELETE FROM _conductor_meta WHERE key = :key",
        named_params! { ":key": PAUSE_KEY },
    )?;
    Ok(true)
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
        assert!(!clear_expired(&conn, before).unwrap());
        assert!(clear_expired(&conn, after).unwrap());
        assert!(read_stored(&conn).unwrap().is_none());
        assert!(!clear_expired(&conn, after).unwrap());
    }

    #[test]
    fn an_unreadable_pause_holds_the_queue_until_resumed() {
        let conn = create_test_conn();
        conn.execute(
            "INSERT INTO _conductor_meta (key, value) VALUES ('queue_pause', 'not json')",
            [],
        )
        .unwrap();
        let now = at("2026-12-17T10:00:00Z");
        let pause = read_pause_at(&conn, now).unwrap().expect("reads as paused");
        assert!(pause.holds_merges());
        assert!(pause.until.is_none());
        assert!(!clear_expired(&conn, now).unwrap());
        assert!(resume_queue(&conn, now).unwrap().is_some());
        assert_eq!(read_pause_at(&conn, now).unwrap(), None);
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
    fn pause_lengths_parse() {
        assert_eq!(parse_pause_for("30m").unwrap(), 1800);
        assert_eq!(parse_pause_for("2h").unwrap(), 7200);
        assert_eq!(parse_pause_for("1d").unwrap(), 86400);
        assert_eq!(parse_pause_for("90s").unwrap(), 90);
        assert_eq!(parse_pause_for("600").unwrap(), 600);
    }
}
