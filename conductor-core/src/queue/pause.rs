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
//!
//! Two options are conductor's own (#3911), kept in `conductor_queue_pause` (migration 115):
//!
//! - `--in-flight` also pauses the runs of the items under way at their next step
//!   ([`super::run_ops::pause_run`]), and records the runs it paused itself, never one a person had
//!   paused before. `queue resume` resumes exactly those, before it lifts the pause.
//! - `--except <ticket>...` leaves the named tickets out. runkon's pause has no such list, and its
//!   runner doesn't ask the host about an item its pause holds, so such a pause is stored in
//!   conductor's table instead of runkon's: the host's start check holds every other item
//!   (`may_start`), and its pool ranking puts the named ones first (`pool_priority`).

use chrono::{DateTime, Duration, Utc};
use runkon_queue::{Pause, PauseAllow, RunnerStore as _};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};

use super::store::Stores;
use crate::error::{ConductorError, Result};

/// The longest reason a pause may have.
pub const PAUSE_REASON_MAX_CHARS: usize = 200;

/// The longest `--for` a pause, or a pool size set live, may have: 30 days.
pub const PAUSE_MAX_SECS: i64 = 30 * 24 * 3600;

/// The reason runkon stores for a pause without one, which it requires.
const NO_REASON: &str = "paused by `conductor queue pause`";

/// A pause in force: `conductor queue pause`, `conductor_queue_pause` or `PUT /api/queue/pause`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct QueuePause {
    /// Why the queue is paused, as the person who paused it said.
    pub reason: Option<String>,
    /// When it was paused (RFC 3339).
    pub since: String,
    /// When the pause ends by itself (RFC 3339), set by `--for`; `null` until `queue resume`.
    /// Never set together with `until_conductor`.
    pub until: Option<String>,
    /// The version of conductor whose install ends the pause (#4454): the pause the runner sets
    /// when a person approves the gate of a release of conductor itself, which a runner of that
    /// version or later ends once it starts. `null` for every other pause. Never set together
    /// with `until`.
    #[serde(default)]
    pub until_conductor: Option<String>,
    /// Approved items still merge while paused, so the queue drains. Without it they wait too.
    pub let_merges_finish: bool,
    /// The tickets the pause leaves out (`--except`, #3911), as given: `N` or `repo#N`. They start,
    /// go on and merge as usual. Empty for a pause of the whole queue.
    #[serde(default)]
    pub except: Vec<String>,
    /// The runs `--in-flight` paused (#3911), which `queue resume` resumes. A run a person had
    /// paused before isn't among them.
    #[serde(default)]
    pub paused_runs: Vec<String>,
}

impl QueuePause {
    /// Whether this pause keeps an approved item's merge from starting.
    pub fn holds_merges(&self) -> bool {
        !self.let_merges_finish
    }

    /// Whether the pause leaves `item` out (`--except`, #3911).
    pub fn excepts(&self, item: &super::QueueItem) -> bool {
        self.excepts_label(&item.label())
    }

    /// [`Self::excepts`] for the item labelled `label` (`repo#N`).
    pub(super) fn excepts_label(&self, label: &str) -> bool {
        self.except.iter().any(|spec| names_ticket(spec, label))
    }

    /// This pause as runkon stores it.
    pub(super) fn to_runkon(&self) -> Result<Pause> {
        let time = |text: &str| {
            crate::usage::parse_time(text).ok_or_else(|| {
                ConductorError::InvalidInput(format!("the pause has an unreadable time: {text:?}"))
            })
        };
        let pause = Pause::new(
            self.reason.as_deref().unwrap_or(NO_REASON),
            time(&self.since)?,
        )
        .allowing(allowed(self.let_merges_finish));
        Ok(match &self.until {
            Some(until) => pause.until(time(until)?),
            None => pause,
        })
    }

