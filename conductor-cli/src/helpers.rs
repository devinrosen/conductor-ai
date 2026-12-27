use std::io::{self, Write};
use std::process::{Child, Command};
use std::thread::JoinHandle;

use conductor_core::error::ConductorError;
use conductor_core::tickets::TicketInput;

/// A PR number from a bare number (`"123"`), a GitHub PR URL or `owner/repo#N`.
/// The CLI's `--pr` and MCP's `pr` argument both parse through here.
fn parse_pr_number(s: &str) -> Option<i64> {
    s.trim()
        .parse::<i64>()
        .ok()
        .or_else(|| conductor_core::github::parse_pr_number_from_url(s))
        .or_else(|| {
            conductor_core::workflow_ephemeral::parse_pr_ref(s)
                .ok()
                .and_then(|p| i64::try_from(p.number).ok())
        })
}

/// `parse_pr_number` with the one error message both surfaces show for a bad value.
pub(crate) fn parse_pr_arg(s: &str) -> Result<i64, String> {
    parse_pr_number(s).ok_or_else(|| {
        format!(
            "Invalid PR value '{s}': expected a PR number (e.g. \"123\"), \
             URL (e.g. \"https://github.com/owner/repo/pull/123\") or owner/repo#N"
        )
    })
}

/// The registered worktree of PR `pr_number` in `repo`: the PR's head branch
/// (from `gh`) looked up among the repo's worktrees. `workflow run <repo> --pr N`
/// and MCP's `conductor_run_workflow` both resolve a PR here, so they agree.
/// `create_hint` names how to create the missing worktree in the error.
pub(crate) fn resolve_pr_worktree(
    conn: &rusqlite::Connection,
    config: &conductor_core::config::Config,
    repo: &conductor_core::repo::Repo,
    pr_number: i64,
    create_hint: &str,
) -> anyhow::Result<conductor_core::worktree::Worktree> {
    let branch = conductor_core::github::get_pr_head_branch(&repo.remote_url, pr_number)?;
    match conductor_core::worktree::WorktreeManager::new(conn, config)
        .get_by_branch(&repo.id, &branch)
    {
        Ok(wt) => Ok(wt),
        Err(ConductorError::WorktreeNotFound { .. }) => Err(anyhow::anyhow!(
            "PR #{pr_number} (branch: {branch}) has no local worktree. \
             Create one with {create_hint} first."
        )),
        Err(e) => Err(e.into()),
    }
}

/// The registered repo `dir` belongs to: the repo of the worktree containing it, else the
/// repo whose main checkout contains it. `None` when `dir` is in neither.
pub(crate) fn repo_for_dir(
    conn: &rusqlite::Connection,
    config: &conductor_core::config::Config,
    dir: &std::path::Path,
) -> conductor_core::error::Result<Option<conductor_core::repo::Repo>> {
    let repo_mgr = conductor_core::repo::RepoManager::new(conn, config);
    match conductor_core::worktree::WorktreeManager::new(conn, config).find_by_cwd(dir)? {
        Some(wt) => repo_mgr.get_by_id(&wt.repo_id).map(Some),
        None => repo_mgr.find_by_path(dir),
    }
}

/// The registered worktree holding the current directory, with its repo. `None` outside
/// every registered worktree; a repo's main checkout doesn't count.
pub(crate) fn worktree_for_cwd(
    conn: &rusqlite::Connection,
    config: &conductor_core::config::Config,
) -> anyhow::Result<
    Option<(
        conductor_core::repo::Repo,
        conductor_core::worktree::Worktree,
    )>,
> {
    let dir = std::env::current_dir()?;
    let Some(wt) =
        conductor_core::worktree::WorktreeManager::new(conn, config).find_by_cwd(&dir)?
    else {
        return Ok(None);
    };
    let repo_mgr = conductor_core::repo::RepoManager::new(conn, config);
    Ok(Some((repo_mgr.get_by_id(&wt.repo_id)?, wt)))
}

