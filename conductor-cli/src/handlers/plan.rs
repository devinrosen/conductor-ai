//! `conductor plan [--repo <slug>]... [--json]`: the open milestones in the owner's order, and
//! what each waits for (#4581).

use anyhow::Result;
use chrono::{DateTime, Utc};
use conductor_core::config::Config;
use conductor_core::milestones::{
    parse_milestone_address, plan, MilestoneRef, Plan, PlanState, PlanWarning, RepoPlan, WaitsFor,
};
use rusqlite::Connection;

/// Print the plan of `repos` (every GitHub repo when empty). The text goes to stdout and the
/// warnings to stderr; `--json` prints the plan, warnings included, as `conductor_plan` returns
/// it.
pub fn handle_plan(conn: &Connection, config: &Config, repos: &[String], json: bool) -> Result<()> {
    let now = Utc::now();
    let plan = plan(conn, config, repos, now)?;
    if json {
        println!("{}", serde_json::to_string_pretty(&plan)?);
        return Ok(());
    }
    print!("{}", render_plan(&plan, now));
    eprint!("{}", render_warnings(&plan));
    Ok(())
}

/// Each repo's line, then one line per milestone, with a blank line between repos. The columns
/// line up across all repos.
fn render_plan(plan: &Plan, now: DateTime<Utc>) -> String {
    let rows: Vec<Vec<[String; 4]>> = plan
        .repos
        .iter()
        .map(|repo| {
            let milestones = repo.milestones.as_deref().unwrap_or_default();
            milestones
                .iter()
                .map(|m| {
                    [
                        format!("#{}", m.number),
                        m.title.clone(),
                        format!("{} of {} closed", m.tickets.closed, m.tickets.total),
                        state_text(&repo.repo, &m.state),
                    ]
                })
                .collect()
        })
        .collect();
    let width = |i: usize| {
        let all = rows.iter().flatten();
        all.map(|r| r[i].chars().count()).max().unwrap_or(0)
    };
    let (w_number, w_title, w_count) = (width(0), width(1), width(2));
    let mut out = String::new();
    for (n, (repo, rows)) in plan.repos.iter().zip(&rows).enumerate() {
        if n > 0 {
            out.push('\n');
        }
        out.push_str(&header(repo, now));
        out.push('\n');
        let milestones = repo.milestones.as_deref().unwrap_or_default();
        let mut ordered = false;
        for (m, [number, title, count, state]) in milestones.iter().zip(rows) {
            if m.order_given {
                ordered = true;
            } else if std::mem::take(&mut ordered) {
                out.push_str("  no order given:\n");
            }
            let line =
                format!("  {number:<w_number$}  {title:<w_title$}    {count:<w_count$}   {state}");
            out.push_str(line.trim_end());
            out.push('\n');
        }
    }
    out
}

/// `<slug> (synced 12 minutes ago[, new sync requested][, last sync failed: <error>])`, or
/// `never synced` in place of the age.
fn header(repo: &RepoPlan, now: DateTime<Utc>) -> String {
    let mut parts = vec![match &repo.synced_at {
        Some(at) => format!("synced {}", age(at, now)),
        None => "never synced".to_string(),
    }];
    if repo.sync_requested {
        parts.push("new sync requested".to_string());
    }
    if let Some(error) = &repo.error {
        parts.push(format!("last sync failed: {error}"));
    }
    format!("{} ({})", repo.repo, parts.join(", "))
}

/// How long ago `at` was: `less than a minute ago`, `12 minutes ago`, `3 hours ago` or `2 days
/// ago`; `at <at>` when it can't be read.
fn age(at: &str, now: DateTime<Utc>) -> String {
    let Ok(at_time) = DateTime::parse_from_rfc3339(at) else {
        return format!("at {at}");
    };
    let secs = (now - at_time.to_utc()).num_seconds().max(0);
    let (n, unit) = match secs {
        0..60 => return "less than a minute ago".to_string(),
        60..3_600 => (secs / 60, "minute"),
        3_600..86_400 => (secs / 3_600, "hour"),
        _ => (secs / 86_400, "day"),
    };
    let s = if n == 1 { "" } else { "s" };
    format!("{n} {unit}{s} ago")
}

/// `running`, `done`, `ready` or `waits for <what>; <what>` for a milestone of `slug`.
fn state_text(slug: &str, state: &PlanState) -> String {
    match state {
        PlanState::Running => "running".to_string(),
        PlanState::Done => "done".to_string(),
        PlanState::Ready => "ready".to_string(),
        PlanState::Waits { waits_for } => {
            let what: Vec<String> = waits_for
                .iter()
                .map(|w| match w {
                    WaitsFor::Milestone(m) => milestone_name(slug, m),
                    WaitsFor::Ticket {
                        ticket,
                        blocker,
                        shown_as,
                    } => {
                        let blocker = shown_as.as_deref().unwrap_or(blocker);
                        format!("#{ticket} for {blocker}")
                    }
                })
                .collect();
            format!("waits for {}", what.join("; "))
        }
    }
}

