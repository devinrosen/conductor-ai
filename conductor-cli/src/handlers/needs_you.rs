//! `conductor needs-you [--json]`: every open person request, oldest first (#3927).

use anyhow::Result;
use chrono::{DateTime, Local, Utc};
use conductor_core::config::Config;
use conductor_core::needs_you::{needs_you, NeedsYou, NeedsYouEntry};
use conductor_core::waits::{parse_since, Claim, PersonRequestKind, Subject};
use rusqlite::Connection;

/// Print what needs a person. `--json` prints the body of `GET /api/needs-you`.
pub fn handle_needs_you(conn: &Connection, config: &Config, json: bool) -> Result<()> {
    let report = needs_you(conn, config)?;
    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print!("{}", render_needs_you(&report, Utc::now()));
    }
    Ok(())
}

/// One line per request, in the report's order (oldest first): how long it has waited, the
/// kind's label, its subject, what it asks ([`asks`]) and any claim. `Nothing needs you.` when empty.
pub(crate) fn render_needs_you(report: &NeedsYou, now: DateTime<Utc>) -> String {
    if report.requests.is_empty() {
        return "Nothing needs you.\n".to_string();
    }
    let rows: Vec<[String; 5]> = report
        .requests
        .iter()
        .map(|entry| {
            let request = &entry.request;
            [
                waited(&request.since, now),
                request.kind.label().to_string(),
                entry.subject_label(),
                asks(entry),
                request
                    .claim
                    .as_ref()
                    .map(|c| claim(c, now))
                    .unwrap_or_default(),
            ]
        })
        .collect();
    let width = |i: usize| rows.iter().map(|r| r[i].chars().count()).max().unwrap_or(0);
    let (w_waited, w_label, w_subject) = (width(0), width(1), width(2));
    let mut out = String::new();
    for [waited, label, subject, asks, claim] in &rows {
        let mut line =
            format!("{waited:>w_waited$}  {label:<w_label$}  {subject:<w_subject$}  {asks}");
        if !claim.is_empty() {
            line.push_str("  ");
            line.push_str(claim);
        }
        out.push_str(line.trim_end());
        out.push('\n');
    }
    out
}

/// What `entry` asks. A run that failed outside the queue (#4637) has no ticket to name it by, so
/// it shows its workflow and why it failed.
fn asks(entry: &NeedsYouEntry) -> String {
    let (request, about) = (&entry.request, &entry.about);
    match (&request.kind, &request.subject, &about.workflow) {
        (PersonRequestKind::Failed, Subject::Run { .. }, Some(workflow)) => {
            let why = about.run_error.as_ref().unwrap_or(&request.asks);
            format!("{workflow}: {why}")
        }
        _ => request.asks.clone(),
    }
}

/// How long a request has waited since `since`: `<1m`, `40m`, `2h 14m` or `1d 3h`; `?` when
/// `since` can't be read.
fn waited(since: &str, now: DateTime<Utc>) -> String {
    let Some(since) = parse_since(since) else {
        return "?".to_string();
    };
    let secs = (now - since).num_seconds().max(0);
    let (days, hours, mins) = (secs / 86_400, secs % 86_400 / 3_600, secs % 3_600 / 60);
    if secs < 60 {
        "<1m".to_string()
    } else if secs < 3_600 {
        format!("{mins}m")
    } else if secs < 86_400 {
        format!("{hours}h {mins}m")
    } else {
        format!("{days}d {hours}h")
    }
}

/// `(being fixed: <note>, until <time>)`, leaving out the note or the end time it doesn't
/// have. The time is local, with the date when it isn't today.
fn claim(claim: &Claim, now: DateTime<Utc>) -> String {
    let mut text = "being fixed".to_string();
    if let Some(note) = claim.note.as_deref().filter(|n| !n.trim().is_empty()) {
        text.push_str(": ");
        text.push_str(note);
    }
    if let Some(until) = &claim.until {
        text.push_str(", until ");
        text.push_str(&until_time(until, now));
    }
    format!("({text})")
}