/// A ticket from a CLI ticket spec: a ULID, `#N`, `N` (or another source ID) or
/// `<repo>#N`. The repo comes from the spec, then `repo_flag`, then (as a preference
/// only) the current directory. `tickets get` and `workflow run --ticket` share this.
/// Returns the ticket and its repo slug. When the match is outside the current
/// directory's repo, says so on stderr, using `verb` ("showing", "using").
pub(crate) fn resolve_ticket_arg(
    conn: &rusqlite::Connection,
    config: &conductor_core::config::Config,
    spec: &str,
    repo_flag: Option<&str>,
    verb: &str,
) -> anyhow::Result<(conductor_core::tickets::Ticket, String)> {
    let syncer = conductor_core::tickets::TicketSyncer::new(conn);
    let (spec_slug, id) = conductor_core::tickets::split_ticket_spec(spec);
    if let (Some(a), Some(b)) = (spec_slug, repo_flag) {
        if a != b {
            anyhow::bail!("'{spec}' names repo {a}, but --repo is {b}");
        }
    }
    let explicit_repo = match spec_slug.or(repo_flag) {
        Some(slug) => Some(conductor_core::repo::RepoManager::new(conn, config).get_by_slug(slug)?),
        None => None,
    };
    // Only a preference, so a failed lookup counts as "not in a repo".
    let cwd_repo = std::env::current_dir()
        .ok()
        .and_then(|dir| repo_for_dir(conn, config, &dir).ok().flatten());
    let ticket = syncer.resolve_any_repo(id, explicit_repo.as_ref(), cwd_repo.as_ref())?;
    let repo_slug = syncer.repo_slug(&ticket)?;

    // The current repo may just not be synced, so say the match is elsewhere. On
    // stderr, to keep stdout parseable. A ULID is exact and needs no note.
    if let (None, Some(cwd)) = (&explicit_repo, &cwd_repo) {
        if ticket.repo_id != cwd.id && ticket.id != id {
            eprintln!(
                "note: no ticket {id} in {}; {verb} {repo_slug}#{}",
                cwd.slug, ticket.source_id
            );
        }
    }
    Ok((ticket, repo_slug))
}

pub(crate) fn check_prerequisites() {
    let mut missing = Vec::new();
    if Command::new("gh").arg("--version").output().is_err() {
        missing.push("  - gh (GitHub CLI): https://cli.github.com");
    }
    if Command::new("tmux").arg("-V").output().is_err() {
        missing.push("  - tmux: https://github.com/tmux/tmux");
    }
    if Command::new("claude").arg("--version").output().is_err() {
        missing
            .push("  - claude (Claude Code CLI): https://docs.anthropic.com/en/docs/claude-code");
    }
    if !missing.is_empty() {
        eprintln!("conductor: missing prerequisites:\n{}", missing.join("\n"));
        eprintln!("Some commands may not work until these are resolved.\n");
    }
}

pub(crate) fn report_workflow_result(result: conductor_core::workflow::WorkflowResult) {
    let metrics = result
        .extensions
        .get::<conductor_core::workflow::LlmRunMetrics>();
    let total_turns = metrics.as_ref().and_then(|m| m.total_turns).unwrap_or(0);
    println!(
        "\nTotal: {} turns, {:.1}s",
        total_turns,
        result.total_duration_ms as f64 / 1000.0
    );
    if result.all_succeeded {
        println!("Workflow completed successfully.");
    } else if let Some(reason) = conductor_core::workflow::result_stop_reason(&result) {
        eprintln!("Workflow stopped: {reason}");
        std::process::exit(1);
    } else {
        eprintln!("Workflow finished with failures.");
        std::process::exit(1);
    }
}

pub(crate) fn truncate_str(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let truncated: String = s.chars().take(max.saturating_sub(3)).collect();
        format!("{truncated}...")
    }
}

/// Write `prompt` to `child`'s piped stdin and close it, so `claude -p` reads the
/// prompt without it being bounded by ARG_MAX.
///
/// The write runs on its own thread, so a child that produces output before it has
/// read all of its input can't deadlock against us. A child that exits without
/// reading everything is not an error here; its exit status and output say what
/// happened.
pub(crate) fn write_prompt_to_stdin(
    child: &mut Child,
    prompt: String,
) -> JoinHandle<io::Result<()>> {
    let stdin = child.stdin.take();
    std::thread::spawn(move || {
        let mut stdin = stdin.ok_or_else(|| io::Error::other("child stdin is not piped"))?;
        match stdin.write_all(prompt.as_bytes()) {
            Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(()),
            other => other,
        }
    })
}

/// Wait for a [`write_prompt_to_stdin`] thread and return its result.
pub(crate) fn join_prompt_writer(writer: JoinHandle<io::Result<()>>) -> io::Result<()> {
    writer
        .join()
        .unwrap_or_else(|_| Err(io::Error::other("prompt writer thread panicked")))
}

/// Launch `cmd` (a headless `claude`) isolated from the user's Claude setup when `enabled`:
/// no MCP servers, project settings only (no user plugins, user settings or user CLAUDE.md)
/// and no auto-memory (#3729). `CLAUDE_CONFIG_DIR`, `--model` and explicit `--plugin-dir`
/// arguments are the caller's and still apply.
pub(crate) fn apply_agent_isolation(cmd: &mut Command, enabled: bool) {
    if !enabled {
        return;
    }
    use conductor_core::pipeline::{AGENT_ISOLATION_ARGS, AGENT_ISOLATION_ENV};
    cmd.args(AGENT_ISOLATION_ARGS);
    cmd.env(AGENT_ISOLATION_ENV.0, AGENT_ISOLATION_ENV.1);
}