/// A milestone by its title in its own repo `slug`, and as `<slug>: <title>` in another
/// (`<slug>: milestone <number>` when its title isn't known yet).
fn milestone_name(slug: &str, m: &MilestoneRef) -> String {
    match &m.title {
        Some(title) if m.repo == slug => title.clone(),
        Some(title) => format!("{}: {title}", m.repo),
        None => format!("{}: milestone {}", m.repo, m.number),
    }
}

/// `Warnings:` and one line per warning, or nothing when there is none.
fn render_warnings(plan: &Plan) -> String {
    if plan.warnings.is_empty() {
        return String::new();
    }
    let mut out = "Warnings:\n".to_string();
    for warning in &plan.warnings {
        out.push_str("  ");
        out.push_str(&warning_text(plan, warning));
        out.push('\n');
    }
    out
}

fn warning_text(plan: &Plan, warning: &PlanWarning) -> String {
    match warning {
        PlanWarning::NotAnAddress { repo, number, text } => format!(
            "{repo} {}: \"After: {text}\" is not a milestone's address. Write \
             \"After: https://github.com/<owner>/<repo>/milestone/<number>\".",
            title_of(plan, repo, *number)
        ),
        PlanWarning::Circle { milestones } => {
            let named: Vec<String> = milestones
                .iter()
                .map(|m| {
                    let title = m.title.as_deref().unwrap_or("?");
                    format!("\"{title}\" ({} #{})", m.repo, m.number)
                })
                .collect();
            match &named[..] {
                [one] => format!("{one} comes after itself; the line isn't followed."),
                [rest @ .., last] => format!(
                    "{} and {last} come after each other in a circle; they are listed by number.",
                    rest.join(", ")
                ),
                [] => String::new(),
            }
        }
        PlanWarning::SyncRequestFailed { repo, error } => {
            format!("{repo}: couldn't ask for a sync, so the data may stay old: {error}")
        }
        PlanWarning::NotRegistered { repo, number, url } => {
            let other = parse_milestone_address(url).map_or(url.clone(), |(name, _)| name);
            format!(
                "{repo} {}: \"After: {url}\" can't be read: {other} isn't registered here.",
                title_of(plan, repo, *number)
            )
        }
    }
}

/// `"<title>"` of the milestone `number` of `repo` in the plan, or `#<number>`.
fn title_of(plan: &Plan, repo: &str, number: u64) -> String {
    let found = plan
        .repos
        .iter()
        .filter(|r| r.repo == repo)
        .flat_map(|r| r.milestones.iter().flatten())
        .find(|m| m.number == number);
    found.map_or(format!("#{number}"), |m| format!("\"{}\"", m.title))
}

#[cfg(test)]
mod tests {
    use super::*;
    use conductor_core::milestones::{PlannedMilestone, TicketCount};

    fn now() -> DateTime<Utc> {
        "2027-01-04T18:14:30Z".parse().unwrap()
    }

    fn known(repo: &str, number: u64, title: &str) -> MilestoneRef {
        MilestoneRef {
            repo: repo.to_string(),
            number,
            title: Some(title.to_string()),
        }
    }

    fn milestone(
        number: u64,
        title: &str,
        (closed, total): (usize, usize),
        order_given: bool,
        state: PlanState,
    ) -> PlannedMilestone {
        PlannedMilestone {
            number,
            title: title.to_string(),
            url: format!("https://github.com/me/x/milestone/{number}"),
            order_given,
            after: Vec::new(),
            tickets: TicketCount { closed, total },
            state,
        }
    }

    fn repo(
        slug: &str,
        synced_at: Option<&str>,
        sync_requested: bool,
        milestones: Option<Vec<PlannedMilestone>>,
    ) -> RepoPlan {
        RepoPlan {
            repo: slug.to_string(),
            synced_at: synced_at.map(str::to_string),
            error: None,
            sync_requested,
            milestones,
        }
    }

    /// The ticket's example.
    fn example() -> Plan {
        let waits = |waits_for| PlanState::Waits { waits_for };
        Plan {
            repos: vec![
                repo(
                    "my-app",
                    Some("2027-01-04T18:02:11Z"),
                    true,
                    Some(vec![
                        milestone(11, "1.4.1", (2, 7), true, PlanState::Running),
                        milestone(
                            12,
                            "Keys and roles",
                            (0, 9),
                            true,
                            waits(vec![WaitsFor::Milestone(known("my-app", 11, "1.4.1"))]),
                        ),
                        milestone(
                            14,
                            "Faster lists",
                            (0, 4),
                            true,
                            waits(vec![
                                WaitsFor::Milestone(known("my-app", 12, "Keys and roles")),
                                WaitsFor::Ticket {
                                    ticket: 52,
                                    blocker: "me/my-lib#18".to_string(),
                                    shown_as: Some("my-lib#18".to_string()),
                                },
                            ]),
                        ),
                        milestone(9, "Old ideas", (0, 3), false, PlanState::Ready),
                    ]),
                ),
                repo("my-docs", None, true, None),
                repo(
                    "my-lib",
                    Some("2027-01-04T18:12:03Z"),
                    false,
                    Some(vec![milestone(
                        4,
                        "Pool types",
                        (0, 2),
                        false,
                        PlanState::Ready,
                    )]),
                ),
            ],
            warnings: vec![PlanWarning::NotAnAddress {
                repo: "my-app".to_string(),
                number: 9,
                text: "1.5.0".to_string(),
            }],
        }
    }