    /// This pause as runkon's API shows it (`cleared`, in the answer to a resume).
    pub fn to_wire(&self) -> Result<serde_json::Value> {
        serde_json::to_value(self.to_runkon()?)
            .map_err(|e| ConductorError::Workflow(format!("the pause can't be shown: {e}")))
    }

    /// The request that stores this pause in runkon, as it was before (`since` starts again). Used
    /// to put a pause back after a change that stored it failed to go on.
    pub(super) fn to_runkon_request(&self) -> Result<runkon_ops::PauseRequest> {
        let pause = self.to_runkon()?;
        Ok(runkon_ops::PauseRequest {
            reason: pause.reason,
            until: pause.until,
            allow: pause.allow,
        })
    }

    pub(super) fn from_runkon(pause: &Pause) -> Self {
        QueuePause {
            reason: Some(pause.reason.clone()).filter(|r| r != NO_REASON),
            since: pause.since.to_rfc3339(),
            until: pause.until.map(|u| u.to_rfc3339()),
            until_conductor: None,
            let_merges_finish: matches!(
                pause.allow,
                PauseAllow::FinishPhases | PauseAllow::StartedRunsAndFinishPhases
            ),
            except: Vec::new(),
            paused_runs: Vec::new(),
        }
    }
}

/// Whether `spec`, a ticket as `--except` takes it (`N`, `#N` or `repo#N`), names the item
/// labelled `label` (`repo#N`).
pub(crate) fn names_ticket(spec: &str, label: &str) -> bool {
    let spec = spec.trim();
    if spec.contains('#') && !spec.starts_with('#') {
        return spec.eq_ignore_ascii_case(label);
    }
    let number = spec.trim_start_matches('#');
    !number.is_empty() && label.rsplit_once('#').is_some_and(|(_, n)| n == number)
}

/// What `conductor_queue_pause` holds (migration 115): conductor's parts of a queue pause.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct OwnPause {
    /// The tickets an except-mode pause leaves out. Empty when runkon's pause is the one in
    /// force, or none is.
    pub except: Vec<String>,
    /// The runs `--in-flight` paused.
    pub paused_runs: Vec<String>,
    pub reason: Option<String>,
    pub since: Option<String>,
    pub until: Option<String>,
    pub let_merges_finish: bool,
    /// The conductor whose install ends runkon's pause that `since` started (#4454). Kept only
    /// for that pause: one that replaced it has another `since`, and doesn't get it.
    pub until_conductor: Option<String>,
}

impl OwnPause {
    /// The except-mode pause in force at `now`, if this is one and its `until` hasn't passed.
    fn in_force(&self, now: DateTime<Utc>) -> Option<QueuePause> {
        if self.except.is_empty() {
            return None;
        }
        let since = self.since.as_deref()?;
        let over = self
            .until
            .as_deref()
            .and_then(crate::usage::parse_time)
            .is_some_and(|until| until <= now);
        (!over).then(|| self.to_queue_pause(since))
    }

    /// This as the pause that `since` started: the one place that builds a [`QueuePause`] from
    /// conductor's own record.
    pub(super) fn to_queue_pause(&self, since: &str) -> QueuePause {
        QueuePause {
            reason: self.reason.clone(),
            since: since.to_string(),
            until: self.until.clone(),
            // An except-mode pause never has it.
            until_conductor: None,
            let_merges_finish: self.let_merges_finish,
            except: self.except.clone(),
            paused_runs: self.paused_runs.clone(),
        }
    }
}

/// The list stored in `column` of `conductor_queue_pause`. A value that isn't a JSON list of
/// strings is an error, never an empty list: `queue resume` would skip the runs it paused.
fn json_list(column: &str, text: Option<String>) -> Result<Vec<String>> {
    let Some(text) = text else {
        return Ok(Vec::new());
    };
    serde_json::from_str(&text).map_err(|e| {
        ConductorError::Workflow(format!(
            "conductor_queue_pause.{column} is not a JSON list ({text:?}): {e}"
        ))
    })
}

