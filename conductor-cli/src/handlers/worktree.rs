use std::io::{BufRead, IsTerminal, Write};

use anyhow::Result;
use rusqlite::Connection;

use conductor_core::config::Config;
use conductor_core::error::ConductorError;
use conductor_core::worktree::{
    delete_worktree, ensure_safe_worktree_name, DeleteWorktree, Leftover, LeftoverReason,
    Leftovers, MergedCleanup, WorktreeAdoptOptions, WorktreeCreateOptions,
    WorktreeDeleteRefusalReason, WorktreeKey, WorktreeManager, WorktreeRemoval,
};

use crate::commands::WorktreeCommands;

pub fn handle_worktree(
    command: WorktreeCommands,
    conn: &Connection,
    config: &Config,
) -> Result<()> {
    // Reap stale worktrees before handling any worktree command, except the one that promises to
    // remove nothing.
    if !matches!(command, WorktreeCommands::Leftovers { .. }) {
        let wt_mgr = WorktreeManager::new(conn, config);
        if let Err(e) = wt_mgr.reap_stale_worktrees() {
            eprintln!("Warning: reap_stale_worktrees failed: {e}");
        }
    }
    match command {
        WorktreeCommands::Create {
            repo,
            name,
            from,
            from_pr,
            ticket,
            force,
        } => {
            // `create` checks this too; here it comes before the prompt below.
            ensure_safe_worktree_name(&name)?;

            let effective_from = from;

            let mgr = WorktreeManager::new(conn, config);

            // Run health check before creation (skip for --from-pr paths since
            // staleness is irrelevant; dirty check still applies).
            let (force_dirty, pre_health) = if force {
                (true, None)
            } else if from_pr.is_none() {
                let health = mgr.check_main_health(&repo, effective_from.as_deref())?;
                if health.is_dirty {
                    eprintln!("Warning: base branch has uncommitted changes:");
                    for f in &health.dirty_files {
                        eprintln!("  {f}");
                    }
                    eprint!("Proceed anyway? [y/N] ");
                    use std::io::BufRead;
                    let mut input = String::new();
                    std::io::stdin().lock().read_line(&mut input)?;
                    if !input.trim().eq_ignore_ascii_case("y") {
                        eprintln!("Aborted.");
                        return Ok(());
                    }
                    (true, None)
                } else {
                    if health.commits_behind > 0 {
                        eprintln!(
                            "Info: base branch is {} commit(s) behind origin (will fast-forward)",
                            health.commits_behind
                        );
                    }
                    (false, Some(health))
                }
            } else {
                (false, None)
            };

            let (wt, warnings) = mgr.create(
                &repo,
                &name,
                WorktreeCreateOptions {
                    from_branch: effective_from,
                    ticket_id: ticket,
                    from_pr,
                    force_dirty,
                    pre_health,
                    from_remote_base: false,
                },
            )?;

            for warning in &warnings {
                eprintln!("warning: {warning}");
            }
            println!("Created worktree: {} ({})", wt.slug, wt.branch);
            print_slug_and_path(&wt);
        }
        WorktreeCommands::List { repo } => {
            let mgr = WorktreeManager::new(conn, config);
            let worktrees = mgr.list(repo.as_deref(), false)?;
            if worktrees.is_empty() {
                println!("No worktrees.");
            } else {
                for wt in worktrees {
                    println!("  {}  {}  [{}]", wt.slug, wt.branch, wt.status);
                }
            }
        }
        WorktreeCommands::Delete {
            repo,
            name,
            discard_work,
        } => {
            let key = WorktreeKey::Slug {
                repo: &repo,
                slug: &name,
            };
            let wt = match delete_worktree(conn, config, key, DeleteWorktree { discard_work }) {
                Err(ConductorError::WorktreeDeleteRefused(refusal))
                    if refusal.reason == WorktreeDeleteRefusalReason::HasWork
                        && refusal.removal.is_some() =>
                {
                    let stdin = std::io::stdin();
                    let is_tty = stdin.is_terminal();
                    let removal = refusal.removal.as_ref().expect("checked above");
                    let agreed = confirm_discard(
                        is_tty,
                        removal,
                        &mut stdin.lock(),
                        &mut std::io::stderr(),
                    )?;
                    if !agreed {
                        if is_tty {
                            eprintln!("Nothing deleted.");
                        } else {
                            eprintln!("Error: {}", refusal.message_with("--discard-work"));
                        }
                        std::process::exit(
                            ConductorError::WorktreeDeleteRefused(refusal).exit_code(),
                        );
                    }
                    delete_worktree(conn, config, key, DeleteWorktree { discard_work: true })?
                }
                other => other?,
            };
            println!("Worktree {name} marked as {} ✓", wt.status);
        }
        WorktreeCommands::Purge { repo, name } => {
            let mgr = WorktreeManager::new(conn, config);
            let count = mgr.purge(&repo, name.as_deref())?;
            if count == 0 {
                println!("No completed worktrees to purge.");
            } else {
                println!("Purged {count} completed worktree record(s).");
            }
        }
        WorktreeCommands::Push { repo, name } => {
            let mgr = WorktreeManager::new(conn, config);
            let msg = mgr.push(&repo, &name)?;
            println!("{msg}");
        }
        WorktreeCommands::Pr { repo, name, draft } => {
            let mgr = WorktreeManager::new(conn, config);
            let url = mgr.create_pr(&repo, &name, draft)?;
            println!("PR created: {url}");
        }
        WorktreeCommands::SetModel { repo, name, model } => {
            let mgr = WorktreeManager::new(conn, config);
            mgr.set_model(&repo, &name, model.as_deref())?;
            match model {
                Some(m) => println!("Set model for {name} to: {m}"),
                None => {
                    println!("Cleared model override for {name} (will use global default)")
                }
            }
        }
        WorktreeCommands::Cleanup { repo } => {
            let mgr = WorktreeManager::new(conn, config);
            let outcome = mgr.cleanup_merged_worktrees(repo.as_deref())?;
            for line in cleanup_messages(&outcome) {
                println!("{line}");
            }
        }
        WorktreeCommands::Leftovers { repo, json } => {
            let mgr = WorktreeManager::new(conn, config);
            let found = mgr.leftovers(repo.as_deref())?;
            for e in &found.errors {
                eprintln!(
                    "warning: {}: its worktrees aren't listed, because its PRs couldn't be \
                     looked up: {}",
                    e.repo, e.error
                );
            }
            if json {
                println!("{}", serde_json::to_string_pretty(&found)?);
            } else {
                for line in leftover_lines(&found) {
                    println!("{line}");
                }
            }
        }
        WorktreeCommands::SetBaseBranch {
            repo,
            name,
            base_branch,
            rebase,
        } => {
            let mgr = WorktreeManager::new(conn, config);
            let outcome = mgr.set_base_branch(
                &repo,
                &name,
                base_branch.as_deref(),
                conductor_core::worktree::SetBaseBranchOptions { rebase },
            )?;
            match base_branch {
                Some(b) => println!("Base branch for {name} set to: {b}"),
                None => println!("Base branch for {name} cleared (will use repo default)"),
            }
            if let Some(warning) = outcome.warning() {
                eprintln!("{warning}");
            }
        }
        WorktreeCommands::Adopt {
            repo,
            path,
            branch,
            base_branch,
            ticket,
        } => {
            // Resolve the path relative to cwd if it is not absolute.
            let abs_path = {
                let p = std::path::Path::new(&path);
                if p.is_absolute() {
                    p.to_path_buf()
                } else {
                    std::env::current_dir()?.join(p)
                }
            };

            // Core resolves the ticket (ULID, issue number or source ID) in this repo.
            let mgr = WorktreeManager::new(conn, config);
            let wt = mgr.adopt(
                &repo,
                &abs_path,
                WorktreeAdoptOptions {
                    branch,
                    base_branch,
                    ticket_id: ticket,
                },
            )?;
            println!(
                "Adopted worktree '{}' (branch: {}) in repo '{}'",
                wt.slug, wt.branch, repo
            );
            print_slug_and_path(&wt);
        }
        WorktreeCommands::CreateStack {
            repo,
            root_branch,
            tickets,
        } => {
            if tickets.is_empty() {
                return Err(anyhow::anyhow!(
                    "--tickets must specify at least one ticket ID."
                ));
            }
            let mgr = WorktreeManager::new(conn, config);
            let results = mgr.create_from_dep_graph(&repo, &root_branch, &tickets)?;
            for (wt, warnings) in &results {
                for warning in warnings {
                    eprintln!("warning: {warning}");
                }
                println!("Created worktree: {} ({})", wt.slug, wt.branch);
                print_slug_and_path(wt);
            }
            println!("Stack of {} worktree(s) created.", results.len());
        }
    }
    Ok(())
}

