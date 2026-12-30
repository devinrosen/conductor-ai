//! `GET /api/tickets/flow`: how fast GitHub tickets are filed and closed, and how many days of
//! work are open (#4632). For each repo, the tickets open now by kind, the pace over the last
//! [`PACE_DAYS`] whole days, and per week the tickets filed, done and not planned. It only reads.
//!
//! - **Weeks** start on Monday at midnight in the zone given (the server's). The week still going
//!   comes first, then the finished weeks, newest first. A week that begins before the repo's
//!   `counting_from` (`ticket_closed_reads`) is left out, never shown as 0.
//! - **Pace** covers the [`PACE_DAYS`] calendar days that end at the last midnight, so today
//!   doesn't count.
//! - **Only GitHub tickets** count, less the umbrellas, by the rule of the milestones: the label
//!   `umbrella`, or a stored ticket names it in its `Part k/M of #U` header. A repo whose closed
//!   issues were never read, a Jira-only one included, gets `null`s and no weeks.
//!
//! The rules are in docs/queue.md, "Tickets filed and closed per week".

use std::collections::HashSet;
use std::fmt::Display;

use chrono::{DateTime, Datelike, Duration, NaiveDate, NaiveTime, SecondsFormat, TimeZone, Utc};
use rusqlite::{named_params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use super::kind::{kind_of, TicketKind};
use super::umbrella_numbers;
use super::ClosedAs;
use crate::config::Config;
use crate::db::query_collect;
use crate::error::{ConductorError, Result};
use crate::repo::{Repo, RepoManager};

/// The finished weeks given when no `weeks` is asked for.
pub const DEFAULT_WEEKS: usize = 8;
/// The most finished weeks a request may ask for.
pub const MAX_WEEKS: usize = 52;
/// The whole days the pace covers.
pub const PACE_DAYS: u32 = 14;

/// The label that makes an issue an umbrella, as in the milestones.
const UMBRELLA_LABEL: &str = "umbrella";

/// The tickets filed and closed, as `GET /api/tickets/flow` returns them. An absent value is
/// `null`, never a missing key.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct TicketFlow {
    /// The repo asked for; without one, every registered repo, by slug.
    pub repos: Vec<RepoFlow>,
}

/// One repo's GitHub tickets.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct RepoFlow {
    /// The repo's slug.
    pub repo: String,
    /// When the last read of its closed issues that succeeded started (RFC 3339, in the server's
    /// zone); `null` when they were never read, and then `open` and `pace` are `null` too and
    /// `weeks` is empty.
    pub synced_at: Option<String>,
    /// The tickets open now, by kind.
    pub open: Option<KindCounts>,
    /// The pace over the last 14 whole days.
    pub pace: Option<Pace>,
    /// The week still going, then the finished weeks, newest first. None begins before counting
    /// starts, so there can be fewer than asked for.
    pub weeks: Vec<FlowWeek>,
}

/// Tickets by kind. `none` counts those without a kind.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct KindCounts {
    /// Bugs.
    pub bug: usize,
    /// Features.
    pub feature: usize,
    /// Upkeep.
    pub upkeep: usize,
    /// Tickets without a kind.
    pub none: usize,
}

impl KindCounts {
    fn add(&mut self, kind: Option<TicketKind>) {
        match kind {
            Some(TicketKind::Bug) => self.bug += 1,
            Some(TicketKind::Feature) => self.feature += 1,
            Some(TicketKind::Upkeep) => self.upkeep += 1,
            None => self.none += 1,
        }
    }

    fn total(&self) -> usize {
        self.bug + self.feature + self.upkeep + self.none
    }
}

/// How fast tickets were filed and closed over the last whole days, each rounded to one decimal.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct Pace {
    /// The whole days counted: always 14, today left out.
    pub days: u32,
    /// The tickets filed in those days, divided by `days`.
    pub filed_per_day: f64,
    /// The tickets closed in those days, done and not planned together, divided by `days`.
    pub closed_per_day: f64,
    /// The open tickets divided by `closed_per_day` before it is rounded; `null` when nothing was
    /// closed.
    pub days_left: Option<f64>,
}

/// One week, from Monday at midnight to the next Monday at midnight, in the server's zone.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct FlowWeek {
    /// RFC 3339.
    pub starts_at: String,
    /// RFC 3339: the next Monday, also for the week still going.
    pub ends_at: String,
    /// The tickets filed in the week.
    pub filed: KindCounts,
    /// The tickets closed as done in the week.
    pub done: KindCounts,
    /// The tickets closed as not planned in the week.
    pub not_planned: KindCounts,
}