/// Conductor's parts of the queue pause. Nothing stored reads as the default. A database without
/// the table (one migration 115 hasn't reached, in a test) reads as nothing stored.
pub(super) fn read_own_pause(conn: &Connection) -> Result<OwnPause> {
    use rusqlite::OptionalExtension;
    let has_table: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' \
         AND name = 'conductor_queue_pause')",
        [],
        |r| r.get(0),
    )?;
    if !has_table {
        return Ok(OwnPause::default());
    }
    let row = conn
        .query_row(
            "SELECT except_tickets, paused_runs, reason, since, until, let_merges_finish, \
             until_conductor FROM conductor_queue_pause WHERE id = 1",
            [],
            |r| {
                Ok((
                    r.get::<_, Option<String>>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    OwnPause {
                        reason: r.get(2)?,
                        since: r.get(3)?,
                        until: r.get(4)?,
                        let_merges_finish: r.get::<_, i64>(5)? != 0,
                        until_conductor: r.get(6)?,
                        ..Default::default()
                    },
                ))
            },
        )
        .optional()?;
    let Some((except, paused_runs, own)) = row else {
        return Ok(OwnPause::default());
    };
    Ok(OwnPause {
        except: json_list("except_tickets", except)?,
        paused_runs: json_list("paused_runs", paused_runs)?,
        ..own
    })
}

/// Store conductor's parts of the queue pause, or delete them when there are none.
pub(super) fn write_own_pause(conn: &Connection, own: &OwnPause) -> Result<()> {
    if own.except.is_empty() && own.paused_runs.is_empty() && own.until_conductor.is_none() {
        conn.execute("DELETE FROM conductor_queue_pause", [])?;
        return Ok(());
    }
    let list = |items: &[String]| serde_json::to_string(items).unwrap_or_else(|_| "[]".into());
    conn.execute(
        "INSERT INTO conductor_queue_pause \
         (id, except_tickets, paused_runs, reason, since, until, let_merges_finish, \
         until_conductor) \
         VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6, ?7) \
         ON CONFLICT(id) DO UPDATE SET except_tickets = excluded.except_tickets, \
         paused_runs = excluded.paused_runs, reason = excluded.reason, since = excluded.since, \
         until = excluded.until, let_merges_finish = excluded.let_merges_finish, \
         until_conductor = excluded.until_conductor",
        rusqlite::params![
            list(&own.except),
            list(&own.paused_runs),
            own.reason,
            own.since,
            own.until,
            i64::from(own.let_merges_finish),
            own.until_conductor,
        ],
    )?;
    Ok(())
}

/// What a pause asks for.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PauseRequest {
    pub reason: Option<String>,
    /// How long the pause lasts, as `--for` gives it: `30m`, `2h`, `1d`, or seconds.
    pub for_: Option<String>,
    pub let_merges_finish: bool,
    /// Also pause the runs of the items under way at their next step (`--in-flight`, #3911).
    pub in_flight: bool,
    /// The tickets the pause leaves out (`--except`, #3911): `N` or `repo#N`.
    pub except: Vec<String>,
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

/// The pause in force at `now`: `None` when there is none or its `until` has passed. runkon's
/// pause, with the runs `--in-flight` paused and, for the install pause, the conductor whose
/// install ends it (#4454), or else conductor's except-mode pause (#3911).
pub fn read_pause_at(conn: &Connection, now: DateTime<Utc>) -> Result<Option<QueuePause>> {
    let stored = Stores::on(conn)?.queue.pause()?;
    let own = read_own_pause(conn)?;
    if let Some(pause) = stored.filter(|p| p.is_active(now)) {
        let pause = QueuePause::from_runkon(&pause);
        return Ok(Some(QueuePause {
            paused_runs: own.paused_runs.clone(),
            until_conductor: own.install_pause_of(&pause),
            ..pause
        }));
    }
    Ok(own.in_force(now))
}