/// Print the `Slug:` and `Path:` lines that end a create/adopt summary.
fn print_slug_and_path(wt: &conductor_core::worktree::Worktree) {
    println!("  Slug: {}", wt.slug);
    println!("  Path: {}", wt.path);
}

/// Lines printed by `worktree cleanup` for a cleanup outcome.
fn cleanup_messages(outcome: &MergedCleanup) -> Vec<String> {
    let mut lines = Vec::new();
    if outcome.cleaned == 0 && outcome.kept_for_active_run.is_empty() {
        lines.push("No merged worktrees found to clean up.".to_string());
    } else if outcome.cleaned > 0 {
        lines.push(format!(
            "Cleaned up {} merged worktree(s).",
            outcome.cleaned
        ));
    }
    for kept in &outcome.kept_for_active_run {
        lines.push(format!(
            "Kept {}: {}; it will be cleaned up after the run ends.",
            kept.branch, kept.reason
        ));
    }
    lines
}

/// How many commits of a leftover the text output names.
const COMMITS_SHOWN: usize = 5;

/// Lines printed by `worktree leftovers`.
fn leftover_lines(found: &Leftovers) -> Vec<String> {
    if found.leftovers.is_empty() {
        // With an error it isn't known that there are none.
        return match found.errors.is_empty() {
            true => vec!["No leftover worktrees.".to_string()],
            false => Vec::new(),
        };
    }
    let unknown = || "unknown".to_string();
    let mut lines = Vec::new();
    for l in &found.leftovers {
        lines.push(format!("{}/{}: {}", l.repo, l.worktree, reason_text(l)));
        lines.push(format!("  Path: {}", l.path));
        lines.push(format!("  Branch: {}", l.branch));
        if let Some(url) = &l.pr_url {
            lines.push(format!("  PR: {url}"));
        }
        let size = l.size_bytes.map_or_else(unknown, size_text);
        lines.push(format!("  Size: {size}"));
        let changed = l.last_changed.as_deref().unwrap_or("unknown");
        lines.push(format!("  Last changed: {changed}"));
        let files = l.uncommitted_files.map_or_else(unknown, |n| n.to_string());
        lines.push(format!("  Uncommitted files: {files}"));
        let commits = l.unpushed_commits.as_deref();
        let count = commits.map_or_else(unknown, |c| c.len().to_string());
        lines.push(format!("  Commits on no remote: {count}"));
        let commits = commits.unwrap_or_default();
        for commit in commits.iter().take(COMMITS_SHOWN) {
            let sha = commit.sha.get(..9).unwrap_or(&commit.sha);
            lines.push(format!("    {sha} {}", commit.subject));
        }
        if commits.len() > COMMITS_SHOWN {
            lines.push(format!("    and {} more", commits.len() - COMMITS_SHOWN));
        }
    }
    lines.push(format!(
        "{} leftover worktree(s). Remove one with `conductor worktree delete <repo> <name>`.",
        found.leftovers.len()
    ));
    lines
}

