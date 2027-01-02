use std::process::Command;

use rusqlite::Connection;

use super::manager::AgentManager;
use super::status::AgentRunStatus;
use crate::config::Config;
use crate::tickets::TicketSyncer;
use crate::worktree::WorktreeManager;

/// Prefix used for the parent run prompt when launching a PR review swarm.
pub const PR_REVIEW_SWARM_PROMPT_PREFIX: &str = "PR review swarm";

/// Run `git log --oneline -10` in `worktree_path` and return the commit lines.
///
/// Returns an empty `Vec` when git is unavailable, the directory is not a
/// repository, or the output contains invalid UTF-8.  Uses `from_utf8_lossy`
/// so partial output is never silently discarded.
fn git_recent_commits(worktree_path: &str) -> Vec<String> {
    Command::new("git")
        .args(["log", "--oneline", "-10"])
        .current_dir(worktree_path)
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| {
            String::from_utf8_lossy(&o.stdout)
                .lines()
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// Build a startup context block to prepend to the agent prompt.
///
/// Pulls worktree info, linked ticket, recent commits, and prior run summaries
/// from the database. Empty when there is nothing to say: an ephemeral run outside a git
/// repository.
pub fn build_startup_context(
    conn: &Connection,
    config: &Config,
    worktree_id: Option<&str>,
    current_run_id: &str,
    worktree_path: &str,
) -> String {
    let mut sections = Vec::new();

    // For ephemeral runs (no worktree), skip worktree-specific context
    let Some(wt_id) = worktree_id else {
        // Only the commits.
        let commit_lines = git_recent_commits(worktree_path);
        if !commit_lines.is_empty() {
            let formatted: Vec<String> = commit_lines.iter().map(|l| format!("- {l}")).collect();
            sections.push(format!("**Recent commits:**\n{}", formatted.join("\n")));
        }
        return sections.join("\n\n---\n\n");
    };

    // 1. Worktree branch
    let wt_mgr = WorktreeManager::new(conn, config);
    let worktree = wt_mgr.get_by_id(wt_id).ok();
    let branch = worktree.as_ref().map(|w| w.branch.clone());

    if let Some(ref branch) = branch {
        sections.push(format!("**Worktree:** {branch}"));
    }

    // 2. Linked ticket
    let ticket_info = worktree
        .as_ref()
        .and_then(|w| w.ticket_id.as_deref())
        .and_then(|tid| TicketSyncer::new(conn).get_by_id(tid).ok())
        .map(|t| (t.source_id, t.title));

    if let Some((source_id, title)) = ticket_info {
        sections.push(format!("**Ticket:** #{source_id} — {title}"));
    }

    // 3. Prior runs (excluding the current run being started)
    let mgr = AgentManager::new(conn);
    if let Ok(runs) = mgr.list_for_worktree(wt_id) {
        let prior_runs: Vec<_> = runs.iter().filter(|r| r.id != current_run_id).collect();

        // Prior run summary (from last completed or failed run)
        if let Some(last_run) = prior_runs
            .iter()
            .find(|r| r.status == AgentRunStatus::Completed || r.status == AgentRunStatus::Failed)
        {
            if let Some(ref result) = last_run.result_text {
                let truncated = crate::text_util::cap_with_suffix(result, 500, "…");
                sections.push(format!(
                    "**Prior run outcome ({}):** {}",
                    last_run.status, truncated
                ));
            }
        }
    }

    // 4. Recent commits via git log
    let commit_lines = git_recent_commits(worktree_path);
    if !commit_lines.is_empty() {
        let formatted: Vec<String> = commit_lines.iter().map(|l| format!("- {l}")).collect();
        sections.push(format!(
            "**Recent commits in this worktree:**\n{}",
            formatted.join("\n")
        ));
    }

    if sections.is_empty() {
        return String::new();
    }
    format!("## Session Context\n\n{}", sections.join("\n\n"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::manager::AgentManager;
    use crate::agent::status::{AgentRunStatus, StepStatus};
    use crate::config::Config;
    use crate::test_helpers::insert_test_plan_step;

    fn setup_conn() -> rusqlite::Connection {
        crate::agent::manager::setup_db()
    }

    #[test]
    fn test_build_startup_context_ephemeral_no_commits() {
        let conn = setup_conn();
        // Ephemeral run (no worktree_id). Use a non-git path so git_recent_commits
        // returns empty — nothing is left to say.
        let ctx = build_startup_context(&conn, &Config::default(), None, "run-1", "/tmp");
        assert_eq!(ctx, "");
        // No worktree/ticket sections for ephemeral runs.
        assert!(!ctx.contains("**Worktree:**"));
        assert!(!ctx.contains("**Ticket:**"));
    }

    #[test]
    fn test_build_startup_context_with_worktree_no_ticket() {
        let conn = setup_conn();
        let mgr = AgentManager::new(&conn);
        let run = mgr.create_run(Some("w1"), "initial prompt", None).unwrap();

        // "w1" is the test worktree with branch "feat/test" (from setup_db).
        let ctx = build_startup_context(&conn, &Config::default(), Some("w1"), &run.id, "/tmp");
        assert!(ctx.contains("**Worktree:** feat/test"));
        // No ticket linked in the test fixture.
        assert!(!ctx.contains("**Ticket:**"));
    }

    #[test]
    fn test_build_startup_context_includes_prior_run_outcome() {
        let conn = setup_conn();
        let mgr = AgentManager::new(&conn);

        // Create and complete a prior run.
        let prior = mgr.create_run(Some("w1"), "do the thing", None).unwrap();
        mgr.update_run_completed(
            &prior.id,
            None,
            Some("Prior run finished successfully."),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap();

        // Create a new (current) run.
        let current = mgr.create_run(Some("w1"), "follow-up", None).unwrap();
        assert_eq!(current.status, AgentRunStatus::Running);

        let ctx = build_startup_context(&conn, &Config::default(), Some("w1"), &current.id, "/tmp");
        assert!(
            ctx.contains("Prior run finished successfully."),
            "context must include prior run result"
        );
    }

    #[test]
    fn test_build_startup_context_excludes_current_run_from_prior() {
        let conn = setup_conn();
        let mgr = AgentManager::new(&conn);

        // Only one run exists — the current one. No prior run section should appear.
        let run = mgr.create_run(Some("w1"), "only run", None).unwrap();
        let ctx = build_startup_context(&conn, &Config::default(), Some("w1"), &run.id, "/tmp");
        assert!(
            !ctx.contains("**Prior run outcome"),
            "current run must not appear as prior"
        );
    }

    #[test]
    fn test_startup_context_includes_ticket() {
        let conn = setup_conn();

        // Insert a ticket and link it to worktree w1
        conn.execute(
            "INSERT INTO tickets (id, repo_id, source_type, source_id, title, body, state, labels, url, synced_at, raw_json) \
             VALUES ('t1', 'r1', 'github', '42', 'Fix payment bug', 'Description', 'open', '[]', '', '2024-01-01T00:00:00Z', '{}')",
            [],
        ).unwrap();
        conn.execute("UPDATE worktrees SET ticket_id = 't1' WHERE id = 'w1'", [])
            .unwrap();

        let mgr = AgentManager::new(&conn);
        let current = mgr.create_run(Some("w1"), "Fix it", None).unwrap();

        let ctx = build_startup_context(&conn, &Config::default(), Some("w1"), &current.id, "/tmp");
        assert!(ctx.contains("**Ticket:** #42 — Fix payment bug"));
    }

    #[test]
    fn test_startup_context_omits_prior_plan_steps() {
        let conn = setup_conn();
        let mgr = AgentManager::new(&conn);

        // A completed run from before 0.30.0, when runs still had a plan
        let prior = mgr.create_run(Some("w1"), "Prior work", None).unwrap();
        insert_test_plan_step(&conn, &prior.id, 0, "Read the code", StepStatus::Completed);
        insert_test_plan_step(
            &conn,
            &prior.id,
            1,
            "Implement feature",
            StepStatus::Pending,
        );
        mgr.update_run_completed(
            &prior.id,
            None,
            Some("All done"),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap();

        // Create current run
        let current = mgr.create_run(Some("w1"), "Continue work", None).unwrap();

        let ctx = build_startup_context(&conn, &Config::default(), Some("w1"), &current.id, "/tmp");
        assert!(!ctx.contains("Plan steps"), "{ctx}");
        assert!(!ctx.contains("Read the code"), "{ctx}");
        assert!(!ctx.contains("Implement feature"), "{ctx}");
        assert!(
            ctx.contains("**Prior run outcome (completed):** All done"),
            "{ctx}"
        );
    }

    #[test]
    fn test_startup_context_truncates_long_result() {
        let conn = setup_conn();
        let mgr = AgentManager::new(&conn);

        // Create a prior run with a very long result
        let prior = mgr.create_run(Some("w1"), "Prior task", None).unwrap();
        let long_result = "x".repeat(1000);
        mgr.update_run_completed(
            &prior.id,
            None,
            Some(&long_result),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap();

        let current = mgr.create_run(Some("w1"), "Next", None).unwrap();

        let ctx = build_startup_context(&conn, &Config::default(), Some("w1"), &current.id, "/tmp");
        assert!(ctx.contains("**Prior run outcome (completed):**"));
        // Should be truncated to 500 chars + ellipsis
        assert!(ctx.contains(&"x".repeat(500)));
        assert!(ctx.contains('…'));
        assert!(!ctx.contains(&"x".repeat(501)));
    }

    /// What would tell an agent that it can ask a person and wait for the answer. Spelled in
    /// pieces, so that a search of the sources for the marker finds only the test that an agent
    /// printing it goes on (#4829).
    const ASKS_TO_WAIT: [&str; 4] = [
        concat!("[NEEDS", "_"),
        "Feedback protocol",
        concat!("conductor_submit", "_agent"),
        "pause your run",
    ];

    fn tells_it_can_ask(text: &str) -> Option<&'static str> {
        ASKS_TO_WAIT.into_iter().find(|s| text.contains(s))
    }

    /// Every file under `dir`, recursively.
    fn files_under(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
        for entry in std::fs::read_dir(dir).unwrap_or_else(|e| panic!("{}: {e}", dir.display())) {
            let path = entry.unwrap().path();
            if path.is_dir() {
                files_under(&path, out);
            } else {
                out.push(path);
            }
        }
    }

    #[test]
    fn no_prompt_conductor_builds_tells_an_agent_it_can_ask_and_wait() {
        let conn = setup_conn();
        let mgr = AgentManager::new(&conn);

        // A prior run of the worktree with an answered question, as agents asked before 0.56.0.
        let prior = mgr.create_run(Some("w1"), "do the thing", None).unwrap();
        mgr.update_run_completed(
            &prior.id,
            None,
            Some("Prior run finished."),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap();
        conn.execute(
            "INSERT INTO feedback_requests (id, run_id, prompt, response, status, created_at, \
             responded_at, feedback_type) VALUES ('fb1', ?1, 'Which base?', 'main', 'responded', \
             '2026-12-30T10:00:00Z', '2026-12-30T10:01:00Z', 'text')",
            [&prior.id],
        )
        .unwrap();
        let current = mgr.create_run(Some("w1"), "follow-up", None).unwrap();

        // Outside a git repository: a commit subject may name the marker.
        let worktree =
            build_startup_context(&conn, &Config::default(), Some("w1"), &current.id, "/tmp");
        let ephemeral = build_startup_context(&conn, &Config::default(), None, "run-1", "/tmp");
        assert!(worktree.contains("Prior run finished."), "{worktree}");
        for ctx in [&worktree, &ephemeral] {
            assert_eq!(tells_it_can_ask(ctx), None, "{ctx}");
            assert!(!ctx.contains("Which base?"), "{ctx}");
        }

        // The prompts, agents and templates that conductor's workflows give agents.
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap();
        let mut files = Vec::new();
        for dir in [
            ".conductor/agents",
            ".conductor/prompts",
            "pipeline/base-overrides/prompts",
            "conductor-core/templates",
        ] {
            files_under(&root.join(dir), &mut files);
        }
        assert!(files.len() > 10, "{files:?}");
        for file in files {
            let Ok(text) = std::fs::read_to_string(&file) else {
                continue;
            };
            assert_eq!(tells_it_can_ask(&text), None, "{}", file.display());
        }
    }
}