    #[test]
    fn the_text_is_the_tickets_example() {
        let plan = example();
        assert_eq!(
            render_plan(&plan, now()),
            "my-app (synced 12 minutes ago, new sync requested)\n\
             \x20 #11  1.4.1             2 of 7 closed   running\n\
             \x20 #12  Keys and roles    0 of 9 closed   waits for 1.4.1\n\
             \x20 #14  Faster lists      0 of 4 closed   waits for Keys and roles; #52 for my-lib#18\n\
             \x20 no order given:\n\
             \x20 #9   Old ideas         0 of 3 closed   ready\n\
             \n\
             my-docs (never synced, new sync requested)\n\
             \n\
             my-lib (synced 2 minutes ago)\n\
             \x20 #4   Pool types        0 of 2 closed   ready\n"
        );
        assert_eq!(
            render_warnings(&plan),
            "Warnings:\n  my-app \"Old ideas\": \"After: 1.5.0\" is not a milestone's address. \
             Write \"After: https://github.com/<owner>/<repo>/milestone/<number>\".\n"
        );
    }

    #[test]
    fn a_failed_sync_ends_the_repos_line() {
        let mut failed = repo("my-lib", Some("2027-01-04T18:12:03Z"), false, Some(vec![]));
        failed.error = Some("HTTP 502".to_string());
        assert_eq!(
            header(&failed, now()),
            "my-lib (synced 2 minutes ago, last sync failed: HTTP 502)"
        );
    }

    #[test]
    fn the_age_is_in_the_largest_unit() {
        for (at, want) in [
            ("2027-01-04T18:14:00Z", "less than a minute ago"),
            ("2027-01-04T18:13:00Z", "1 minute ago"),
            ("2027-01-04T16:14:30Z", "2 hours ago"),
            ("2027-01-03T18:14:30Z", "1 day ago"),
            ("2027-01-01T18:14:30Z", "3 days ago"),
            ("yesterday", "at yesterday"),
        ] {
            assert_eq!(age(at, now()), want, "{at}");
        }
    }

    #[test]
    fn each_state_has_its_text() {
        assert_eq!(state_text("a", &PlanState::Done), "done");
        assert_eq!(state_text("a", &PlanState::Ready), "ready");
        assert_eq!(state_text("a", &PlanState::Running), "running");
        let waits = PlanState::Waits {
            waits_for: vec![
                WaitsFor::Milestone(known("b", 3, "Pool types")),
                WaitsFor::Milestone(MilestoneRef {
                    repo: "c".to_string(),
                    number: 4,
                    title: None,
                }),
                WaitsFor::Ticket {
                    ticket: 7,
                    blocker: "them/other#2".to_string(),
                    shown_as: None,
                },
            ],
        };
        assert_eq!(
            state_text("a", &waits),
            "waits for b: Pool types; c: milestone 4; #7 for them/other#2"
        );
    }

    #[test]
    fn each_warning_has_its_text() {
        let plan = example();
        let text = |w: PlanWarning| warning_text(&plan, &w);
        assert_eq!(
            text(PlanWarning::Circle {
                milestones: vec![
                    known("my-app", 12, "Keys and roles"),
                    known("my-app", 14, "Faster lists"),
                ],
            }),
            "\"Keys and roles\" (my-app #12) and \"Faster lists\" (my-app #14) come after each \
             other in a circle; they are listed by number."
        );
        assert_eq!(
            text(PlanWarning::Circle {
                milestones: vec![known("my-app", 11, "1.4.1")],
            }),
            "\"1.4.1\" (my-app #11) comes after itself; the line isn't followed."
        );
        assert_eq!(
            text(PlanWarning::NotRegistered {
                repo: "my-app".to_string(),
                number: 14,
                url: "https://github.com/them/other/milestone/3".to_string(),
            }),
            "my-app \"Faster lists\": \"After: https://github.com/them/other/milestone/3\" \
             can't be read: them/other isn't registered here."
        );
        assert_eq!(
            text(PlanWarning::SyncRequestFailed {
                repo: "my-app".to_string(),
                error: "db locked".to_string(),
            }),
            "my-app: couldn't ask for a sync, so the data may stay old: db locked"
        );
        assert_eq!(
            render_warnings(&Plan {
                repos: vec![],
                warnings: vec![]
            }),
            ""
        );
    }
}