fn reason_text(l: &Leftover) -> String {
    let pr = l
        .pr_number
        .map_or_else(|| "its PR".to_string(), |n| format!("its PR #{n}"));
    match l.reason {
        LeftoverReason::MergedWithLocalWork => {
            let detail = l.detail.as_deref().unwrap_or("local work");
            format!("{pr} merged, but it has work that isn't in the PR ({detail})")
        }
        LeftoverReason::PrClosed => format!("{pr} was closed without a merge"),
        LeftoverReason::TicketClosed => {
            let ticket = l.ticket.as_deref().unwrap_or("unknown");
            format!("its ticket {ticket} is closed and it has no merged PR")
        }
        LeftoverReason::Idle => {
            "it has no ticket and no PR, and nothing changed in it for 14 days".to_string()
        }
    }
}

/// `bytes` in the largest unit it has at least one of.
fn size_text(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["KB", "MB", "GB", "TB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut size = bytes as f64 / 1024.0;
    let mut unit = 0;
    while size >= 1024.0 && unit + 1 < UNITS.len() {
        size /= 1024.0;
        unit += 1;
    }
    format!("{size:.1} {}", UNITS[unit])
}

/// Show on `err` the work a delete would lose and ask whether to lose it, reading the answer
/// from `input`. Only `y` agrees; `n`, Enter and the end of input don't. Without a terminal
/// (`is_tty` false) nobody can answer: it refuses without reading.
fn confirm_discard(
    is_tty: bool,
    removal: &WorktreeRemoval,
    input: &mut impl BufRead,
    err: &mut impl Write,
) -> std::io::Result<bool> {
    if !is_tty {
        return Ok(false);
    }
    writeln!(err, "{}:", removal.work_sentence())?;
    let listed = removal.unpushed_commits.as_deref().unwrap_or_default();
    for commit in listed {
        let short = commit.sha.get(..7).unwrap_or(&commit.sha);
        writeln!(err, "  {short} {}", commit.subject)?;
    }
    let more = removal
        .unpushed_commit_count
        .map_or(0, |n| n.saturating_sub(listed.len() as u64));
    if more > 0 {
        writeln!(err, "  and {more} more")?;
    }
    write!(err, "Delete it and lose them? [y/N] ")?;
    err.flush()?;
    let mut answer = String::new();
    input.read_line(&mut answer)?;
    Ok(answer.trim().eq_ignore_ascii_case("y"))
}

#[cfg(test)]
mod tests {
    use conductor_core::worktree::{
        Leftover, LeftoverReason, Leftovers, RepoError, SetBaseBranchOptions, UnpushedCommit,
        WorktreeManager,
    };

    #[test]
    fn test_set_base_branch_clear_succeeds() {
        let conn = conductor_core::test_helpers::setup_db();
        let config = conductor_core::config::Config::default();
        let mgr = WorktreeManager::new(&conn, &config);
        // Clearing (None) requires no git ops — always succeeds on a DB-only path.
        let result = mgr.set_base_branch(
            "test-repo",
            "feat-test",
            None,
            SetBaseBranchOptions::default(),
        );
        assert!(result.is_ok(), "clear should succeed: {result:?}");
    }

    #[test]
    fn test_set_base_branch_rejects_dash_branch() {
        let conn = conductor_core::test_helpers::setup_db();
        let config = conductor_core::config::Config::default();
        let mgr = WorktreeManager::new(&conn, &config);
        let result = mgr.set_base_branch(
            "test-repo",
            "feat-test",
            Some("--bad"),
            SetBaseBranchOptions::default(),
        );
        assert!(
            result.is_err(),
            "dash-prefixed branch name should be rejected: {result:?}"
        );
    }

    #[test]
    fn test_set_base_branch_rebase_flag_forwarded() {
        let conn = conductor_core::test_helpers::setup_db();
        let config = conductor_core::config::Config::default();
        let mgr = WorktreeManager::new(&conn, &config);
        // With rebase=true and a non-existent ref the ancestry check will error — the
        // important thing is the rebase path is reached (error is NOT the "pass rebase=true" hint).
        let result = mgr.set_base_branch(
            "test-repo",
            "feat-test",
            Some("release/v1"),
            SetBaseBranchOptions { rebase: true },
        );
        assert!(
            result.is_err(),
            "expected error for non-existent ref: {result:?}"
        );
        let msg = result.unwrap_err().to_string();
        assert!(
            !msg.contains("Pass rebase=true"),
            "rebase flag should be forwarded, not prompt user to set it: {msg}"
        );
    }

    fn kept(branch: &str) -> conductor_core::worktree::KeptWorktree {
        conductor_core::worktree::KeptWorktree {
            branch: branch.into(),
            reason: "workflow run wf1 (x) is running".into(),
        }
    }

    fn leftover(reason: LeftoverReason) -> Leftover {
        Leftover {
            repo: "app".into(),
            worktree: "feat-a".into(),
            branch: "feat/a".into(),
            path: "/ws/app/feat-a".into(),
            ticket: Some("42".into()),
            pr_number: Some(7),
            pr_url: Some("https://github.com/me/app/pull/7".into()),
            reason,
            detail: Some("2 path(s) with uncommitted changes".into()),
            size_bytes: Some(3 * 1024 * 1024 * 1024 / 2),
            uncommitted_files: Some(2),
            unpushed_commits: Some(
                (0..7)
                    .map(|n| UnpushedCommit {
                        sha: format!("{n}123456789abcdef"),
                        subject: format!("commit {n}"),
                    })
                    .collect(),
            ),
            last_changed: Some("2026-01-02T00:00:00+00:00".into()),
        }
    }

    #[test]
    fn a_leftover_shows_its_reason_size_files_and_commits() {
        let found = Leftovers {
            leftovers: vec![leftover(LeftoverReason::MergedWithLocalWork)],
            errors: vec![],
        };
        let text = super::leftover_lines(&found).join("\n");
        for part in [
            "app/feat-a: its PR #7 merged, but it has work that isn't in the PR (2 path(s)",
            "Path: /ws/app/feat-a",
            "Size: 1.5 GB",
            "Uncommitted files: 2",
            "Commits on no remote: 7",
            "    012345678 commit 0",
            "    and 2 more",
        ] {
            assert!(text.contains(part), "no {part:?} in:\n{text}");
        }
        assert!(!text.contains("commit 5"), "{text}");

        // The JSON has every commit.
        let json = serde_json::to_value(&found).unwrap();
        let entry = &json["leftovers"][0];
        assert_eq!(entry["reason"], "merged_with_local_work");
        assert_eq!(entry["unpushed_commits"].as_array().unwrap().len(), 7);
    }

    #[test]
    fn each_reason_has_its_text_and_an_unreadable_value_is_unknown() {
        let mut l = leftover(LeftoverReason::PrClosed);
        assert_eq!(
            super::reason_text(&l),
            "its PR #7 was closed without a merge"
        );
        l.reason = LeftoverReason::TicketClosed;
        assert!(super::reason_text(&l).starts_with("its ticket 42 is closed"));
        l.reason = LeftoverReason::Idle;
        assert!(super::reason_text(&l).contains("14 days"));

        l.size_bytes = None;
        l.uncommitted_files = None;
        l.unpushed_commits = None;
        let found = Leftovers {
            leftovers: vec![l],
            errors: vec![],
        };
        let text = super::leftover_lines(&found).join("\n");
        assert_eq!(text.matches(": unknown").count(), 3, "{text}");
    }

    #[test]
    fn no_leftovers_is_only_said_when_every_repo_was_looked_up() {
        let mut found = Leftovers::default();
        assert_eq!(super::leftover_lines(&found), ["No leftover worktrees."]);
        found.errors.push(RepoError {
            repo: "app".into(),
            error: "gh: HTTP 502".into(),
        });
        assert!(super::leftover_lines(&found).is_empty());
    }

    #[test]
    fn size_text_picks_the_unit() {
        assert_eq!(super::size_text(0), "0 B");
        assert_eq!(super::size_text(1536), "1.5 KB");
        assert_eq!(super::size_text(5 * 1024 * 1024), "5.0 MB");
    }

    /// Every other worktree command removes what is left of a merged worktree first.
    #[test]
    fn leftovers_doesnt_reap_stale_worktrees() {
        let conn = conductor_core::test_helpers::setup_db();
        let config = conductor_core::config::Config::default();
        let folder = tempfile::tempdir().unwrap();
        conn.execute(
            "UPDATE worktrees SET status = 'merged', path = ?1",
            [folder.path().to_str().unwrap()],
        )
        .unwrap();

        let command = crate::commands::WorktreeCommands::Leftovers {
            repo: None,
            json: true,
        };
        super::handle_worktree(command, &conn, &config).unwrap();

        assert!(folder.path().exists());
    }

    #[test]
    fn cleanup_messages_nothing_found() {
        assert_eq!(
            super::cleanup_messages(&super::MergedCleanup::default()),
            vec!["No merged worktrees found to clean up."]
        );
    }

    #[test]
    fn cleanup_messages_cleaned_only() {
        let o = super::MergedCleanup {
            cleaned: 2,
            kept_for_active_run: vec![],
        };
        assert_eq!(
            super::cleanup_messages(&o),
            vec!["Cleaned up 2 merged worktree(s)."]
        );
    }

    #[test]
    fn cleanup_messages_kept_only_and_mixed() {
        let o = super::MergedCleanup {
            cleaned: 0,
            kept_for_active_run: vec![kept("fix/a")],
        };
        let lines = super::cleanup_messages(&o);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].starts_with("Kept fix/a: workflow run wf1"));
        let o = super::MergedCleanup {
            cleaned: 1,
            kept_for_active_run: vec![kept("fix/a")],
        };
        let lines = super::cleanup_messages(&o);
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0], "Cleaned up 1 merged worktree(s).");
    }

    fn removal_with_work() -> conductor_core::worktree::WorktreeRemoval {
        conductor_core::worktree::WorktreeRemoval {
            worktree_id: "w1".into(),
            repo_slug: "my-app".into(),
            slug: "fix-41-login".into(),
            branch: "fix/41-login".into(),
            uncommitted_files: Some(2),
            unpushed_commits: Some(vec![UnpushedCommit {
                sha: "3f2a9c1d2e3f405162738495a6b7c8d9e0f1a2b3".into(),
                subject: "try another parser".into(),
            }]),
            unpushed_commit_count: Some(1),
            blockers: vec![],
        }
    }

    /// The answer to the prompt for `input`, and what it showed.
    fn answer(input: &str) -> (bool, String) {
        let mut shown = Vec::new();
        let agreed = super::confirm_discard(
            true,
            &removal_with_work(),
            &mut std::io::Cursor::new(input.as_bytes()),
            &mut shown,
        )
        .unwrap();
        (agreed, String::from_utf8(shown).unwrap())
    }

    #[test]
    fn the_prompt_lists_the_work_and_only_y_deletes() {
        let (agreed, shown) = answer("y\n");
        assert!(agreed);
        assert_eq!(
            shown,
            "fix-41-login has 2 uncommitted files and 1 commit that is on no remote:\n  \
             3f2a9c1 try another parser\nDelete it and lose them? [y/N] "
        );
        assert!(answer("Y\n").0);
        assert!(!answer("n\n").0, "n");
        assert!(!answer("\n").0, "Enter");
        assert!(!answer("").0, "the end of input");
        assert!(!answer("yes please\n").0);
    }

    /// A reader that fails the test when it is read.
    struct NeverRead;

    impl std::io::Read for NeverRead {
        fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
            panic!("read without a terminal");
        }
    }

    impl std::io::BufRead for NeverRead {
        fn fill_buf(&mut self) -> std::io::Result<&[u8]> {
            panic!("read without a terminal");
        }
        fn consume(&mut self, _: usize) {}
    }

    #[test]
    fn without_a_terminal_it_refuses_and_never_reads() {
        let mut shown = Vec::new();
        let agreed =
            super::confirm_discard(false, &removal_with_work(), &mut NeverRead, &mut shown)
                .unwrap();
        assert!(!agreed);
        assert!(shown.is_empty());
    }
}