impl OwnPause {
    /// The conductor whose install ends runkon's `pause`: only when this record was written for
    /// that pause (the same `since`), and never for a pause with an `until`.
    fn install_pause_of(&self, pause: &QueuePause) -> Option<String> {
        let ours = self.since.as_deref() == Some(pause.since.as_str()) && pause.until.is_none();
        self.until_conductor.clone().filter(|_| ours)
    }
}

/// The pause in force now.
pub fn read_pause(conn: &Connection) -> Result<Option<QueuePause>> {
    read_pause_at(conn, Utc::now())
}

impl PauseRequest {
    /// The request that runkon's `PUT /api/queue/pause` body `wire` (reason, until, allow) makes
    /// at `now`, with the options of conductor's own. `None` when `wire` isn't a pause of
    /// runkon's: it is no request of ours then. The reverse of [`PauseRequest::to_runkon`].
    pub fn from_wire(
        wire: serde_json::Value,
        now: DateTime<Utc>,
        in_flight: bool,
        except: Vec<String>,
    ) -> Option<Self> {
        let body: runkon_ops::PauseRequest = serde_json::from_value(wire).ok()?;
        Some(PauseRequest {
            reason: Some(body.reason).filter(|r| r != NO_REASON),
            for_: body
                .until
                .map(|until| (until - now).num_seconds().max(1).to_string()),
            let_merges_finish: matches!(
                body.allow,
                PauseAllow::FinishPhases | PauseAllow::StartedRunsAndFinishPhases
            ),
            in_flight,
            except,
        })
    }

    /// This request at `now` as runkon-ops takes it.
    pub(super) fn to_runkon(&self, now: DateTime<Utc>) -> Result<runkon_ops::PauseRequest> {
        let reason = self.reason.as_deref().map(str::trim);
        let until = match self.for_.as_deref() {
            Some(length) => Some(now + Duration::seconds(parse_pause_for(length)?)),
            None => None,
        };
        Ok(runkon_ops::PauseRequest {
            reason: reason.filter(|r| !r.is_empty()).unwrap_or(NO_REASON).into(),
            until,
            allow: allowed(self.let_merges_finish),
        })
    }
}

/// What a pause of conductor's lets go on.
fn allowed(let_merges_finish: bool) -> PauseAllow {
    if let_merges_finish {
        PauseAllow::StartedRunsAndFinishPhases
    } else {
        PauseAllow::StartedRuns
    }
}

