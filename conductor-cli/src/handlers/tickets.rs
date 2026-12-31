use std::io::{self, Write};
use std::ops::ControlFlow;

use anyhow::Result;
use rusqlite::Connection;

use conductor_core::agent::AgentManager;
use conductor_core::config::Config;
use conductor_core::repo::{Repo, RepoManager};
use conductor_core::tickets::{
    sync_repo_sources, LiveFetch, RepoTarget, SourceStep, SourceSync, TicketFetch, TicketSyncer,
};
use conductor_core::worktree::WorktreeManager;

use crate::commands::TicketCommands;
use crate::helpers::{resolve_ticket_arg, truncate_str};

/// The full sync of `repos` by the shared [`sync_repo_sources`], with a line for each source on
/// `out` (or `err` for a failure) as soon as it is done. A failure to list a repo's sources stops
/// the sync there and is the error.
fn sync_tickets(
    conn: &Connection,
    config: &Config,
    repos: &[Repo],
    fetch: &(impl TicketFetch + ?Sized),
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<()> {
    for r in repos {
        let mut listing_failed = None;
        let mut write_failed = None;
        let mut on_source = |sync: &SourceSync| {
            if let (SourceStep::ListSources, Err(e)) = (sync.step, &sync.result) {
                listing_failed = Some(e.clone());
                return ControlFlow::Break(());
            }
            if let Err(e) = write_source_sync(sync, &mut *out, &mut *err) {
                write_failed.get_or_insert(e);
            }
            ControlFlow::Continue(())
        };
        // Every outcome, errors included, reaches `on_source`, which records what stops the sync;
        // the `ControlFlow` it returns is only whether the loop was cut short.
        let _ = sync_repo_sources(
            conn,
            config,
            RepoTarget::from(r),
            fetch,
            &mut on_source,
            &mut Vec::new(),
        );
        if let Some(e) = listing_failed {
            anyhow::bail!(e);
        }
        if let Some(e) = write_failed {
            return Err(e.into());
        }
        // Ask the API server to sync the milestones too, so one a release closed leaves the apps
        // at once rather than after the 5-minute limit.
        if let Err(e) = conductor_core::milestones::request_sync_if_github(conn, &r.id) {
            writeln!(
                err,
                "  {} — warning: asking for a milestone sync failed: {e}",
                r.slug
            )?;
        }
    }
    Ok(())
}

/// The line of one source's sync: its counts on `out`, or its error on `err`.
fn write_source_sync(
    sync: &SourceSync,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> io::Result<()> {
    let slug = &sync.repo_slug;
    match (&sync.result, sync.step) {
        (Ok(c), _) => {
            let label = match sync.source_type.as_str() {
                "github" => "GitHub issues",
                "jira" => "Jira issues",
                other => other,
            };
            let mut line = format!("  {slug} — synced {} {label}", c.synced);
            if c.synced == 0 {
                line.push_str(" (no items matched — check issue source configuration)");
            }
            if c.closed > 0 {
                line.push_str(&format!(", {} marked closed", c.closed));
            }
            if c.merged > 0 {
                line.push_str(&format!(", {} worktrees merged", c.merged));
            }
            writeln!(out, "{line}")?;
            for w in &c.warnings {
                writeln!(err, "  {slug} — warning: {w}")?;
            }
            Ok(())
        }
        (Err(e), SourceStep::Sync) => writeln!(err, "  {slug} — sync failed: {e}"),
        (Err(e), _) => writeln!(err, "  {slug} — {e}"),
    }
}

pub fn handle_tickets(command: TicketCommands, conn: &Connection, config: &Config) -> Result<()> {
    match command {
        TicketCommands::Sync { repo } => {
            let repo_mgr = RepoManager::new(conn, config);
            let repos = if let Some(slug) = repo {
                vec![repo_mgr.get_by_slug(&slug)?]
            } else {
                repo_mgr.list()?
            };

            sync_tickets(
                conn,
                config,
                &repos,
                &LiveFetch,
                &mut io::stdout(),
                &mut io::stderr(),
            )?;
        }
        TicketCommands::List { repo } => {
            let repo_mgr = RepoManager::new(conn, config);
            let repo_id = if let Some(slug) = &repo {
                Some(repo_mgr.get_by_slug(slug)?.id)
            } else {
                None
            };

            let syncer = TicketSyncer::new(conn);
            let tickets = syncer.list(repo_id.as_deref())?;
            if tickets.is_empty() {
                println!("No tickets. Run `conductor tickets sync` first.");
            } else {
                for t in tickets {
                    println!(
                        "  {} #{} — {} [{}]",
                        t.source_type, t.source_id, t.title, t.state
                    );
                }
            }
        }
        TicketCommands::Link {
            ticket,
            repo,
            worktree,
        } => {
            let repo_mgr = RepoManager::new(conn, config);
            let r = repo_mgr.get_by_slug(&repo)?;

            let syncer = TicketSyncer::new(conn);
            let t = syncer
                .get_by_source_id(&r.id, &ticket)
                .map_err(|e| anyhow::anyhow!("Ticket not found: #{ticket}: {e}"))?;
            let ticket_id = t.id;

            let wt_mgr = WorktreeManager::new(conn, config);
            let wt = wt_mgr
                .get_by_slug_or_branch(&r.id, &worktree)
                .map_err(|e| anyhow::anyhow!("Worktree not found: {worktree}: {e}"))?;

            if wt.ticket_id.is_some() {
                anyhow::bail!("Worktree '{worktree}' already has a linked ticket");
            }

            let worktree_id = wt.id;

            let syncer = TicketSyncer::new(conn);
            syncer.link_to_worktree(&ticket_id, &worktree_id)?;
            println!("Linked ticket #{ticket} to worktree '{worktree}'");
        }
        TicketCommands::Delete {
            repo,
            source_type,
            source_id,
        } => {
            let repo_obj = RepoManager::new(conn, config).get_by_slug(&repo)?;
            let syncer = TicketSyncer::new(conn);
            syncer.delete_ticket(&repo_obj.id, &source_type, &source_id)?;
            println!(
                "Deleted ticket {}#{} from {}.",
                source_type, source_id, repo
            );
        }
        TicketCommands::Get {
            id: spec,
            repo,
            json,
            format,
        } => {
            let syncer = TicketSyncer::new(conn);
            let (ticket, repo_slug) =
                resolve_ticket_arg(conn, config, &spec, repo.as_deref(), "showing")?;

            let blockers = syncer.get_blocker_origins(&ticket.id)?;
            if json || format == "json" {
                let mut value = serde_json::to_value(&ticket)?;
                if let Some(obj) = value.as_object_mut() {
                    obj.insert("repo".to_string(), repo_slug.into());
                    obj.insert(
                        "blocked_by".to_string(),
                        serde_json::Value::Array(
                            blockers
                                .iter()
                                .map(|(b, origin)| {
                                    serde_json::json!({
                                        "source_id": b.source_id,
                                        "title": b.title,
                                        "state": b.state,
                                        "origin": origin,
                                    })
                                })
                                .collect(),
                        ),
                    );
                }
                println!("{}", serde_json::to_string_pretty(&value)?);
            } else {
                println!("ID:         {}", ticket.id);
                println!("Repo:       {repo_slug}");
                println!("Source:     {} #{}", ticket.source_type, ticket.source_id);
                println!("Title:      {}", ticket.title);
                println!("State:      {}", ticket.state);
                if !ticket.body.is_empty() {
                    println!("Body:       {}", truncate_str(&ticket.body, 200));
                }
                if !ticket.url.is_empty() {
                    println!("URL:        {}", ticket.url);
                }
                if let Some(ref a) = ticket.assignee {
                    println!("Assignee:   {a}");
                }
                if let Some(ref p) = ticket.priority {
                    println!("Priority:   {p}");
                }
                if !ticket.labels.is_empty() {
                    println!("Labels:     {}", ticket.labels);
                }
                if let Some(ref wf) = ticket.workflow {
                    println!("Workflow:   {wf}");
                }
                if let Some(ref am) = ticket.agent_map {
                    println!("Agent Map:  {am}");
                }
                for (b, origin) in &blockers {
                    println!(
                        "Blocked by: #{} {} [{}] ({})",
                        b.source_id,
                        truncate_str(&b.title, 60),
                        b.state,
                        origin
                    );
                }
            }
        }
        TicketCommands::Upsert {
            repo,
            source_type,
            source_id,
            title,
            state,
            body,
            url,
            labels,
            assignee,
            priority,
            workflow,
            agent_map,
            parent,
        } => {
            let repo_obj = RepoManager::new(conn, config).get_by_slug(&repo)?;

            let labels_vec: Vec<String> = labels
                .unwrap_or_default()
                .split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();

            let ticket_input = conductor_core::tickets::TicketInput {
                source_type: source_type.clone(),
                source_id: source_id.clone(),
                title,
                body,
                state,
                labels: labels_vec,
                label_details: vec![],
                assignee,
                priority,
                url,
                raw_json: None,
                blocked_by: vec![],
                children: vec![],
                parent,
                github_deps: None,
                issue_dates: None,
            };

            let syncer = TicketSyncer::new(conn);
            syncer.upsert_tickets(&repo_obj.id, &[ticket_input])?;

            // Apply workflow/agent_map routing if specified
            if workflow.is_some() || agent_map.is_some() {
                let ticket = syncer.get_by_source_id(&repo_obj.id, &source_id)?;
                syncer.update_ticket(
                    &ticket.id,
                    None,
                    workflow.as_deref(),
                    agent_map.as_deref(),
                )?;
            }
            println!(
                "Upserted ticket {}#{} into {}.",
                source_type, source_id, repo
            );
        }
        TicketCommands::Update {
            id,
            state,
            workflow,
            agent_map,
        } => {
            let syncer = TicketSyncer::new(conn);
            let _ticket = syncer.get_by_id(&id)?;

            syncer.update_ticket(
                &id,
                state.as_deref(),
                workflow.as_deref(),
                agent_map.as_deref(),
            )?;

            if let Some(ref new_state) = state {
                println!("Updated ticket {} state to '{}'.", id, new_state);
            }
            if let Some(ref w) = workflow {
                if w.is_empty() {
                    println!("Cleared ticket {} workflow.", id);
                } else {
                    println!("Set ticket {} workflow to '{}'.", id, w);
                }
            }
            if let Some(ref a) = agent_map {
                if a.is_empty() {
                    println!("Cleared ticket {} agent_map.", id);
                } else {
                    println!("Set ticket {} agent_map.", id);
                }
            }
        }
        TicketCommands::Stats { repo } => {
            let repo_mgr = RepoManager::new(conn, config);
            let repo_id = if let Some(slug) = &repo {
                Some(repo_mgr.get_by_slug(slug)?.id)
            } else {
                None
            };

            let syncer = TicketSyncer::new(conn);
            let tickets = syncer.list(repo_id.as_deref())?;
            let agent_mgr = AgentManager::new(conn);
            let totals = agent_mgr.totals_by_ticket_all()?;

            let mut found = false;
            for t in &tickets {
                if let Some(stats) = totals.get(&t.id) {
                    found = true;
                    let dur_secs = stats.total_duration_ms as f64 / 1000.0;
                    let mins = (dur_secs / 60.0) as i64;
                    let secs = (dur_secs % 60.0) as i64;
                    println!(
                        "  #{:<6} {:<40} {} turns  {}m{:02}s  ({} runs)",
                        t.source_id,
                        truncate_str(&t.title, 40),
                        stats.total_turns,
                        mins,
                        secs,
                        stats.total_runs,
                    );
                }
            }
            if !found {
                println!("No agent stats. Run agents on ticket-linked worktrees first.");
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use conductor_core::issue_source::IssueSourceManager;
    use conductor_core::test_helpers::{create_test_conn, make_ticket, StubTicketFetch};
    use conductor_core::tickets::SourceCounts;

    fn register(conn: &Connection, config: &Config, slug: &str, remote: &str) -> Repo {
        RepoManager::new(conn, config)
            .register(slug, &format!("/tmp/{slug}"), remote, None)
            .expect("register repo")
    }

    fn add_source(conn: &Connection, repo: &Repo, source_type: &str, config_json: &str) {
        IssueSourceManager::new(conn)
            .add(&repo.id, source_type, config_json, &repo.slug)
            .expect("add source");
    }

    #[test]
    fn a_full_sync_prints_a_line_per_source_as_before() {
        let conn = create_test_conn();
        let config = Config::default();
        // No stored source: synced from the GitHub repo of its remote.
        let a = register(&conn, &config, "repo-a", "https://github.com/acme/a.git");
        let b = register(&conn, &config, "repo-b", "https://github.com/acme/b.git");
        add_source(&conn, &b, "github", r#"{"owner":"acme","repo":"b"}"#);
        let c = register(&conn, &config, "repo-c", "https://github.com/acme/c.git");
        add_source(&conn, &c, "github", r#"{"owner":"acme","repo":"c"}"#);
        TicketSyncer::new(&conn)
            .upsert_tickets(
                &c.id,
                &[
                    make_ticket("1", "one"),
                    make_ticket("2", "two"),
                    make_ticket("3", "three"),
                ],
            )
            .unwrap();
        // A failing GitHub source, then a Jira source, which the stub answers with no tickets.
        let d = register(&conn, &config, "repo-d", "https://github.com/acme/d.git");
        add_source(&conn, &d, "github", r#"{"owner":"acme","repo":"broken"}"#);
        add_source(
            &conn,
            &d,
            "jira",
            r#"{"jql":"project = D","url":"https://acme.atlassian.net"}"#,
        );
        let fetch = StubTicketFetch::default()
            .with_tickets("acme/a", &["1", "2"])
            .with_tickets("acme/c", &["1"])
            .failing("acme/broken", "boom");

        let (mut out, mut err) = (Vec::new(), Vec::new());
        sync_tickets(&conn, &config, &[a, b, c, d], &fetch, &mut out, &mut err).unwrap();

        assert_eq!(
            String::from_utf8(out).unwrap(),
            "  repo-a — synced 2 GitHub issues\n\
             \x20 repo-b — synced 0 GitHub issues (no items matched — check issue source configuration)\n\
             \x20 repo-c — synced 1 GitHub issues, 2 marked closed\n\
             \x20 repo-d — synced 0 Jira issues (no items matched — check issue source configuration)\n"
        );
        assert_eq!(
            String::from_utf8(err).unwrap(),
            "  repo-d — sync failed: ticket sync error: boom\n"
        );
        assert_eq!(fetch.fetches(), 5);
    }

    fn built(
        source_type: &str,
        step: SourceStep,
        result: Result<SourceCounts, &str>,
    ) -> SourceSync {
        SourceSync {
            repo_id: "rx".into(),
            repo_slug: "repo-x".into(),
            source_type: source_type.into(),
            step,
            result: result.map_err(str::to_string),
        }
    }

    #[test]
    fn a_line_shows_worktrees_merged() {
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let counts = SourceCounts {
            synced: 3,
            added: 0,
            closed: 1,
            merged: 2,
            warnings: Vec::new(),
        };
        let jira = SourceCounts {
            synced: 4,
            ..counts.clone()
        };
        let unmerged = SourceCounts {
            merged: 0,
            ..counts.clone()
        };
        let syncs = [
            built("github", SourceStep::Sync, Ok(counts)),
            built("jira", SourceStep::Sync, Ok(jira)),
            built("linear", SourceStep::Sync, Ok(unmerged)),
            built(
                "vantage",
                SourceStep::BuildSource,
                Err("vantage was removed"),
            ),
            built("github", SourceStep::Sync, Err("ticket sync error: boom")),
        ];
        for sync in &syncs {
            write_source_sync(sync, &mut out, &mut err).unwrap();
        }
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "  repo-x — synced 3 GitHub issues, 1 marked closed, 2 worktrees merged\n\
             \x20 repo-x — synced 4 Jira issues, 1 marked closed, 2 worktrees merged\n\
             \x20 repo-x — synced 3 linear, 1 marked closed\n"
        );
        assert_eq!(
            String::from_utf8(err).unwrap(),
            "  repo-x — vantage was removed\n\
             \x20 repo-x — sync failed: ticket sync error: boom\n"
        );
    }

    #[test]
    fn a_line_shows_the_warnings_of_a_failed_cleanup_on_stderr() {
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let counts = SourceCounts {
            synced: 2,
            warnings: vec!["close_missing_tickets failed: boom".to_string()],
            ..Default::default()
        };
        let sync = built("github", SourceStep::Sync, Ok(counts));
        write_source_sync(&sync, &mut out, &mut err).unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "  repo-x — synced 2 GitHub issues\n"
        );
        assert_eq!(
            String::from_utf8(err).unwrap(),
            "  repo-x — warning: close_missing_tickets failed: boom\n"
        );
    }

    #[test]
    fn a_failed_source_listing_stops_the_sync() {
        let conn = create_test_conn();
        let config = Config::default();
        let a = register(&conn, &config, "repo-a", "https://github.com/acme/a.git");
        let b = register(&conn, &config, "repo-b", "https://github.com/acme/b.git");
        conn.execute_batch("DROP TABLE repo_issue_sources;")
            .unwrap();
        let fetch = StubTicketFetch::default().with_tickets("acme/b", &["1"]);

        let (mut out, mut err) = (Vec::new(), Vec::new());
        let e = sync_tickets(&conn, &config, &[a, b], &fetch, &mut out, &mut err).unwrap_err();
        assert!(
            e.to_string()
                .contains("listing issue sources of repo-a failed"),
            "{e}"
        );
        assert_eq!(fetch.fetches(), 0);
        assert!(out.is_empty());
        assert!(err.is_empty(), "the listing error is returned, not written");
    }
}