/// A counted ticket: a GitHub ticket of the repo that isn't an umbrella.
struct Counted {
    kind: Option<TicketKind>,
    open: bool,
    filed_at: Option<DateTime<Utc>>,
    /// When and how it was closed; only for a ticket that is closed.
    closed: Option<(DateTime<Utc>, ClosedAs)>,
}

/// The flow of the repo `repo` (a slug), or of every registered repo by slug, as of `now`, with
/// `weeks` finished weeks (1 to [`MAX_WEEKS`]) in the zone `tz`. Reads the database only.
pub fn ticket_flow<Tz>(
    conn: &Connection,
    config: &Config,
    repo: Option<&str>,
    weeks: usize,
    now: DateTime<Utc>,
    tz: &Tz,
) -> Result<TicketFlow>
where
    Tz: TimeZone,
    Tz::Offset: Display,
{
    if !(1..=MAX_WEEKS).contains(&weeks) {
        return Err(ConductorError::InvalidInput(format!(
            "weeks must be from 1 to {MAX_WEEKS}, not {weeks}"
        )));
    }
    // `list` orders the repos by slug.
    let repos: Vec<Repo> = match repo {
        Some(slug) => vec![RepoManager::new(conn, config).get_by_slug(slug)?],
        None => RepoManager::new(conn, config).list()?,
    };
    let repos = repos
        .iter()
        .map(|repo| repo_flow(conn, repo, weeks, now, tz))
        .collect::<Result<Vec<_>>>()?;
    Ok(TicketFlow { repos })
}