/// `until` in local time, `5:00 pm`, prefixed with `Dec 17 ` when it isn't today's date; the
/// raw string when it can't be read.
fn until_time(until: &str, now: DateTime<Utc>) -> String {
    let Some(at) = parse_since(until) else {
        return until.to_string();
    };
    let at = at.with_timezone(&Local);
    if at.date_naive() == now.with_timezone(&Local).date_naive() {
        at.format("%-I:%M %P").to_string()
    } else {
        at.format("%b %-d %-I:%M %P").to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use conductor_core::needs_you::RequestAbout;
    use conductor_core::waits::{Claimant, PersonRequest};

    fn now() -> DateTime<Utc> {
        parse_since("2026-12-16T12:00:00Z").unwrap()
    }

    fn entry(
        kind: PersonRequestKind,
        since: &str,
        subject: Subject,
        about: RequestAbout,
        claim: Option<Claim>,
    ) -> NeedsYouEntry {
        NeedsYouEntry {
            request: PersonRequest::new(kind, subject, None, since.into(), vec![], claim),
            about,
            handling: Default::default(),
        }
    }

    fn about(repo: &str, ticket: &str) -> RequestAbout {
        RequestAbout {
            repo: Some(repo.into()),
            ticket: Some(ticket.into()),
            ..RequestAbout::default()
        }
    }

    fn lint_claim(until: Option<&str>) -> Claim {
        Claim {
            by: Claimant::Agent {
                session: "s1".into(),
            },
            note: Some("lint".into()),
            since: "2026-12-16T11:30:00Z".into(),
            until: until.map(str::to_string),
        }
    }

    #[test]
    fn empty_says_nothing_needs_you() {
        let report = NeedsYou { requests: vec![] };
        assert_eq!(render_needs_you(&report, now()), "Nothing needs you.\n");
    }

    #[test]
    fn renders_one_aligned_line_per_request_in_order() {
        let report = NeedsYou {
            requests: vec![
                entry(
                    PersonRequestKind::MergeSignOff { criteria_count: 2 },
                    "2026-12-16T09:46:00Z",
                    Subject::QueueItem { id: "q1".into() },
                    about("conductor-ai", "3935"),
                    None,
                ),
                entry(
                    PersonRequestKind::Failed,
                    "2026-12-16 11:20:00",
                    Subject::QueueItem { id: "q2".into() },
                    about("conductor-ai", "3926"),
                    Some(lint_claim(Some("2026-12-16T17:00:00Z"))),
                ),
            ],
        };
        let out = render_needs_you(&report, now());
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 2, "{out}");
        assert_eq!(
            lines[0],
            format!(
                "2h 14m  Merge: pipeline change  conductor-ai#3935  {}",
                PersonRequestKind::MergeSignOff { criteria_count: 2 }.asks()
            )
        );
        let failed_prefix = format!(
            "   40m  Failed                  conductor-ai#3926  {}  (being fixed: lint, until ",
            PersonRequestKind::Failed.asks()
        );
        assert!(lines[1].starts_with(&failed_prefix), "{}", lines[1]);
        assert!(lines[1].ends_with(')'), "{}", lines[1]);
        assert!(out.ends_with('\n'));
        assert!(out.lines().all(|l| l == l.trim_end()));
    }

    #[test]
    fn subject_falls_back_to_the_run_then_the_subject_id() {
        let run = entry(
            PersonRequestKind::Gate,
            "2026-12-16T11:00:00Z",
            Subject::Run { id: "r1".into() },
            RequestAbout {
                run_id: Some("run-9".into()),
                repo: Some("conductor-ai".into()),
                ..RequestAbout::default()
            },
            None,
        );
        assert_eq!(run.subject_label(), "run-9");
        let agent = entry(
            PersonRequestKind::Permission,
            "2026-12-16T11:00:00Z",
            Subject::AgentRun { id: "a1".into() },
            RequestAbout::default(),
            None,
        );
        assert_eq!(agent.subject_label(), "a1");
        let out = render_needs_you(
            &NeedsYou {
                requests: vec![run, agent],
            },
            now(),
        );
        let lines: Vec<&str> = out.lines().collect();
        assert!(lines[0].starts_with("1h 0m  Gate        run-9  "), "{out}");
        assert!(lines[1].starts_with("1h 0m  Permission  a1     "), "{out}");
    }

    #[test]
    fn a_failed_run_shows_its_workflow_and_its_error() {
        let failed = |run_error: Option<&str>| {
            let about = RequestAbout {
                workflow: Some("release".into()),
                run_id: Some("run-9".into()),
                run_error: run_error.map(str::to_string),
                ..RequestAbout::default()
            };
            let subject = Subject::Run { id: "run-9".into() };
            let since = "2026-12-16T11:00:00Z";
            let request = entry(PersonRequestKind::Failed, since, subject, about, None);
            render_needs_you(
                &NeedsYou {
                    requests: vec![request],
                },
                now(),
            )
        };
        assert_eq!(
            failed(Some("release not ready")),
            "1h 0m  Failed  run-9  release: release not ready\n"
        );
        assert_eq!(
            failed(None),
            format!(
                "1h 0m  Failed  run-9  release: {}\n",
                PersonRequestKind::Failed.asks()
            )
        );
    }

    #[test]
    fn waited_formats() {
        let n = now();
        assert_eq!(waited("2026-12-16T11:59:30Z", n), "<1m");
        assert_eq!(waited("2026-12-16T12:05:00Z", n), "<1m");
        assert_eq!(waited("2026-12-16T11:20:00Z", n), "40m");
        assert_eq!(waited("2026-12-16 09:46:00", n), "2h 14m");
        assert_eq!(waited("2026-12-15T09:00:00Z", n), "1d 3h");
        assert_eq!(waited("yesterday", n), "?");
    }

    #[test]
    fn claim_leaves_out_what_it_does_not_have() {
        let n = now();
        let mut c = lint_claim(None);
        assert_eq!(claim(&c, n), "(being fixed: lint)");
        c.note = None;
        assert_eq!(claim(&c, n), "(being fixed)");
        c.until = Some("soon".into());
        assert_eq!(claim(&c, n), "(being fixed, until soon)");
        c.until = Some("2026-12-16T17:00:00Z".into());
        let text = claim(&c, n);
        assert!(text.starts_with("(being fixed, until "), "{text}");
        assert!(text.ends_with(" pm)") || text.ends_with(" am)"), "{text}");
    }

    #[test]
    fn until_another_day_has_its_date() {
        let text = until_time("2026-12-20T12:00:00Z", now());
        assert!(text.starts_with("Dec "), "{text}");
    }
}