/// Which of conductor's limits a pause with `reason` until `until`, set at `now`, goes over.
pub(super) fn over_limit(
    reason: &str,
    until: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> Option<String> {
    if reason.chars().count() > PAUSE_REASON_MAX_CHARS {
        return Some(format!(
            "the reason is longer than {PAUSE_REASON_MAX_CHARS} characters"
        ));
    }
    let longest = now + Duration::seconds(PAUSE_MAX_SECS);
    until
        .filter(|until| *until > longest)
        .map(|_| "a pause lasts at most 30 days".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::queue::{pause_queue, resume_queue};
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
                ..Default::default()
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
                ..Default::default()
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
                until_conductor: None,
                let_merges_finish: false,
                except: Vec::new(),
                paused_runs: Vec::new(),
            }
        );
        assert!(second.holds_merges());
        assert_eq!(read_pause_at(&conn, later).unwrap(), Some(second));
    }

    #[test]
    fn the_install_pause_has_no_until_and_a_pause_for_a_while_has_no_until_conductor() {
        // #4454: no pause has both `until` and `until_conductor`.
        let conn = create_test_conn();
        let now = at("2026-12-17T10:00:00Z");
        let install = crate::queue::pause_for_install(&conn, "0.56.0", now)
            .unwrap()
            .expect("nothing was in force");
        assert_eq!(install.until_conductor.as_deref(), Some("0.56.0"));
        assert_eq!(install.until, None);
        assert!(!install.holds_merges(), "approved items still merge");

        // A pause for a while replaces it in every way: runkon's and conductor's record.
        let later = at("2026-12-17T10:05:00Z");
        let person = pause_queue(
            &conn,
            &PauseRequest {
                for_: Some("1h".into()),
                ..Default::default()
            },
            later,
        )
        .unwrap();
        assert!(person.until.is_some());
        assert_eq!(person.until_conductor, None);
        let read = read_pause_at(&conn, later).unwrap().unwrap();
        assert!(read.until.is_some());
        assert_eq!(read.until_conductor, None);
        assert_eq!(read_own_pause(&conn).unwrap().until_conductor, None);
    }

    #[test]
    fn a_stale_install_record_under_another_runkon_pause_isnt_shown() {
        // A pause written to runkon's store by another client (the API's `PUT`, runkon's CLI)
        // leaves conductor's record as it was: its `since` differs, so it isn't the install pause.
        let conn = create_test_conn();
        let now = at("2026-12-17T10:00:00Z");
        crate::queue::pause_for_install(&conn, "0.56.0", now).unwrap();
        let mut own = read_own_pause(&conn).unwrap();
        own.since = Some(at("2026-12-17T09:00:00Z").to_rfc3339());
        write_own_pause(&conn, &own).unwrap();
        let read = read_pause_at(&conn, now).unwrap().unwrap();
        assert_eq!(read.until_conductor, None);
    }

    #[test]
    fn the_install_pause_leaves_a_pause_in_force_as_it_is() {
        let conn = create_test_conn();
        let now = at("2026-12-17T10:00:00Z");
        let person = pause_queue(
            &conn,
            &PauseRequest {
                reason: Some("mine".into()),
                ..Default::default()
            },
            now,
        )
        .unwrap();
        let later = at("2026-12-17T10:01:00Z");
        assert_eq!(
            crate::queue::pause_for_install(&conn, "0.56.0", later).unwrap(),
            None
        );
        assert_eq!(read_pause_at(&conn, later).unwrap(), Some(person));
        assert_eq!(crate::queue::end_install_pause(&conn, later).unwrap(), None);
        assert!(read_pause_at(&conn, later).unwrap().is_some(), "not ended");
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

    // #4448: the pause's `until` is computed from its `now`, and the hook that checks the
    // 30-day limit must use that `now` too. The pause is made at a fixed time far ahead of the
    // real clock, so a check that read the clock again would see the clock gone back by decades
    // and the 30 days as far more: before the fix this was refused every time.
    #[test]
    fn a_thirty_day_pause_is_accepted_when_the_clock_goes_back() {
        let conn = create_test_conn();
        let now = at("2100-01-01T00:00:00Z");
        let pause = pause_queue(
            &conn,
            &PauseRequest {
                for_: Some("30d".into()),
                ..Default::default()
            },
            now,
        )
        .unwrap();
        let until = at("2100-01-31T00:00:00Z");
        assert_eq!(until, now + Duration::seconds(PAUSE_MAX_SECS));
        assert_eq!(pause.since, now.to_rfc3339());
        assert_eq!(pause.until.as_deref(), Some(until.to_rfc3339().as_str()));
        let stored = read_pause_at(&conn, now).unwrap().unwrap();
        assert_eq!(stored.since, now.to_rfc3339());
        assert_eq!(stored.until.as_deref(), Some(until.to_rfc3339().as_str()));
    }

    /// The hook refuses a pause that runkon is asked for directly (as the API's route does) when
    /// it ends more than 30 days after the change's `now`, and takes one of exactly 30 days. `--for`
    /// can't reach the hook with a longer pause: its length is refused first.
    #[test]
    fn a_pause_over_thirty_days_is_refused_by_the_hook() {
        let conn = create_test_conn();
        let now = at("2026-01-01T00:00:00Z");
        let request = |until| runkon_ops::PauseRequest {
            reason: "release".into(),
            until: Some(until),
            allow: PauseAllow::StartedRuns,
        };
        let longest = at("2026-01-31T00:00:00Z");
        let err = crate::queue::ops::command_at(&conn, None, None, now)
            .unwrap()
            .pause(&request(longest + Duration::seconds(1)), now)
            .expect_err("refused");
        let refusal = err.refusal().expect("a refusal");
        assert_eq!(refusal.code, runkon_ops::RefusalCode::InvalidPause);
        assert!(
            refusal.message.contains("a pause lasts at most 30 days"),
            "{}",
            refusal.message
        );
        assert_eq!(read_pause_at(&conn, now).unwrap(), None, "nothing stored");

        crate::queue::ops::command_at(&conn, None, None, now)
            .unwrap()
            .pause(&request(longest), now)
            .unwrap();
        let stored = read_pause_at(&conn, now).unwrap().unwrap();
        assert_eq!(stored.reason.as_deref(), Some("release"));
        assert_eq!(stored.since, now.to_rfc3339());
        assert_eq!(stored.until.as_deref(), Some(longest.to_rfc3339().as_str()));
    }

    #[test]
    fn the_pause_limit_is_thirty_days_exactly() {
        let now = at("2026-01-01T00:00:00Z");
        let longest = at("2026-01-31T00:00:00Z");
        assert_eq!(over_limit("r", Some(longest), now), None);
        assert_eq!(over_limit("r", None, now), None);
        assert_eq!(
            over_limit("r", Some(longest + Duration::seconds(1)), now).as_deref(),
            Some("a pause lasts at most 30 days")
        );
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
    fn a_corrupt_own_pause_is_an_error_not_an_empty_list() {
        let conn = create_test_conn();
        conn.execute(
            "INSERT INTO conductor_queue_pause (id, except_tickets, paused_runs, let_merges_finish) \
             VALUES (1, '[\"12\"]', 'not json', 0)",
            [],
        )
        .unwrap();
        let err = read_own_pause(&conn).unwrap_err().to_string();
        assert!(err.contains("paused_runs"), "{err}");
        assert!(err.contains("not json"), "{err}");
    }

    #[test]
    fn a_runkon_pause_body_makes_the_request_to_runkon_reads_back() {
        let now = at("2026-12-17T10:00:00Z");
        let wire = serde_json::json!({
            "reason": "cutting 0.34.2",
            "until": "2026-12-17T12:00:00Z",
            "allow": "started_runs_and_finish_phases",
        });
        let request = PauseRequest::from_wire(wire, now, true, vec!["12".to_string()]).unwrap();
        assert_eq!(request.reason.as_deref(), Some("cutting 0.34.2"));
        assert_eq!(request.for_.as_deref(), Some("7200"));
        assert!(request.let_merges_finish && request.in_flight);
        assert_eq!(request.except, ["12"]);
        let again = request.to_runkon(now).unwrap();
        assert_eq!(again.until, Some(at("2026-12-17T12:00:00Z")));

        let plain = serde_json::json!({"reason": NO_REASON, "allow": "started_runs"});
        let request = PauseRequest::from_wire(plain, now, false, Vec::new()).unwrap();
        assert_eq!(request.reason, None);
        assert!(!request.let_merges_finish);
        assert!(PauseRequest::from_wire(serde_json::json!({"x": 1}), now, false, vec![]).is_none());
    }

    #[test]
    fn restoring_a_pause_puts_runkons_pause_back_or_clears_it() {
        let conn = create_test_conn();
        let now = at("2026-12-17T10:00:00Z");
        let before = pause_queue(
            &conn,
            &PauseRequest {
                reason: Some("one".into()),
                for_: Some("2h".into()),
                ..Default::default()
            },
            now,
        )
        .unwrap();
        pause_queue(&conn, &PauseRequest::default(), now).unwrap();
        crate::queue::restore_pause(&conn, Some(&before), now).unwrap();
        let back = read_pause_at(&conn, now).unwrap().unwrap();
        assert_eq!(back.reason.as_deref(), Some("one"));
        assert_eq!(back.until, before.until);
        crate::queue::restore_pause(&conn, None, now).unwrap();
        assert_eq!(read_pause_at(&conn, now).unwrap(), None);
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