/// Read `path` and, if it is an internal conductor temp file
/// (`conductor-prompt-*.txt` in the system temp directory), delete it afterwards.
///
/// User-supplied files passed via `--prompt-file` are left untouched.
pub(crate) fn read_and_maybe_cleanup_prompt_file(path: &str) -> anyhow::Result<String> {
    use anyhow::Context;
    let content = std::fs::read_to_string(path)
        .with_context(|| format!("Failed to read prompt file: {path}"))?;
    let p = std::path::Path::new(path);
    if let Some(filename) = p.file_name().and_then(|f| f.to_str()) {
        if filename.starts_with("conductor-prompt-")
            && filename.ends_with(".txt")
            && p.parent() == Some(std::env::temp_dir().as_path())
        {
            let _ = std::fs::remove_file(path);
        }
    }
    Ok(content)
}

/// Sync issues for a single repo using the given fetch closure, printing results.
pub(crate) fn sync_repo(
    syncer: &conductor_core::tickets::TicketSyncer,
    repo_id: &str,
    repo_slug: &str,
    source_type: &str,
    label: &str,
    fetch: impl FnOnce() -> Result<Vec<TicketInput>, ConductorError>,
) {
    match fetch() {
        Ok(tickets) => {
            let synced_ids: Vec<&str> = tickets.iter().map(|t| t.source_id.as_str()).collect();
            match syncer.upsert_tickets(repo_id, &tickets) {
                Ok(count) => {
                    let closed = syncer
                        .close_missing_tickets(repo_id, source_type, &synced_ids)
                        .unwrap_or_else(|e| {
                            eprintln!("  {repo_slug} — warning: close_missing_tickets failed: {e}");
                            0
                        });
                    let merged = syncer
                        .mark_worktrees_for_closed_tickets(repo_id)
                        .unwrap_or_else(|e| {
                            eprintln!(
                                "  {repo_slug} — warning: mark_worktrees_for_closed_tickets failed: {e}"
                            );
                            0
                        });
                    print!("  {} — synced {count} {label}", repo_slug);
                    if count == 0 {
                        print!(" (no items matched — check issue source configuration)");
                    }
                    if closed > 0 {
                        print!(", {closed} marked closed");
                    }
                    if merged > 0 {
                        print!(", {merged} worktrees merged");
                    }
                    println!();
                }
                Err(e) => {
                    eprintln!("  {} — sync failed: {e}", repo_slug);
                }
            }
        }
        Err(e) => {
            eprintln!("  {} — sync failed: {e}", repo_slug);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        apply_agent_isolation, join_prompt_writer, parse_pr_arg,
        read_and_maybe_cleanup_prompt_file, truncate_str, write_prompt_to_stdin,
    };

    fn args_of(cmd: &std::process::Command) -> Vec<String> {
        cmd.get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    }

    fn env_of(cmd: &std::process::Command, key: &str) -> Option<Option<String>> {
        cmd.get_envs()
            .find(|(k, _)| *k == key)
            .map(|(_, v)| v.map(|v| v.to_string_lossy().into_owned()))
    }

    #[test]
    fn apply_agent_isolation_adds_the_flags_and_env_when_enabled() {
        let mut cmd = std::process::Command::new("claude");
        cmd.arg("-p");
        apply_agent_isolation(&mut cmd, true);
        cmd.arg("--model").arg("m").arg("--plugin-dir").arg("/p");
        assert_eq!(
            args_of(&cmd),
            [
                "-p",
                "--strict-mcp-config",
                "--setting-sources",
                "project",
                "--model",
                "m",
                "--plugin-dir",
                "/p"
            ]
        );
        assert_eq!(
            env_of(&cmd, "CLAUDE_CODE_DISABLE_AUTO_MEMORY"),
            Some(Some("1".to_string()))
        );
    }

    #[test]
    fn apply_agent_isolation_changes_nothing_when_disabled() {
        let mut cmd = std::process::Command::new("claude");
        cmd.arg("-p");
        apply_agent_isolation(&mut cmd, false);
        assert_eq!(args_of(&cmd), ["-p"]);
        assert_eq!(env_of(&cmd, "CLAUDE_CODE_DISABLE_AUTO_MEMORY"), None);
        assert_eq!(cmd.get_envs().count(), 0);
    }

    #[test]
    fn parse_pr_arg_accepts_number_url_and_owner_repo_ref() {
        assert_eq!(parse_pr_arg("123"), Ok(123));
        assert_eq!(parse_pr_arg(" 123 "), Ok(123));
        assert_eq!(
            parse_pr_arg("https://github.com/owner/repo/pull/77"),
            Ok(77)
        );
        assert_eq!(parse_pr_arg("owner/repo#45"), Ok(45));
    }

    #[test]
    fn parse_pr_arg_rejects_invalid_value_with_one_message() {
        let err = parse_pr_arg("abc").unwrap_err();
        assert!(err.contains("'abc'"), "{err}");
        assert!(err.contains("owner/repo#N"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn prompt_over_one_mib_reaches_child_stdin_intact() {
        use std::process::{Command, Stdio};

        let dir = tempfile::tempdir().unwrap();
        let received = dir.path().join("stdin.txt");
        let prompt = "0123456789abcdef".repeat(100_000);
        let mut child = Command::new("/bin/sh")
            .args(["-c", "cat > \"$1\"", "sh"])
            .arg(&received)
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let writer = write_prompt_to_stdin(&mut child, prompt.clone());
        assert!(child.wait().unwrap().success());
        join_prompt_writer(writer).unwrap();
        assert_eq!(std::fs::read_to_string(&received).unwrap(), prompt);
    }

    #[cfg(unix)]
    #[test]
    fn child_that_never_reads_stdin_is_not_a_write_error() {
        use std::process::{Command, Stdio};

        let mut child = Command::new("/bin/sh")
            .args(["-c", "exit 0"])
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let writer = write_prompt_to_stdin(&mut child, "x".repeat(2 * 1024 * 1024));
        child.wait().unwrap();
        join_prompt_writer(writer).unwrap();
    }

    #[test]
    fn internal_temp_file_is_deleted_after_read() {
        let tmp = std::env::temp_dir();
        let path = tmp.join("conductor-prompt-run-abc123.txt");
        std::fs::write(&path, "hello").unwrap();
        let content = read_and_maybe_cleanup_prompt_file(path.to_str().unwrap()).unwrap();
        assert_eq!(content, "hello");
        assert!(
            !path.exists(),
            "internal temp file should have been deleted"
        );
    }

    #[test]
    fn user_prompt_file_is_not_deleted_after_read() {
        let tmp = std::env::temp_dir();
        let path = tmp.join("my-custom-prompt.txt");
        std::fs::write(&path, "custom prompt").unwrap();
        let content = read_and_maybe_cleanup_prompt_file(path.to_str().unwrap()).unwrap();
        assert_eq!(content, "custom prompt");
        assert!(
            path.exists(),
            "user-provided prompt file should not be deleted"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn nonexistent_file_returns_error() {
        let result = read_and_maybe_cleanup_prompt_file(
            "/tmp/conductor-nonexistent-file-that-does-not-exist.txt",
        );
        assert!(result.is_err(), "expected Err for nonexistent file, got Ok");
    }

    /// A `conductor-prompt-*.txt` file that lives in a *subdirectory* of temp_dir
    /// must NOT be deleted — only files directly in temp_dir() qualify.
    #[test]
    fn conductor_prompt_file_in_subdir_is_not_deleted() {
        let subdir = std::env::temp_dir().join("conductor-test-subdir-guard");
        std::fs::create_dir_all(&subdir).unwrap();
        let path = subdir.join("conductor-prompt-run-guard-test.txt");
        std::fs::write(&path, "guarded content").unwrap();
        let content = read_and_maybe_cleanup_prompt_file(path.to_str().unwrap()).unwrap();
        assert_eq!(content, "guarded content");
        assert!(
            path.exists(),
            "conductor-prompt file in a subdirectory must not be deleted"
        );
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_dir(&subdir);
    }

    #[test]
    fn truncate_str_ascii() {
        assert_eq!(truncate_str("hello world", 11), "hello world");
        assert_eq!(truncate_str("hello world", 8), "hello...");
    }

    #[test]
    fn truncate_str_multibyte_no_panic() {
        // 5 two-byte chars = 10 bytes; truncating at char boundary must not panic
        let s = "ääääää"; // 6 chars, each 2 bytes
        let result = truncate_str(s, 5);
        assert!(result.ends_with("..."));
        // Should have 2 'ä' chars + "..."
        assert_eq!(result, "ää...");
    }

    #[test]
    fn truncate_str_emoji() {
        let s = "👋🌍🚀✨🎉";
        let result = truncate_str(s, 4);
        assert_eq!(result, "👋...");
    }
}

/// Read a file, or stdin for `-`. `what` names the text in the error ("the PR body").
pub(crate) fn read_input(path: &std::path::Path, what: &str) -> anyhow::Result<String> {
    use anyhow::Context;
    if path == std::path::Path::new("-") {
        let mut s = String::new();
        io::Read::read_to_string(&mut io::stdin(), &mut s)
            .with_context(|| format!("could not read {what} from stdin"))?;
        Ok(s)
    } else {
        std::fs::read_to_string(path)
            .with_context(|| format!("could not read {what} from {}", path.display()))
    }
}