fn repo_flow<Tz>(
    conn: &Connection,
    repo: &Repo,
    weeks: usize,
    now: DateTime<Utc>,
    tz: &Tz,
) -> Result<RepoFlow>
where
    Tz: TimeZone,
    Tz::Offset: Display,
{
    let read: Option<(String, String)> = conn
        .query_row(
            "SELECT counting_from, read_at FROM ticket_closed_reads WHERE repo_id = :repo_id",
            named_params! { ":repo_id": repo.id },
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((counting_from, read_at)) = read else {
        return Ok(RepoFlow {
            repo: repo.slug.clone(),
            synced_at: None,
            open: None,
            pace: None,
            weeks: Vec::new(),
        });
    };
    let counting_from = parse_time(&counting_from).ok_or_else(|| {
        ConductorError::InvalidInput(format!(
            "the closed reads of {} have a counting start that isn't RFC 3339: {counting_from}",
            repo.slug
        ))
    })?;
    let synced_at = parse_time(&read_at).map(|at| local_rfc3339(at, tz));

    let tickets = counted_tickets(conn, &repo.id)?;
    let mut open = KindCounts::default();
    for t in tickets.iter().filter(|t| t.open) {
        open.add(t.kind);
    }

    let today = now.with_timezone(tz).date_naive();
    let monday = today - Duration::days(i64::from(today.weekday().num_days_from_monday()));
    let mut flow_weeks = Vec::new();
    for back in 0..=weeks {
        let start_date = monday - Duration::weeks(back as i64);
        let start = local_midnight(tz, start_date);
        if start < counting_from {
            break;
        }
        let end = local_midnight(tz, start_date + Duration::weeks(1));
        let mut week = FlowWeek {
            starts_at: local_rfc3339(start, tz),
            ends_at: local_rfc3339(end, tz),
            filed: KindCounts::default(),
            done: KindCounts::default(),
            not_planned: KindCounts::default(),
        };
        let within = |at: DateTime<Utc>| start <= at && at < end;
        for t in &tickets {
            if t.filed_at.is_some_and(within) {
                week.filed.add(t.kind);
            }
            match t.closed {
                Some((at, ClosedAs::Done)) if within(at) => week.done.add(t.kind),
                Some((at, ClosedAs::NotPlanned)) if within(at) => week.not_planned.add(t.kind),
                _ => {}
            }
        }
        flow_weeks.push(week);
    }

    let pace_end = local_midnight(tz, today);
    let pace_start = local_midnight(tz, today - Duration::days(i64::from(PACE_DAYS)));
    let in_pace = |at: DateTime<Utc>| pace_start <= at && at < pace_end;
    let filed = tickets
        .iter()
        .filter(|t| t.filed_at.is_some_and(in_pace))
        .count();
    let closed = tickets
        .iter()
        .filter(|t| t.closed.is_some_and(|(at, _)| in_pace(at)))
        .count();
    let days = f64::from(PACE_DAYS);
    let closed_per_day = closed as f64 / days;
    let pace = Pace {
        days: PACE_DAYS,
        filed_per_day: round1(filed as f64 / days),
        closed_per_day: round1(closed_per_day),
        days_left: (closed > 0).then(|| round1(open.total() as f64 / closed_per_day)),
    };

    Ok(RepoFlow {
        repo: repo.slug.clone(),
        synced_at,
        open: Some(open),
        pace: Some(pace),
        weeks: flow_weeks,
    })
}

/// The repo's GitHub tickets, less the umbrellas, with their kind and dates. A date that is NULL
/// (a ticket not synced since the migration) or isn't RFC 3339 counts in no week.
fn counted_tickets(conn: &Connection, repo_id: &str) -> Result<Vec<Counted>> {
    type Row = (
        String,
        String,
        String,
        Option<String>,
        Option<String>,
        Option<String>,
    );
    let rows: Vec<Row> = query_collect(
        conn,
        "SELECT source_id, state, labels, filed_at, closed_at, closed_as FROM tickets \
         WHERE repo_id = :repo_id AND source_type = 'github'",
        named_params! { ":repo_id": repo_id },
        |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
            ))
        },
    )?;
    let named_as_umbrella: HashSet<u64> = umbrella_numbers(conn, repo_id)?;
    let mut counted = Vec::with_capacity(rows.len());
    for (source_id, state, labels, filed_at, closed_at, closed_as) in rows {
        let label_names: Vec<String> = serde_json::from_str(&labels).unwrap_or_else(|e| {
            tracing::warn!(
                repo_id,
                source_id,
                "ticket flow: unreadable labels, counted with none: {e}"
            );
            Vec::new()
        });
        let labelled_umbrella = label_names
            .iter()
            .any(|l| l.eq_ignore_ascii_case(UMBRELLA_LABEL));
        let named = source_id
            .parse::<u64>()
            .is_ok_and(|n| named_as_umbrella.contains(&n));
        if labelled_umbrella || named {
            continue;
        }
        let is_closed = state == "closed";
        let closed = if is_closed {
            let at = closed_at.as_deref().and_then(parse_time);
            let how = closed_as.as_deref().and_then(ClosedAs::from_stored);
            if at.is_none() || how.is_none() {
                // Not yet synced since the migration, or bad data: it is in no week's closed.
                tracing::warn!(
                    repo_id,
                    source_id,
                    closed_at = ?closed_at,
                    closed_as = ?closed_as,
                    "ticket flow: closed ticket without a usable closing date or reason, not counted as closed"
                );
            }
            at.zip(how)
        } else {
            None
        };
        counted.push(Counted {
            kind: kind_of("github", &labels, ""),
            open: !is_closed,
            filed_at: filed_at.as_deref().and_then(parse_time),
            closed,
        });
    }
    Ok(counted)
}

/// The instant of midnight at the start of `date` in `tz`: the first of two when the clocks go
/// back over it, the first valid one after it when they skip it.
pub(crate) fn local_midnight<Tz: TimeZone>(tz: &Tz, date: NaiveDate) -> DateTime<Utc> {
    let midnight = date.and_time(NaiveTime::MIN);
    // A skipped midnight is in a gap of at most a few hours; look a minute at a time.
    for minute in 0..(24 * 60) {
        let at = midnight + Duration::minutes(minute);
        if let Some(found) = tz.from_local_datetime(&at).earliest() {
            return found.with_timezone(&Utc);
        }
    }
    Utc.from_utc_datetime(&midnight)
}

/// `at` in `tz` as RFC 3339 with seconds, such as `2026-12-21T00:00:00-06:00`.
fn local_rfc3339<Tz>(at: DateTime<Utc>, tz: &Tz) -> String
where
    Tz: TimeZone,
    Tz::Offset: Display,
{
    at.with_timezone(tz)
        .to_rfc3339_opts(SecondsFormat::Secs, false)
}

fn parse_time(at: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(at)
        .ok()
        .map(|at| at.with_timezone(&Utc))
}

/// `x` rounded to one decimal.
fn round1(x: f64) -> f64 {
    (x * 10.0).round() / 10.0
}

#[cfg(test)]
mod tests;
