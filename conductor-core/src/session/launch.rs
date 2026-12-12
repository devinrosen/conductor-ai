//! Launch, resume or focus the interactive Claude Code session of a worktree, or of a repo's
//! main checkout (#3763), in tmux (RFC 021 §5, #3158).
//!
//! [`open_session`] is the single entry point behind `conductor session open`, the
//! `conductor_open_session` MCP tool, the TUI `C` key and conductor-web's
//! `POST /api/repos/{id}/sessions`. Everything that touches tmux goes through the [`Tmux`]
//! trait, so tests need neither tmux nor `claude`.

use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use rusqlite::Connection;
use serde::Serialize;

use crate::config::{conductor_dir, Config, RepoConfig};
use crate::error::{ConductorError, Result};
use crate::notify::repo_hooks::shell_quote;
use crate::repo::{Repo, RepoManager};
use crate::session::remote_link::SessionHandle;
use crate::tickets::{Ticket, TicketSyncer};
use crate::worktree::{Worktree, WorktreeManager};

/// Default opener for a fresh session on a worktree with a linked ticket.
pub const DEFAULT_OPENER_TEMPLATE: &str = "Work on {{key}} ({{title}}). You are in its conductor \
worktree on branch {{branch}}, cut from {{base}}. Read the ticket in {{source}} first: {{url}}. \
Follow this repo's CLAUDE.md, including what it says to do with the ticket when work starts, \
then investigate and fix it.";

/// How long to wait after launching before checking that claude is still running.
const POST_LAUNCH_SETTLE: Duration = Duration::from_millis(1500);

/// What to do with the user's tmux client once a session is located or launched.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FocusMode {
    /// Switch the current tmux client to the session's pane.
    Switch,
    /// Never touch focus; only report the attach command.
    Report,
}

impl FocusMode {
    /// `Switch` when running inside tmux (`$TMUX` set), otherwise `Report`.
    pub fn from_env() -> Self {
        if std::env::var_os("TMUX").is_some() {
            Self::Switch
        } else {
            Self::Report
        }
    }
}

/// Trim a prompt and drop it when blank.
pub fn normalize_prompt(prompt: Option<&str>) -> Option<String> {
    prompt
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(str::to_string)
}

/// Resolve the explicit start prompt: `prompt_file` (`-` reads `stdin`) wins over `prompt`.
/// The result is trimmed; blank prompts become `None`.
pub fn resolve_prompt(
    prompt: Option<&str>,
    prompt_file: Option<&str>,
    stdin: &mut impl std::io::Read,
) -> Result<Option<String>> {
    let raw = match prompt_file {
        Some("-") => {
            let mut buf = String::new();
            stdin.read_to_string(&mut buf).map_err(|e| {
                ConductorError::InvalidInput(format!("reading prompt from stdin: {e}"))
            })?;
            Some(buf)
        }
        Some(path) => Some(std::fs::read_to_string(path).map_err(|e| {
            ConductorError::InvalidInput(format!("reading prompt file {path}: {e}"))
        })?),
        None => prompt.map(str::to_string),
    };
    Ok(normalize_prompt(raw.as_deref()))
}

/// The repo-level template when set, otherwise the global one.
fn resolve_template<'a>(repo: Option<&'a str>, global: Option<&'a str>) -> Option<&'a str> {
    repo.or(global)
}

#[derive(Debug, Clone)]
pub struct OpenSessionRequest {
    pub repo_slug: String,
    /// Worktree slug or branch name; `None` opens the repo's main checkout (`local_path`).
    pub worktree_slug: Option<String>,
    /// Skip resuming the newest past session.
    pub new_session: bool,
    /// Explicit start prompt; overrides every generated one.
    pub prompt: Option<String>,
    /// Explicit tmux window name.
    pub window: Option<String>,
    pub focus: FocusMode,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LaunchMode {
    New,
    Resume { session_id: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum OpenSessionOutcome {
    /// A live session already exists; its pane was located (and focused when asked).
    Focused {
        run_id: String,
        pane: String,
        window_target: String,
        switched: bool,
        attach_command: String,
    },
    /// A live session exists but has no tmux pane to focus (started outside tmux).
    LiveNoPane { run_id: String },
    /// A new window was opened.
    Launched {
        mode: LaunchMode,
        tmux_session: String,
        window: String,
        pane_id: String,
        cwd: String,
        created_session: bool,
        attach_command: String,
        prompt_used: bool,
        switched: bool,
    },
}

impl OpenSessionOutcome {
    /// Summary plus, when the client was not switched, the attach command.
    pub fn human_text(&self) -> String {
        let mut text = self.summary();
        if !self.switched() {
            if let Some(cmd) = self.attach_command() {
                text.push_str(&format!("\nAttach with: {cmd}"));
            }
        }
        text
    }

    /// One-line human summary, shared by the CLI and the MCP tool.
    pub fn summary(&self) -> String {
        match self {
            Self::Focused {
                window_target,
                switched,
                ..
            } => {
                if *switched {
                    format!("Focused live session at {window_target}")
                } else {
                    format!("Session is already live at {window_target}")
                }
            }
            Self::LiveNoPane { run_id } => format!(
                "A live session already exists (run {run_id}) but it did not start in tmux, so there is no pane to focus"
            ),
            Self::Launched {
                mode,
                tmux_session,
                window,
                created_session,
                ..
            } => {
                let how = match mode {
                    LaunchMode::New => "new session".to_string(),
                    LaunchMode::Resume { session_id } => format!("resume {session_id}"),
                };
                let mut s = format!("Launched {window} in {tmux_session} ({how})");
                if *created_session {
                    s.push_str(&format!(
                        ". Created tmux session '{tmux_session}'; attach with: tmux attach -t {}",
                        shell_quote_if_needed(tmux_session)
                    ));
                }
                s
            }
        }
    }

    /// The command that attaches to the session's window, when there is one.
    pub fn attach_command(&self) -> Option<&str> {
        match self {
            Self::Focused { attach_command, .. } | Self::Launched { attach_command, .. } => {
                Some(attach_command)
            }
            Self::LiveNoPane { .. } => None,
        }
    }

    /// True when the user's tmux client was switched to the session.
    pub fn switched(&self) -> bool {
        match self {
            Self::Focused { switched, .. } | Self::Launched { switched, .. } => *switched,
            Self::LiveNoPane { .. } => false,
        }
    }

    /// The handle of the process this outcome is about, or `None` when it is unknown. A
    /// launched session is running by now, so failing to read its pane's pid is not an error.
    pub fn session_handle(
        &self,
        conn: &Connection,
        tmux: &dyn Tmux,
    ) -> Result<Option<SessionHandle>> {
        let pid = match self {
            Self::Focused { run_id, .. } | Self::LiveNoPane { run_id } => {
                interactive_run(conn, run_id)?
                    .and_then(|r| r.subprocess_pid)
                    .and_then(|p| u32::try_from(p).ok())
            }
            Self::Launched { pane_id, .. } => tmux.pane_pid(pane_id).unwrap_or_else(|e| {
                tracing::warn!(pane = %pane_id, error = %e, "could not read the session's pid");
                None
            }),
        };
        Ok(pid.map(SessionHandle::for_pid))
    }
}

// ---------------------------------------------------------------------------
// tmux seam
// ---------------------------------------------------------------------------

/// A thin seam over the `tmux` binary.
pub trait Tmux {
    fn has_session(&self, name: &str) -> Result<bool>;
    /// Create the session detached with `argv` as its first window; returns the pane id.
    fn new_session_detached(
        &self,
        session: &str,
        window: &str,
        cwd: &str,
        env: &[(String, String)],
        argv: &[String],
    ) -> Result<String>;
    /// Add a detached window to an existing session; returns the pane id.
    fn new_window_detached(
        &self,
        session: &str,
        window: &str,
        cwd: &str,
        env: &[(String, String)],
        argv: &[String],
    ) -> Result<String>;
    fn window_exists(&self, session: &str, window: &str) -> Result<bool>;
    /// `(session_name, window_index)` of a pane, or `None` when the pane is gone.
    fn pane_target(&self, pane: &str) -> Result<Option<(String, String)>>;
    /// Switch the current client to `pane`'s window and select the pane.
    fn switch_to(&self, pane: &str) -> Result<()>;
    fn pane_alive(&self, pane: &str) -> Result<bool>;
    /// PID of the process running in `pane`, when tmux reports one.
    fn pane_pid(&self, pane: &str) -> Result<Option<u32>>;
}

/// [`Tmux`] backed by the real `tmux` binary.
pub struct RealTmux;

impl RealTmux {
    fn run(args: &[&str]) -> Result<std::process::Output> {
        // `-u`: without a UTF-8 locale (launchd, cron) tmux replaces control and non-ASCII
        // characters in its output with `_`, so names would come back wrong (#3777).
        Command::new("tmux")
            .arg("-u")
            .args(args)
            .output()
            .map_err(|e| {
                if e.kind() == std::io::ErrorKind::NotFound {
                    ConductorError::InvalidInput("tmux is not installed or not on PATH".into())
                } else {
                    ConductorError::Io(e)
                }
            })
    }

    fn run_ok(args: &[&str]) -> Result<String> {
        let out = Self::run(args)?;
        if out.status.success() {
            Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
        } else {
            Err(ConductorError::Agent(format!(
                "tmux {} failed: {} (tmux 3.2 or later is required)",
                args.first().copied().unwrap_or(""),
                String::from_utf8_lossy(&out.stderr).trim()
            )))
        }
    }

    /// The arguments that create a detached session or window. Only the `-c` value is escaped
    /// for tmux ([`tmux_start_dir`]); callers pass and report the raw path.
    fn create_args(
        verb: &str,
        target_flag: &str,
        target: &str,
        window: &str,
        cwd: &str,
        env: &[(String, String)],
        argv: &[String],
    ) -> Vec<String> {
        let mut args: Vec<String> = vec![
            verb.into(),
            "-d".into(),
            target_flag.into(),
            target.into(),
            "-n".into(),
            window.into(),
            "-c".into(),
            tmux_start_dir(cwd),
        ];
        for (k, v) in env {
            args.push("-e".into());
            args.push(format!("{k}={v}"));
        }
        args.extend(["-P".into(), "-F".into(), "#{pane_id}".into(), "--".into()]);
        args.extend(argv.iter().cloned());
        args
    }

    fn create(
        verb: &str,
        target_flag: &str,
        target: &str,
        window: &str,
        cwd: &str,
        env: &[(String, String)],
        argv: &[String],
    ) -> Result<String> {
        let args = Self::create_args(verb, target_flag, target, window, cwd, env, argv);
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        Self::run_ok(&refs)
    }
}

impl Tmux for RealTmux {
    fn has_session(&self, name: &str) -> Result<bool> {
        Ok(Self::run(&["has-session", "-t", &format!("={name}")])?
            .status
            .success())
    }

    fn new_session_detached(
        &self,
        session: &str,
        window: &str,
        cwd: &str,
        env: &[(String, String)],
        argv: &[String],
    ) -> Result<String> {
        Self::create("new-session", "-s", session, window, cwd, env, argv)
    }

    fn new_window_detached(
        &self,
        session: &str,
        window: &str,
        cwd: &str,
        env: &[(String, String)],
        argv: &[String],
    ) -> Result<String> {
        Self::create(
            "new-window",
            "-t",
            &format!("={session}:"),
            window,
            cwd,
            env,
            argv,
        )
    }

    fn window_exists(&self, session: &str, window: &str) -> Result<bool> {
        let out = Self::run_ok(&[
            "list-windows",
            "-t",
            &format!("={session}:"),
            "-F",
            "#{window_name}",
        ])?;
        Ok(out.lines().any(|l| l == window))
    }

    fn pane_target(&self, pane: &str) -> Result<Option<(String, String)>> {
        let out = Self::run(&[
            "display-message",
            "-p",
            "-t",
            pane,
            "#{window_index} #{session_name}",
        ])?;
        if !out.status.success() {
            return Ok(None);
        }
        Ok(parse_pane_target(&String::from_utf8_lossy(&out.stdout)))
    }

    fn switch_to(&self, pane: &str) -> Result<()> {
        // `switch-client -t <pane>` switches session and selects the window and pane.
        Self::run_ok(&["switch-client", "-t", pane]).map(|_| ())
    }

    fn pane_alive(&self, pane: &str) -> Result<bool> {
        let out = Self::run(&["display-message", "-p", "-t", pane, "#{pane_dead}"])?;
        Ok(out.status.success() && String::from_utf8_lossy(&out.stdout).trim() == "0")
    }

    fn pane_pid(&self, pane: &str) -> Result<Option<u32>> {
        let out = Self::run(&["display-message", "-p", "-t", pane, "#{pane_pid}"])?;
        if !out.status.success() {
            return Ok(None);
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim().parse().ok())
    }
}

// ---------------------------------------------------------------------------
// Pure helpers
// ---------------------------------------------------------------------------

/// Parse `#{window_index} #{session_name}` into `(session_name, window_index)`.
///
/// The index comes first because it never contains a space, while a session name can. tmux
/// exits 0 and prints empty values for a pane that doesn't exist, so an empty or non-numeric
/// index means the pane is missing.
fn parse_pane_target(out: &str) -> Option<(String, String)> {
    let (index, session) = out.trim_end_matches(['\r', '\n']).split_once(' ')?;
    let numeric = !index.is_empty() && index.bytes().all(|b| b.is_ascii_digit());
    (numeric && !session.is_empty()).then(|| (session.to_string(), index.to_string()))
}

/// The columns of an interactive `agent_runs` row the launcher needs.
#[derive(Debug, Clone)]
pub struct InteractiveRunRow {
    pub id: String,
    pub session_id: Option<String>,
    pub status: String,
    pub subprocess_pid: Option<i64>,
    pub subprocess_started_at: Option<String>,
    pub started_at: String,
    pub tmux_pane: Option<String>,
}

/// Interactive runs matching `filter` (a `WHERE` fragment over `agent_runs` with one `?1`
/// parameter), most recent activity first.
///
/// The single place that owns the interactive-row SELECT, its row mapping and its ordering, so
/// every "which row owns this" question agrees. A resumed session reopens its existing row and
/// `started_at` keeps its original value, so order by the latest of end / idle / start.
fn interactive_rows_where(
    conn: &Connection,
    filter: &str,
    param: &str,
) -> Result<Vec<InteractiveRunRow>> {
    let sql = format!(
        "SELECT id, session_id, status, subprocess_pid, subprocess_started_at, started_at, tmux_pane \
         FROM agent_runs WHERE {filter} AND runtime = 'interactive' \
         ORDER BY COALESCE(ended_at, idle_since, started_at) DESC, id DESC"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt
        .query_map([param], |r| {
            Ok(InteractiveRunRow {
                id: r.get(0)?,
                session_id: r.get(1)?,
                status: r.get(2)?,
                subprocess_pid: r.get(3)?,
                subprocess_started_at: r.get(4)?,
                started_at: r.get(5)?,
                tmux_pane: r.get(6)?,
            })
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// Interactive runs for a worktree, most recent activity first.
pub fn interactive_runs_for_worktree(
    conn: &Connection,
    worktree_id: &str,
) -> Result<Vec<InteractiveRunRow>> {
    interactive_rows_where(conn, "worktree_id = ?1", worktree_id)
}

/// Interactive runs in a repo's main checkout, most recent activity first. The session hook
/// records them with the repo and no worktree.
pub fn interactive_runs_for_main_checkout(
    conn: &Connection,
    repo_id: &str,
) -> Result<Vec<InteractiveRunRow>> {
    interactive_rows_where(conn, "repo_id = ?1 AND worktree_id IS NULL", repo_id)
}

/// Interactive runs holding Claude session `session_id`, most recent activity first.
pub fn interactive_runs_for_session(
    conn: &Connection,
    session_id: &str,
) -> Result<Vec<InteractiveRunRow>> {
    interactive_rows_where(conn, "session_id = ?1", session_id)
}

/// The interactive run `run_id`, or `None` when there is no such row.
fn interactive_run(conn: &Connection, run_id: &str) -> Result<Option<InteractiveRunRow>> {
    Ok(interactive_rows_where(conn, "id = ?1", run_id)?
        .into_iter()
        .next())
}

pub(crate) fn is_live_status(status: &str) -> bool {
    matches!(status, "running" | "waiting_for_feedback" | "idle")
}

/// The first (newest) row in a live status whose process `is_alive` accepts.
pub fn find_live<'a>(
    rows: &'a [InteractiveRunRow],
    is_alive: &dyn Fn(&InteractiveRunRow) -> bool,
) -> Option<&'a InteractiveRunRow> {
    rows.iter()
        .find(|r| is_live_status(&r.status) && is_alive(r))
}

/// Real liveness: the PID exists and was not recycled by another process.
pub fn process_is_alive(row: &InteractiveRunRow) -> bool {
    let Some(pid) = row.subprocess_pid.and_then(|p| u32::try_from(p).ok()) else {
        return false;
    };
    if !crate::process_utils::pid_is_alive(pid) {
        return false;
    }
    let started = row
        .subprocess_started_at
        .as_deref()
        .unwrap_or(&row.started_at);
    !crate::process_utils::pid_was_recycled(pid, started)
}

/// The newest row's `session_id`, for `claude --resume`.
pub fn newest_session_id(rows: &[InteractiveRunRow]) -> Option<String> {
    rows.iter()
        .filter_map(|r| r.session_id.as_deref())
        .find(|s| !s.is_empty())
        .map(str::to_string)
}

/// The one character set conductor allows in a tmux window name. tmux format-expands `-n`
/// (`#(…)` runs a shell command), reads `.` and `:` as target separators, and the name is also
/// part of the attach command a user pastes into a shell.
fn is_window_name_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || c == '-'
}

/// Refuse a requested window name with a character outside that set, for a front end that
/// rejects such a name rather than have [`sanitize_window_name`] rewrite it.
pub fn ensure_safe_window_name(name: &str) -> Result<()> {
    if name.chars().all(is_window_name_char) {
        Ok(())
    } else {
        Err(ConductorError::InvalidInput(
            "window may only contain ASCII letters, digits, '_' and '-'".into(),
        ))
    }
}

/// Every window name conductor gives tmux goes through this: other characters become `-`, and a
/// name with nothing left of its own becomes `claude`.
pub(crate) fn sanitize_window_name(name: &str) -> String {
    if !name.chars().any(is_window_name_char) {
        return "claude".to_string();
    }
    name.chars()
        .map(|c| if is_window_name_char(c) { c } else { '-' })
        .collect()
}

/// Escape `path` for tmux's `-c` (start directory), which tmux format-expands like `-n`: an
/// unescaped `#(…)`, `#{…}` or `#S` in a path opens the wrong directory, and `#(…)` is tmux's
/// syntax for running a shell command (#3773).
///
/// Each run of `#` is doubled, except one directly before `[`: tmux keeps `##[` as it is (it
/// starts an inline style), so doubling there would change the path. A final `;` becomes `\;`,
/// because tmux reads an argument's trailing `;` as a command separator.
pub fn tmux_start_dir(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    let mut rest = path;
    while let Some(start) = rest.find('#') {
        out.push_str(&rest[..start]);
        let tail = rest[start..].trim_start_matches('#');
        let hashes = &rest[start..rest.len() - tail.len()];
        out.push_str(hashes);
        if !tail.starts_with('[') {
            out.push_str(hashes);
        }
        rest = tail;
    }
    out.push_str(rest);
    if out.ends_with(';') {
        out.insert(out.len() - 1, '\\');
    }
    out
}

/// tmux window name: the ticket key lowercased (`mob-367`, `<repo>-<n>` for GitHub),
/// or the worktree slug when no ticket is linked.
pub fn window_name(ticket: Option<&Ticket>, repo_slug: &str, worktree_slug: &str) -> String {
    let raw = match ticket {
        Some(t) => match t.source_type.as_str() {
            "github" => format!("{repo_slug}-{}", t.source_id),
            "jira" => t.source_id.to_lowercase(),
            other => format!("{other}-{}", t.source_id).to_lowercase(),
        },
        None => worktree_slug.to_string(),
    };
    sanitize_window_name(&raw)
}

fn ticket_key(t: &Ticket) -> String {
    match t.source_type.as_str() {
        "github" => format!("#{}", t.source_id),
        _ => t.source_id.clone(),
    }
}

fn ticket_source_label(t: &Ticket) -> String {
    match t.source_type.as_str() {
        "github" => "GitHub".to_string(),
        "jira" => "Jira".to_string(),
        other => other.to_string(),
    }
}

/// Replace `{{name}}` placeholders. Unknown placeholders are left as written.
pub fn render_template(template: &str, vars: &[(&str, String)]) -> String {
    let mut out = template.to_string();
    for (k, v) in vars {
        out = out.replace(&format!("{{{{{k}}}}}"), v);
    }
    out
}

/// Context a start-prompt template can use.
pub struct PromptContext<'a> {
    pub ticket: Option<&'a Ticket>,
    pub worktree: &'a Worktree,
    pub repo_default_branch: &'a str,
}

/// The start prompt, if any.
///
/// An explicit prompt always wins. Resuming uses `resume_template` when set, otherwise no
/// prompt. A fresh session with a linked ticket gets the opener; without a ticket, none.
pub fn start_prompt(
    explicit: Option<&str>,
    resuming: bool,
    opener_template: Option<&str>,
    resume_template: Option<&str>,
    ctx: &PromptContext<'_>,
) -> Option<String> {
    if let Some(p) = normalize_prompt(explicit) {
        return Some(p);
    }
    let template = if resuming {
        resume_template?
    } else {
        ctx.ticket?;
        opener_template.unwrap_or(DEFAULT_OPENER_TEMPLATE)
    };
    let mut vars: Vec<(&str, String)> = vec![
        ("branch", ctx.worktree.branch.clone()),
        (
            "base",
            ctx.worktree.effective_base(ctx.repo_default_branch).into(),
        ),
        ("worktree_path", ctx.worktree.path.clone()),
    ];
    if let Some(t) = ctx.ticket {
        vars.push(("key", ticket_key(t)));
        vars.push(("title", t.title.clone()));
        vars.push(("url", t.url.clone()));
        vars.push(("source", ticket_source_label(t)));
    }
    Some(render_template(template, &vars))
}

/// Which conversation a launched `claude` has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionStart<'a> {
    /// A new session, shown under `name` in Claude's session lists.
    New { name: &'a str },
    /// The past session with this id, which keeps the name it has.
    Resume { session_id: &'a str },
}

/// argv for the launched process, starting with `claude`.
pub fn claude_args(
    start: SessionStart<'_>,
    settings: Option<&Path>,
    prompt: Option<&str>,
) -> Vec<String> {
    let mut args = vec!["claude".to_string()];
    if let Some(s) = settings {
        args.push("--settings".into());
        args.push(s.to_string_lossy().into_owned());
    }
    let (flag, value) = match start {
        SessionStart::New { name } => ("--name", name),
        SessionStart::Resume { session_id } => ("--resume", session_id),
    };
    args.push(flag.into());
    args.push(value.into());
    if let Some(p) = prompt {
        if p.starts_with('-') {
            args.push("--".into());
        }
        args.push(p.into());
    }
    args
}

/// `s` as one shell word: unchanged when every character is safe unquoted, else quoted.
pub(crate) fn shell_quote_if_needed(s: &str) -> Cow<'_, str> {
    let safe = |b: u8| b.is_ascii_alphanumeric() || b"_-.:/@%+".contains(&b);
    if !s.is_empty() && s.bytes().all(safe) {
        Cow::Borrowed(s)
    } else {
        Cow::Owned(shell_quote(s))
    }
}

/// `tmux attach -t <session> \; select-window -t <target>`, ready to paste in a shell: a name
/// that needs it, such as one with a space, is quoted.
pub fn attach_command(session: &str, window_target: &str) -> String {
    format!(
        "tmux attach -t {} \\; select-window -t {}",
        shell_quote_if_needed(session),
        shell_quote_if_needed(window_target)
    )
}

// ---------------------------------------------------------------------------
// Hooks (--settings fallback)
// ---------------------------------------------------------------------------

/// True when a `conductor@…` plugin is enabled in the user or worktree Claude settings.
pub fn conductor_plugin_enabled(claude_dir: &Path, worktree_path: &Path) -> bool {
    let files = [
        claude_dir.join("settings.json"),
        worktree_path.join(".claude").join("settings.json"),
        worktree_path.join(".claude").join("settings.local.json"),
    ];
    files.iter().any(|f| {
        std::fs::read_to_string(f)
            .ok()
            .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
            .and_then(|v| v.get("enabledPlugins").cloned())
            .and_then(|p| p.as_object().cloned())
            .is_some_and(|m| {
                m.iter()
                    .any(|(k, v)| k.starts_with("conductor@") && v.as_bool() == Some(true))
            })
    })
}

/// Settings JSON for `claude --settings`: the plugin's `hooks.json` events with every hook
/// command replaced by `conductor session hook`.
pub fn hooks_settings_json() -> Result<String> {
    let mut value: serde_json::Value =
        serde_json::from_str(include_str!("../../../plugin/hooks/hooks.json"))
            .map_err(|e| ConductorError::Config(format!("plugin hooks.json: {e}")))?;
    let hooks = value
        .get_mut("hooks")
        .and_then(|h| h.as_object_mut())
        .ok_or_else(|| ConductorError::Config("plugin hooks.json has no hooks".into()))?;
    for entries in hooks.values_mut() {
        for entry in entries.as_array_mut().into_iter().flatten() {
            for hook in entry
                .get_mut("hooks")
                .and_then(|h| h.as_array_mut())
                .into_iter()
                .flatten()
            {
                if let Some(obj) = hook.as_object_mut() {
                    obj.insert(
                        "command".into(),
                        "conductor session hook >/dev/null 2>&1 || true".into(),
                    );
                }
            }
        }
    }
    let settings = serde_json::json!({ "hooks": value["hooks"] });
    serde_json::to_string_pretty(&settings)
        .map_err(|e| ConductorError::Config(format!("serialize hooks settings: {e}")))
}

/// Write `<conductor_dir>/session-hooks.json` atomically and return its path.
pub(crate) fn write_hooks_settings_file() -> Result<PathBuf> {
    let dir = conductor_dir();
    std::fs::create_dir_all(dir)?;
    let path = dir.join("session-hooks.json");
    let tmp = dir.join(format!("session-hooks.json.{}.tmp", std::process::id()));
    std::fs::write(&tmp, hooks_settings_json()?)?;
    std::fs::rename(&tmp, &path)?;
    Ok(path)
}

/// Claude Code's config directory: conductor's `claude_config_dir`, then `$CLAUDE_CONFIG_DIR`,
/// then `~/.claude`.
pub fn claude_dir(config: &Config) -> Option<PathBuf> {
    config
        .general
        .resolve_optional_claude_dir()
        .or_else(|| std::env::var_os("CLAUDE_CONFIG_DIR").map(PathBuf::from))
        .or_else(|| dirs::home_dir().map(|h| h.join(".claude")))
}

pub(crate) fn launch_env(config: &Config) -> Vec<(String, String)> {
    let mut env = Vec::new();
    if let Some(dir) = config.general.resolve_optional_claude_dir() {
        env.push((
            "CLAUDE_CONFIG_DIR".to_string(),
            dir.to_string_lossy().into_owned(),
        ));
    }
    for key in ["CONDUCTOR_HOME", "CONDUCTOR_DB_PATH"] {
        if let Some(v) = std::env::var_os(key).filter(|v| !v.is_empty()) {
            env.push((key.to_string(), v.to_string_lossy().into_owned()));
        }
    }
    env
}

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------

/// Focus, resume or start the interactive session for a worktree or a repo's main checkout.
pub fn open_session(
    conn: &Connection,
    config: &Config,
    req: &OpenSessionRequest,
    tmux: &dyn Tmux,
) -> Result<OpenSessionOutcome> {
    open_session_with(
        conn,
        config,
        req,
        tmux,
        &process_is_alive,
        &|wt_path| real_hooks_settings(config, wt_path),
        POST_LAUNCH_SETTLE,
    )
}

/// [`open_session`] with its process-level seams injected for tests.
fn open_session_with(
    conn: &Connection,
    config: &Config,
    req: &OpenSessionRequest,
    tmux: &dyn Tmux,
    is_alive: &dyn Fn(&InteractiveRunRow) -> bool,
    hooks_settings: &dyn Fn(&str) -> Result<Option<PathBuf>>,
    settle: Duration,
) -> Result<OpenSessionOutcome> {
    let repo = RepoManager::new(conn, config).get_by_slug(&req.repo_slug)?;
    let worktree = req
        .worktree_slug
        .as_deref()
        .map(|slug| WorktreeManager::new(conn, config).get_by_slug_or_branch(&repo.id, slug))
        .transpose()?;
    let target = resolve_target(conn, &repo, worktree)?;
    let rows = &target.rows;

    // 1. Already live: focus rather than open a second session on the same transcript.
    if let Some(live) = find_live(rows, is_alive) {
        let Some(pane) = live.tmux_pane.as_deref().filter(|p| !p.is_empty()) else {
            return Ok(OpenSessionOutcome::LiveNoPane {
                run_id: live.id.clone(),
            });
        };
        let Some((session, index)) = tmux.pane_target(pane)? else {
            return Ok(OpenSessionOutcome::LiveNoPane {
                run_id: live.id.clone(),
            });
        };
        let window_target = format!("{session}:{index}");
        let switched = req.focus == FocusMode::Switch;
        if switched {
            tmux.switch_to(pane)?;
        }
        return Ok(OpenSessionOutcome::Focused {
            run_id: live.id.clone(),
            pane: pane.to_string(),
            attach_command: attach_command(&session, &window_target),
            window_target,
            switched,
        });
    }

    // 2./3. Resume the newest past session, or start fresh.
    let resume_id = if req.new_session {
        None
    } else {
        newest_session_id(rows)
    };
    let (prompt, default_window) = match &target.worktree {
        Some(wt) => worktree_prompt_and_window(
            conn,
            config,
            &repo,
            wt,
            req.prompt.as_deref(),
            resume_id.is_some(),
        )?,
        // Both templates describe a ticket or branch, so neither applies here.
        None => (
            normalize_prompt(req.prompt.as_deref()),
            sanitize_window_name(&repo.slug),
        ),
    };

    let session = config.sessions.tmux_session.clone();
    let window = match req.window.as_deref().filter(|w| !w.is_empty()) {
        Some(w) => sanitize_window_name(w),
        None => default_window,
    };

    // Named after the stored slug, not the request (which may hold a branch) or the window.
    let start = match &resume_id {
        Some(session_id) => SessionStart::Resume { session_id },
        None => SessionStart::New {
            name: target.worktree.as_ref().map_or(&repo.slug, |wt| &wt.slug),
        },
    };
    let launched = launch_window(
        tmux,
        config,
        &LaunchSpec {
            session: &session,
            window: &window,
            cwd: &target.cwd,
            start,
            prompt: prompt.as_deref(),
        },
        hooks_settings,
        settle,
    )?;

    let switched = req.focus == FocusMode::Switch;
    if switched {
        tmux.switch_to(&launched.pane_id)?;
    }
    let mode = match resume_id {
        Some(session_id) => LaunchMode::Resume { session_id },
        None => LaunchMode::New,
    };
    Ok(OpenSessionOutcome::Launched {
        mode,
        attach_command: attach_command(&session, &format!("{session}:{window}")),
        tmux_session: session,
        window,
        pane_id: launched.pane_id,
        cwd: target.cwd,
        created_session: launched.created_session,
        prompt_used: prompt.is_some(),
        switched,
    })
}

/// Where [`open_session`] opens, and the interactive runs that belong there.
pub struct OpenTarget {
    cwd: String,
    rows: Vec<InteractiveRunRow>,
    /// `None` for the repo's main checkout.
    pub worktree: Option<Worktree>,
}

impl OpenTarget {
    /// The live run of this target whose process is `handle`'s, once the session hook has
    /// recorded it.
    pub fn live_run_of(&self, handle: &SessionHandle) -> Option<&InteractiveRunRow> {
        let pid = i64::from(handle.pid());
        find_live(&self.rows, &|r| r.subprocess_pid == Some(pid))
    }
}

/// The target in `repo`: `worktree`, which must be one of its worktrees and active, or the
/// main checkout when it is `None`.
pub fn resolve_target(
    conn: &Connection,
    repo: &Repo,
    worktree: Option<Worktree>,
) -> Result<OpenTarget> {
    let Some(wt) = worktree else {
        if !Path::new(&repo.local_path).is_dir() {
            return Err(ConductorError::InvalidInput(format!(
                "repo {}: its checkout {} does not exist or is not a directory; \
                 cannot open a session there",
                repo.slug, repo.local_path
            )));
        }
        return Ok(OpenTarget {
            cwd: repo.local_path.clone(),
            rows: interactive_runs_for_main_checkout(conn, &repo.id)?,
            worktree: None,
        });
    };
    if !wt.is_active() {
        return Err(ConductorError::InvalidInput(format!(
            "worktree {} is not active; cannot open a session in it",
            wt.slug
        )));
    }
    Ok(OpenTarget {
        cwd: wt.path.clone(),
        rows: interactive_runs_for_worktree(conn, &wt.id)?,
        worktree: Some(wt),
    })
}

/// The start prompt and the default window name for a session in `wt`.
fn worktree_prompt_and_window(
    conn: &Connection,
    config: &Config,
    repo: &Repo,
    wt: &Worktree,
    explicit_prompt: Option<&str>,
    resuming: bool,
) -> Result<(Option<String>, String)> {
    let ticket = match wt.ticket_id.as_deref() {
        None => None,
        Some(id) => match TicketSyncer::new(conn).get_by_id(id) {
            Ok(t) => Some(t),
            Err(ConductorError::TicketNotFound { .. }) => None,
            Err(e) => return Err(e),
        },
    };
    let repo_cfg = match RepoConfig::load(Path::new(&repo.local_path)) {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!(
                repo_path = %repo.local_path,
                error = %e,
                "could not load repo config; ignoring per-repo session settings"
            );
            RepoConfig::default()
        }
    };
    let prompt = start_prompt(
        explicit_prompt,
        resuming,
        resolve_template(
            repo_cfg.sessions.opener_template.as_deref(),
            config.sessions.opener_template.as_deref(),
        ),
        resolve_template(
            repo_cfg.sessions.resume_template.as_deref(),
            config.sessions.resume_template.as_deref(),
        ),
        &PromptContext {
            ticket: ticket.as_ref(),
            worktree: wt,
            repo_default_branch: &repo.default_branch,
        },
    );
    Ok((prompt, window_name(ticket.as_ref(), &repo.slug, &wt.slug)))
}

/// What [`launch_window`] should start.
pub(crate) struct LaunchSpec<'a> {
    pub session: &'a str,
    pub window: &'a str,
    pub cwd: &'a str,
    pub start: SessionStart<'a>,
    pub prompt: Option<&'a str>,
}

/// A window [`launch_window`] opened.
pub(crate) struct LaunchedWindow {
    pub pane_id: String,
    pub created_session: bool,
}

/// The first free window name in `session`: `base`, else `fallback`. A missing tmux session
/// has no windows, so `base` is free. [`launch_window`] still refuses an explicit name that is
/// taken; this only chooses between two candidates.
pub(crate) fn first_free_window(
    tmux: &dyn Tmux,
    session: &str,
    base: &str,
    fallback: &str,
) -> Result<String> {
    if tmux.has_session(session)? && tmux.window_exists(session, base)? {
        Ok(fallback.to_string())
    } else {
        Ok(base.to_string())
    }
}

/// Open a detached tmux window running `claude`: refuses a window name that is already taken,
/// writes the hooks settings when needed, creates the window (and the session if missing),
/// waits for `settle` and checks that claude is still running. Never switches focus.
pub(crate) fn launch_window(
    tmux: &dyn Tmux,
    config: &Config,
    spec: &LaunchSpec<'_>,
    hooks_settings: &dyn Fn(&str) -> Result<Option<PathBuf>>,
    settle: Duration,
) -> Result<LaunchedWindow> {
    let session_exists = tmux.has_session(spec.session)?;
    if session_exists && tmux.window_exists(spec.session, spec.window)? {
        return Err(ConductorError::InvalidInput(format!(
            "tmux window '{}' already exists in session '{}'; \
             pass a different window name",
            spec.window, spec.session
        )));
    }

    let settings = hooks_settings(spec.cwd)?;
    let argv = claude_args(spec.start, settings.as_deref(), spec.prompt);
    let env = launch_env(config);
    let pane_id = if session_exists {
        tmux.new_window_detached(spec.session, spec.window, spec.cwd, &env, &argv)?
    } else {
        tmux.new_session_detached(spec.session, spec.window, spec.cwd, &env, &argv)?
    };

    if !settle.is_zero() {
        std::thread::sleep(settle);
    }
    if !tmux.pane_alive(&pane_id)? {
        return Err(ConductorError::Agent(format!(
            "claude exited right after launch in window '{}'; run `claude` in {} to see why",
            spec.window, spec.cwd
        )));
    }
    Ok(LaunchedWindow {
        pane_id,
        created_session: !session_exists,
    })
}

/// The hooks-settings seam used by the real entry points.
pub(crate) fn real_hooks_settings(config: &Config, wt_path: &str) -> Result<Option<PathBuf>> {
    let enabled =
        claude_dir(config).is_some_and(|d| conductor_plugin_enabled(&d, Path::new(wt_path)));
    if enabled {
        Ok(None)
    } else {
        write_hooks_settings_file().map(Some)
    }
}

/// Settle time used after a real launch.
pub(crate) const LAUNCH_SETTLE: Duration = POST_LAUNCH_SETTLE;

/// A recording [`Tmux`] fake shared by the launcher and takeover tests.
#[cfg(test)]
pub(crate) mod test_support {
    use super::*;
    use std::cell::RefCell;

    #[derive(Default)]
    pub(crate) struct FakeTmux {
        pub session_exists: bool,
        pub windows: Vec<String>,
        pub pane_target: Option<(String, String)>,
        pub pane_alive: bool,
        pub calls: RefCell<Vec<String>>,
        pub argv: RefCell<Vec<String>>,
        pub cwd: RefCell<String>,
    }

    impl FakeTmux {
        pub(crate) fn new() -> Self {
            Self {
                pane_alive: true,
                ..Default::default()
            }
        }
        pub(crate) fn called(&self, s: &str) -> bool {
            self.calls.borrow().iter().any(|c| c == s)
        }
    }

    /// The pid the fake reports for every pane.
    pub(crate) const FAKE_PANE_PID: u32 = 31337;

    impl Tmux for FakeTmux {
        fn has_session(&self, _: &str) -> Result<bool> {
            Ok(self.session_exists)
        }
        fn new_session_detached(
            &self,
            _: &str,
            window: &str,
            cwd: &str,
            _: &[(String, String)],
            argv: &[String],
        ) -> Result<String> {
            self.calls
                .borrow_mut()
                .push(format!("new-session:{window}"));
            *self.argv.borrow_mut() = argv.to_vec();
            *self.cwd.borrow_mut() = cwd.to_string();
            Ok("%9".into())
        }
        fn new_window_detached(
            &self,
            _: &str,
            window: &str,
            cwd: &str,
            _: &[(String, String)],
            argv: &[String],
        ) -> Result<String> {
            self.calls.borrow_mut().push(format!("new-window:{window}"));
            *self.argv.borrow_mut() = argv.to_vec();
            *self.cwd.borrow_mut() = cwd.to_string();
            Ok("%9".into())
        }
        fn window_exists(&self, _: &str, window: &str) -> Result<bool> {
            Ok(self.windows.iter().any(|w| w == window))
        }
        fn pane_target(&self, _: &str) -> Result<Option<(String, String)>> {
            Ok(self.pane_target.clone())
        }
        fn switch_to(&self, pane: &str) -> Result<()> {
            self.calls.borrow_mut().push(format!("switch:{pane}"));
            Ok(())
        }
        fn pane_alive(&self, _: &str) -> Result<bool> {
            Ok(self.pane_alive)
        }
        fn pane_pid(&self, _: &str) -> Result<Option<u32>> {
            Ok(Some(FAKE_PANE_PID))
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn resolve_prompt_sources_and_normalization() {
        let mut empty: &[u8] = b"";
        assert_eq!(
            resolve_prompt(Some("  hi \n"), None, &mut empty).unwrap(),
            Some("hi".into())
        );
        assert_eq!(
            resolve_prompt(Some("  \n"), None, &mut empty).unwrap(),
            None
        );
        assert_eq!(resolve_prompt(None, None, &mut empty).unwrap(), None);
        let mut stdin: &[u8] = b"  from stdin\n";
        assert_eq!(
            resolve_prompt(Some("flag"), Some("-"), &mut stdin).unwrap(),
            Some("from stdin".into())
        );
        let mut blank: &[u8] = b"\n\n";
        assert_eq!(resolve_prompt(None, Some("-"), &mut blank).unwrap(), None);
    }

    #[test]
    fn resolve_prompt_file_wins_over_flag_and_missing_file_errors() {
        let dir = std::env::temp_dir().join(format!("conductor-prompt-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("p.txt");
        std::fs::write(&f, "  from file \n").unwrap();
        let mut empty: &[u8] = b"";
        assert_eq!(
            resolve_prompt(Some("flag"), f.to_str(), &mut empty).unwrap(),
            Some("from file".into())
        );
        let missing = dir.join("nope.txt");
        assert!(resolve_prompt(None, missing.to_str(), &mut empty).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolve_template_prefers_repo() {
        assert_eq!(resolve_template(Some("r"), Some("g")), Some("r"));
        assert_eq!(resolve_template(None, Some("g")), Some("g"));
        assert_eq!(resolve_template(None, None), None);
    }

    use super::test_support::FakeTmux;
    use super::*;
    use crate::test_helpers::{create_test_conn, insert_test_repo, insert_test_worktree};

    fn setup() -> (Connection, Config) {
        let conn = create_test_conn();
        insert_test_repo(&conn, "r1", "myrepo", "/nonexistent/myrepo");
        insert_test_worktree(&conn, "w1", "r1", "fix-1-thing", "/tmp/wt/fix-1-thing");
        (conn, Config::default())
    }

    fn add_ticket(conn: &Connection, source_type: &str, source_id: &str) {
        conn.execute(
            "INSERT INTO tickets (id, repo_id, source_type, source_id, title, body, state, labels, url, synced_at, raw_json) \
             VALUES ('t1', 'r1', ?1, ?2, 'Fix the thing', '', 'open', '', 'https://example.com/t', '2024-01-01T00:00:00Z', '{}')",
            [source_type, source_id],
        )
        .unwrap();
        conn.execute("UPDATE worktrees SET ticket_id = 't1' WHERE id = 'w1'", [])
            .unwrap();
    }

    fn add_run(
        conn: &Connection,
        id: &str,
        session: &str,
        status: &str,
        started: &str,
        pane: Option<&str>,
    ) {
        conn.execute(
            "INSERT INTO agent_runs (id, worktree_id, session_id, prompt, status, started_at, runtime, subprocess_pid, tmux_pane) \
             VALUES (?1, 'w1', ?2, '', ?3, ?4, 'interactive', 4242, ?5)",
            rusqlite::params![id, session, status, started, pane],
        )
        .unwrap();
    }

    fn req(new_session: bool) -> OpenSessionRequest {
        OpenSessionRequest {
            repo_slug: "myrepo".into(),
            worktree_slug: Some("fix-1-thing".into()),
            new_session,
            prompt: None,
            window: None,
            focus: FocusMode::Report,
        }
    }

    fn run(
        conn: &Connection,
        config: &Config,
        r: &OpenSessionRequest,
        tmux: &FakeTmux,
        alive: bool,
    ) -> Result<OpenSessionOutcome> {
        open_session_with(
            conn,
            config,
            r,
            tmux,
            &|_| alive,
            &|_| Ok(None),
            Duration::ZERO,
        )
    }

    #[test]
    fn resolve_prompt_stdin_error_has_context() {
        struct Bad;
        impl std::io::Read for Bad {
            fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
                Err(std::io::Error::other("boom"))
            }
        }
        let err = resolve_prompt(None, Some("-"), &mut Bad).unwrap_err();
        assert!(err.to_string().contains("reading prompt from stdin"));
    }

    #[test]
    fn human_text_includes_attach_command_only_when_not_switched() {
        let launched = |switched| OpenSessionOutcome::Launched {
            mode: LaunchMode::New,
            tmux_session: "work".into(),
            window: "w".into(),
            pane_id: "%1".into(),
            cwd: "/tmp".into(),
            created_session: false,
            attach_command: "tmux attach -t work".into(),
            prompt_used: false,
            switched,
        };
        let report = launched(false);
        assert!(report.human_text().contains("Attach with: "));
        let switched = launched(true);
        assert!(!switched.human_text().contains("Attach with:"));
        let focused = OpenSessionOutcome::Focused {
            run_id: "r".into(),
            pane: "%1".into(),
            window_target: "work:1".into(),
            switched: true,
            attach_command: "tmux attach -t work".into(),
        };
        assert!(!focused.human_text().contains("Attach with:"));
    }

    #[test]
    fn explicit_prompt_is_trimmed_and_blank_falls_through() {
        let (conn, config) = setup();
        add_ticket(&conn, "github", "3158");
        let tmux = FakeTmux {
            session_exists: true,
            ..FakeTmux::new()
        };
        let mut r = req(false);
        r.prompt = Some("  hi \n".into());
        run(&conn, &config, &r, &tmux, false).unwrap();
        assert_eq!(
            *tmux.argv.borrow(),
            vec!["claude", "--name", "fix-1-thing", "hi"]
        );

        // Blank explicit prompt falls through to the generated opener.
        let tmux = FakeTmux {
            session_exists: true,
            ..FakeTmux::new()
        };
        r.prompt = Some("  ".into());
        run(&conn, &config, &r, &tmux, false).unwrap();
        let argv = tmux.argv.borrow();
        assert_eq!(argv.len(), 4);
        assert!(argv[3].starts_with("Work on #3158"));
    }

    #[test]
    fn missing_ticket_row_is_treated_as_no_ticket() {
        let (conn, config) = setup();
        conn.execute("PRAGMA foreign_keys = OFF", []).unwrap();
        conn.execute(
            "UPDATE worktrees SET ticket_id = 'gone' WHERE id = 'w1'",
            [],
        )
        .unwrap();
        let tmux = FakeTmux {
            session_exists: true,
            ..FakeTmux::new()
        };
        run(&conn, &config, &req(false), &tmux, false).unwrap();
        assert!(tmux.called("new-window:fix-1-thing"));
        assert_eq!(*tmux.argv.borrow(), vec!["claude", "--name", "fix-1-thing"]);
    }

    #[test]
    fn malformed_repo_config_falls_back_to_defaults() {
        let dir = std::env::temp_dir().join(format!("conductor-badcfg-{}", std::process::id()));
        std::fs::create_dir_all(dir.join(".conductor")).unwrap();
        std::fs::write(dir.join(".conductor/config.toml"), "this is = [not toml").unwrap();
        let conn = create_test_conn();
        insert_test_repo(&conn, "r1", "myrepo", dir.to_str().unwrap());
        insert_test_worktree(&conn, "w1", "r1", "fix-1-thing", "/tmp/wt/fix-1-thing");
        let tmux = FakeTmux {
            session_exists: true,
            ..FakeTmux::new()
        };
        let out = run(&conn, &Config::default(), &req(false), &tmux, false);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(matches!(out, Ok(OpenSessionOutcome::Launched { .. })));
        assert_eq!(*tmux.argv.borrow(), vec!["claude", "--name", "fix-1-thing"]);
    }

    #[test]
    fn fresh_session_without_ticket_is_blank_and_named_by_slug() {
        let (conn, config) = setup();
        let tmux = FakeTmux {
            session_exists: true,
            ..FakeTmux::new()
        };
        let out = run(&conn, &config, &req(false), &tmux, false).unwrap();
        assert!(tmux.called("new-window:fix-1-thing"));
        assert_eq!(*tmux.argv.borrow(), vec!["claude", "--name", "fix-1-thing"]);
        match out {
            OpenSessionOutcome::Launched {
                mode, prompt_used, ..
            } => {
                assert_eq!(mode, LaunchMode::New);
                assert!(!prompt_used);
            }
            o => panic!("unexpected {o:?}"),
        }
    }

    #[test]
    fn fresh_session_with_ticket_gets_opener_and_ticket_window() {
        let (conn, config) = setup();
        add_ticket(&conn, "github", "3158");
        let tmux = FakeTmux {
            session_exists: true,
            ..FakeTmux::new()
        };
        run(&conn, &config, &req(false), &tmux, false).unwrap();
        assert!(tmux.called("new-window:myrepo-3158"));
        let argv = tmux.argv.borrow();
        assert_eq!(argv.len(), 4);
        assert_eq!(argv[..3], ["claude", "--name", "fix-1-thing"]);
        assert!(argv[3].starts_with("Work on #3158 (Fix the thing)"));
        assert!(argv[3].contains("https://example.com/t"));
    }

    #[test]
    fn resume_uses_newest_session_and_no_prompt() {
        let (conn, config) = setup();
        add_ticket(&conn, "jira", "MOB-367");
        add_run(
            &conn,
            "a",
            "old-session",
            "completed",
            "2024-01-01T00:00:00Z",
            None,
        );
        add_run(
            &conn,
            "b",
            "new-session",
            "completed",
            "2024-02-01T00:00:00Z",
            None,
        );
        let tmux = FakeTmux {
            session_exists: true,
            ..FakeTmux::new()
        };
        run(&conn, &config, &req(false), &tmux, false).unwrap();
        assert!(tmux.called("new-window:mob-367"));
        assert_eq!(
            *tmux.argv.borrow(),
            vec!["claude", "--resume", "new-session"]
        );
    }

    #[test]
    fn new_flag_overrides_resume() {
        let (conn, config) = setup();
        add_ticket(&conn, "jira", "MOB-367");
        add_run(
            &conn,
            "a",
            "old-session",
            "completed",
            "2024-01-01T00:00:00Z",
            None,
        );
        let tmux = FakeTmux {
            session_exists: true,
            ..FakeTmux::new()
        };
        run(&conn, &config, &req(true), &tmux, false).unwrap();
        let argv = tmux.argv.borrow();
        assert_eq!(argv[..3], ["claude", "--name", "fix-1-thing"]);
        assert!(argv[3].starts_with("Work on MOB-367"));
    }

    #[test]
    fn live_session_is_focused_not_relaunched() {
        let (conn, config) = setup();
        add_run(&conn, "a", "s1", "idle", "2024-01-01T00:00:00Z", Some("%3"));
        let tmux = FakeTmux {
            session_exists: true,
            pane_target: Some(("work".into(), "2".into())),
            ..FakeTmux::new()
        };
        let mut r = req(false);
        r.focus = FocusMode::Switch;
        let out = run(&conn, &config, &r, &tmux, true).unwrap();
        assert!(tmux.called("switch:%3"));
        assert!(!tmux.called("new-window:fix-1-thing"));
        match out {
            OpenSessionOutcome::Focused {
                window_target,
                switched,
                attach_command,
                ..
            } => {
                assert_eq!(window_target, "work:2");
                assert!(switched);
                assert_eq!(
                    attach_command,
                    "tmux attach -t work \\; select-window -t work:2"
                );
            }
            o => panic!("unexpected {o:?}"),
        }
    }

    #[test]
    fn live_session_with_a_space_in_its_tmux_name_is_focused() {
        let (conn, config) = setup();
        add_run(&conn, "a", "s1", "idle", "2024-01-01T00:00:00Z", Some("%3"));
        let tmux = FakeTmux {
            session_exists: true,
            pane_target: Some(("my work".into(), "2".into())),
            ..FakeTmux::new()
        };
        match run(&conn, &config, &req(false), &tmux, true).unwrap() {
            OpenSessionOutcome::Focused {
                window_target,
                attach_command,
                ..
            } => {
                assert_eq!(window_target, "my work:2");
                assert_eq!(
                    attach_command,
                    "tmux attach -t 'my work' \\; select-window -t 'my work:2'"
                );
            }
            o => panic!("unexpected {o:?}"),
        }
    }

    #[test]
    fn parse_pane_target_reads_index_then_session_name() {
        let target = |s: &str, w: &str| Some((s.to_string(), w.to_string()));
        assert_eq!(parse_pane_target("2 work\n"), target("work", "2"));
        assert_eq!(parse_pane_target("0 my work\n"), target("my work", "0"));
        assert_eq!(parse_pane_target("12 a b é\n"), target("a b é", "12"));
    }

    #[test]
    fn parse_pane_target_rejects_a_missing_pane_and_garbled_output() {
        // tmux prints " \n" with exit status 0 for a pane that doesn't exist.
        for out in [" \n", "\n", "", "2 \n", " work\n", "x work\n", "work_2\n"] {
            assert_eq!(parse_pane_target(out), None, "{out:?}");
        }
    }

    #[test]
    fn attach_command_quotes_only_when_needed() {
        assert_eq!(
            attach_command("work", "work:2"),
            "tmux attach -t work \\; select-window -t work:2"
        );
        assert_eq!(
            attach_command("my work", "my work:2"),
            "tmux attach -t 'my work' \\; select-window -t 'my work:2'"
        );
        assert_eq!(
            attach_command("it's", "it's:2"),
            r"tmux attach -t 'it'\''s' \; select-window -t 'it'\''s:2'"
        );
        assert_eq!(
            attach_command("$(id)", "$(id):2"),
            "tmux attach -t '$(id)' \\; select-window -t '$(id):2'"
        );
    }

    #[test]
    fn report_mode_never_switches() {
        let (conn, config) = setup();
        add_run(
            &conn,
            "a",
            "s1",
            "running",
            "2024-01-01T00:00:00Z",
            Some("%3"),
        );
        let tmux = FakeTmux {
            pane_target: Some(("work".into(), "2".into())),
            ..FakeTmux::new()
        };
        let out = run(&conn, &config, &req(false), &tmux, true).unwrap();
        assert!(!out.switched());
        assert!(!tmux.called("switch:%3"));
    }

    #[test]
    fn live_without_pane_reports_and_does_not_launch() {
        let (conn, config) = setup();
        add_run(&conn, "a", "s1", "running", "2024-01-01T00:00:00Z", None);
        let tmux = FakeTmux::new();
        let out = run(&conn, &config, &req(false), &tmux, true).unwrap();
        assert!(matches!(out, OpenSessionOutcome::LiveNoPane { .. }));
        assert!(tmux.calls.borrow().is_empty());
    }

    #[test]
    fn session_handle_is_the_pane_pid_or_the_live_runs_pid() {
        let (conn, config) = setup();
        let tmux = FakeTmux::new();
        let launched = run(&conn, &config, &req(false), &tmux, false).unwrap();
        let handle = launched.session_handle(&conn, &tmux).unwrap().unwrap();
        assert_eq!(handle.pid(), super::test_support::FAKE_PANE_PID);

        add_run(&conn, "a", "s1", "running", "2024-01-01T00:00:00Z", None);
        let live = run(&conn, &config, &req(false), &tmux, true).unwrap();
        let handle = live.session_handle(&conn, &tmux).unwrap().unwrap();
        assert_eq!(handle.pid(), 4242);

        let repo = RepoManager::new(&conn, &config).get_by_id("r1").unwrap();
        let wt = WorktreeManager::new(&conn, &config)
            .get_by_id_for_repo("w1", "r1")
            .unwrap();
        let target = resolve_target(&conn, &repo, Some(wt)).unwrap();
        assert_eq!(target.live_run_of(&handle).unwrap().id, "a");
        let other = SessionHandle::for_pid(super::test_support::FAKE_PANE_PID);
        assert!(target.live_run_of(&other).is_none());
    }

    #[test]
    fn dead_pid_does_not_count_as_live() {
        let (conn, config) = setup();
        add_run(
            &conn,
            "a",
            "s1",
            "running",
            "2024-01-01T00:00:00Z",
            Some("%3"),
        );
        let tmux = FakeTmux {
            session_exists: true,
            ..FakeTmux::new()
        };
        let out = run(&conn, &config, &req(false), &tmux, false).unwrap();
        match out {
            OpenSessionOutcome::Launched { mode, .. } => {
                assert_eq!(
                    mode,
                    LaunchMode::Resume {
                        session_id: "s1".into()
                    }
                )
            }
            o => panic!("unexpected {o:?}"),
        }
    }

    #[test]
    fn missing_tmux_session_is_created_detached() {
        let (conn, config) = setup();
        let tmux = FakeTmux::new();
        let out = run(&conn, &config, &req(false), &tmux, false).unwrap();
        assert!(tmux.called("new-session:fix-1-thing"));
        match out {
            OpenSessionOutcome::Launched {
                created_session,
                attach_command,
                tmux_session,
                ..
            } => {
                assert!(created_session);
                assert_eq!(tmux_session, "work");
                assert_eq!(
                    attach_command,
                    "tmux attach -t work \\; select-window -t work:fix-1-thing"
                );
            }
            o => panic!("unexpected {o:?}"),
        }
    }

    #[test]
    fn window_collision_errors() {
        let (conn, config) = setup();
        let tmux = FakeTmux {
            session_exists: true,
            windows: vec!["fix-1-thing".into()],
            ..FakeTmux::new()
        };
        let err = run(&conn, &config, &req(false), &tmux, false).unwrap_err();
        assert!(err.to_string().contains("already exists"));
    }

    #[test]
    fn dead_pane_after_launch_errors() {
        let (conn, config) = setup();
        let tmux = FakeTmux {
            session_exists: true,
            pane_alive: false,
            ..FakeTmux::new()
        };
        let err = run(&conn, &config, &req(false), &tmux, false).unwrap_err();
        assert!(err.to_string().contains("exited right after launch"));
    }

    #[test]
    fn explicit_prompt_overrides_on_resume_and_fresh() {
        let (conn, config) = setup();
        add_run(&conn, "a", "s1", "completed", "2024-01-01T00:00:00Z", None);
        let tmux = FakeTmux {
            session_exists: true,
            ..FakeTmux::new()
        };
        let mut r = req(false);
        r.prompt = Some("-status please".into());
        run(&conn, &config, &r, &tmux, false).unwrap();
        assert_eq!(
            *tmux.argv.borrow(),
            vec!["claude", "--resume", "s1", "--", "-status please"]
        );
        r.new_session = true;
        run(&conn, &config, &r, &tmux, false).unwrap();
        assert_eq!(
            *tmux.argv.borrow(),
            vec!["claude", "--name", "fix-1-thing", "--", "-status please"]
        );
    }

    #[test]
    fn new_session_is_named_by_stored_slug_not_branch_or_window() {
        let (conn, config) = setup();
        let tmux = FakeTmux {
            session_exists: true,
            ..FakeTmux::new()
        };
        let mut r = req(false);
        r.worktree_slug = Some("feat/test".into());
        r.window = Some("custom".into());
        run(&conn, &config, &r, &tmux, false).unwrap();
        assert!(tmux.called("new-window:custom"));
        assert_eq!(*tmux.argv.borrow(), vec!["claude", "--name", "fix-1-thing"]);
    }

    #[test]
    fn claude_args_puts_settings_before_the_session_and_the_prompt_last() {
        let settings = Some(Path::new("/s.json"));
        assert_eq!(
            claude_args(SessionStart::New { name: "n" }, settings, Some("-p")),
            ["claude", "--settings", "/s.json", "--name", "n", "--", "-p"]
        );
        assert_eq!(
            claude_args(
                SessionStart::Resume { session_id: "s1" },
                settings,
                Some("hi")
            ),
            ["claude", "--settings", "/s.json", "--resume", "s1", "hi"]
        );
    }

    #[test]
    fn window_name_cases() {
        let t = |st: &str, id: &str| Ticket {
            id: "t".into(),
            repo_id: "r".into(),
            source_type: st.into(),
            source_id: id.into(),
            title: String::new(),
            body: String::new(),
            state: String::new(),
            labels: String::new(),
            assignee: None,
            priority: None,
            url: String::new(),
            synced_at: String::new(),
            raw_json: String::new(),
            workflow: None,
            agent_map: None,
        };
        assert_eq!(
            window_name(Some(&t("jira", "MOB-367")), "r", "s"),
            "mob-367"
        );
        assert_eq!(
            window_name(Some(&t("github", "12")), "repo", "s"),
            "repo-12"
        );
        assert_eq!(window_name(None, "repo", "fix.a b:c"), "fix-a-b-c");
    }

    #[test]
    fn window_names_keep_only_safe_characters() {
        assert_eq!(sanitize_window_name("My_window-2"), "My_window-2");
        assert_eq!(
            sanitize_window_name("x#(touch${IFS}/tmp/x)"),
            "x--touch--IFS--tmp-x-"
        );
        assert_eq!(sanitize_window_name("a'b\"c`d;é"), "a-b-c-d--");
        assert_eq!(sanitize_window_name(""), "claude");
        assert_eq!(sanitize_window_name("#()"), "claude");
        assert!(ensure_safe_window_name("My_window-2").is_ok());
        assert!(ensure_safe_window_name("#(id)").is_err());
    }

    #[test]
    fn tmux_start_dir_escapes_format_sequences() {
        for (path, want) in [
            ("/tmp/wt/fix-1-thing", "/tmp/wt/fix-1-thing"),
            ("a#(id)", "a##(id)"),
            ("g#S", "g##S"),
            ("h#{pane_id}", "h##{pane_id}"),
            ("d##e", "d####e"),
            ("j#", "j##"),
            ("c#[x", "c#[x"),
            ("c2##[x", "c2##[x"),
            ("x#[#(id)]", "x#[##(id)]"),
            ("a;", "a\\;"),
            ("a#;", "a##\\;"),
            ("a;b", "a;b"),
            ("i%H", "i%H"),
            ("/tmp/é#é", "/tmp/é##é"),
            ("", ""),
        ] {
            assert_eq!(tmux_start_dir(path), want, "path {path:?}");
        }
    }

    #[test]
    fn create_args_escapes_only_the_start_directory() {
        let env = vec![("K".to_string(), "v#(id)".to_string())];
        let argv = vec!["claude".to_string(), "look at #(id)".to_string()];
        for (verb, flag, target) in [
            ("new-session", "-s", "work"),
            ("new-window", "-t", "=work:"),
        ] {
            let args = RealTmux::create_args(verb, flag, target, "win", "/wt/x#(id)", &env, &argv);
            assert_eq!(
                args,
                [
                    verb,
                    "-d",
                    flag,
                    target,
                    "-n",
                    "win",
                    "-c",
                    "/wt/x##(id)",
                    "-e",
                    "K=v#(id)",
                    "-P",
                    "-F",
                    "#{pane_id}",
                    "--",
                    "claude",
                    "look at #(id)",
                ]
            );
        }
    }

    #[test]
    fn outcome_reports_the_unescaped_path() {
        let (conn, config) = setup();
        conn.execute(
            "UPDATE worktrees SET path = '/tmp/wt/x#(id)' WHERE id = 'w1'",
            [],
        )
        .unwrap();
        let tmux = FakeTmux::new();
        let out = run(&conn, &config, &req(false), &tmux, false).unwrap();
        assert_eq!(*tmux.cwd.borrow(), "/tmp/wt/x#(id)");
        match out {
            OpenSessionOutcome::Launched { cwd, .. } => assert_eq!(cwd, "/tmp/wt/x#(id)"),
            o => panic!("unexpected {o:?}"),
        }
    }

    #[test]
    fn default_and_explicit_window_names_are_sanitized_before_tmux() {
        let (conn, config) = setup();
        conn.execute("UPDATE worktrees SET slug = 'x#(id)' WHERE id = 'w1'", [])
            .unwrap();
        let mut r = req(false);
        r.worktree_slug = Some("x#(id)".into());
        let tmux = FakeTmux::new();
        run(&conn, &config, &r, &tmux, false).unwrap();
        assert!(tmux.called("new-session:x--id-"));

        r.window = Some("#(touch x)".into());
        let tmux = FakeTmux::new();
        let out = run(&conn, &config, &r, &tmux, false).unwrap();
        assert!(tmux.called("new-session:--touch-x-"));
        assert!(out.attach_command().unwrap().ends_with(":--touch-x-"));

        // The taken-name check looks up the sanitized name.
        let taken = FakeTmux {
            session_exists: true,
            windows: vec!["--touch-x-".into()],
            ..FakeTmux::new()
        };
        let err = run(&conn, &config, &r, &taken, false).unwrap_err();
        assert!(err.to_string().contains("already exists"));
    }

    #[test]
    fn resume_template_applies_only_when_resuming() {
        let (conn, mut config) = setup();
        config.sessions.resume_template = Some("status of {{branch}}?".into());
        add_run(&conn, "a", "s1", "completed", "2024-01-01T00:00:00Z", None);
        let tmux = FakeTmux {
            session_exists: true,
            ..FakeTmux::new()
        };
        run(&conn, &config, &req(false), &tmux, false).unwrap();
        assert_eq!(tmux.argv.borrow().last().unwrap(), "status of feat/test?");
        run(&conn, &config, &req(true), &tmux, false).unwrap();
        assert_eq!(*tmux.argv.borrow(), vec!["claude", "--name", "fix-1-thing"]);
    }

    #[test]
    fn generated_hooks_cover_plugin_events() {
        let generated: serde_json::Value =
            serde_json::from_str(&hooks_settings_json().unwrap()).unwrap();
        let plugin: serde_json::Value =
            serde_json::from_str(include_str!("../../../plugin/hooks/hooks.json")).unwrap();
        let keys = |v: &serde_json::Value| {
            v["hooks"]
                .as_object()
                .unwrap()
                .keys()
                .cloned()
                .collect::<Vec<_>>()
        };
        assert_eq!(keys(&generated), keys(&plugin));
        assert!(hooks_settings_json()
            .unwrap()
            .contains("conductor session hook"));
        assert!(!hooks_settings_json()
            .unwrap()
            .contains("CLAUDE_PLUGIN_ROOT"));
    }

    #[test]
    fn plugin_detection_reads_enabled_plugins() {
        let dir = tempfile::tempdir().unwrap();
        let wt = tempfile::tempdir().unwrap();
        assert!(!conductor_plugin_enabled(dir.path(), wt.path()));
        std::fs::write(
            dir.path().join("settings.json"),
            r#"{"enabledPlugins":{"conductor@conductor-ai":true}}"#,
        )
        .unwrap();
        assert!(conductor_plugin_enabled(dir.path(), wt.path()));
    }

    fn seed_interactive(conn: &Connection, id: &str, session: &str, started: &str) {
        crate::test_helpers::insert_test_agent_run_with(
            conn,
            &crate::test_helpers::TestAgentRun {
                id,
                worktree_id: Some("w1"),
                session_id: Some(session),
                status: "idle",
                runtime: "interactive",
                parent_run_id: None,
                started_at: started,
            },
        );
    }

    #[test]
    fn interactive_runs_for_session_is_session_scoped_and_ordered_by_latest_activity() {
        let (conn, _config) = setup();
        seed_interactive(&conn, "old", "s1", "2024-01-01T00:00:00Z");
        seed_interactive(&conn, "new", "s1", "2024-01-02T00:00:00Z");
        seed_interactive(&conn, "other", "s2", "2024-01-03T00:00:00Z");
        let ids = |s: &str| -> Vec<String> {
            interactive_runs_for_session(&conn, s)
                .unwrap()
                .into_iter()
                .map(|r| r.id)
                .collect()
        };
        assert_eq!(ids("s1"), vec!["new", "old"]);
        assert_eq!(ids("s2"), vec!["other"]);
        assert!(ids("nope").is_empty());

        // A resumed row keeps its old started_at but ended later: it wins.
        conn.execute(
            "UPDATE agent_runs SET ended_at = '2024-02-01T00:00:00Z' WHERE id = 'old'",
            [],
        )
        .unwrap();
        assert_eq!(ids("s1"), vec!["old", "new"]);
        assert_eq!(
            crate::session::takeover::session_owner(&conn, "s1")
                .unwrap()
                .as_deref(),
            Some("old")
        );
    }

    #[test]
    fn interactive_run_finds_only_interactive_rows_by_id() {
        let (conn, _config) = setup();
        seed_interactive(&conn, "a", "s1", "2024-01-01T00:00:00Z");
        let headless = crate::agent::AgentManager::new(&conn)
            .create_run(Some("w1"), "headless", None)
            .unwrap();
        assert_eq!(interactive_run(&conn, "a").unwrap().unwrap().id, "a");
        assert!(interactive_run(&conn, &headless.id).unwrap().is_none());
        assert!(interactive_run(&conn, "nope").unwrap().is_none());
    }

    #[test]
    fn first_free_window_branches() {
        let none = FakeTmux::new();
        assert_eq!(first_free_window(&none, "s", "w", "w-2").unwrap(), "w");
        let free = FakeTmux {
            session_exists: true,
            ..FakeTmux::new()
        };
        assert_eq!(first_free_window(&free, "s", "w", "w-2").unwrap(), "w");
        let taken = FakeTmux {
            session_exists: true,
            windows: vec!["w".into()],
            ..FakeTmux::new()
        };
        assert_eq!(first_free_window(&taken, "s", "w", "w-2").unwrap(), "w-2");
    }

    // ── main checkout (#3763) ───────────────────────────────────────────────

    /// `setup` with repo r1 at a real directory, whose path is returned by the guard.
    fn setup_main() -> (tempfile::TempDir, Connection, Config) {
        let dir = tempfile::tempdir().unwrap();
        let conn = create_test_conn();
        insert_test_repo(&conn, "r1", "my.repo", dir.path().to_str().unwrap());
        insert_test_worktree(&conn, "w1", "r1", "fix-1-thing", "/tmp/wt/fix-1-thing");
        (dir, conn, Config::default())
    }

    fn main_req(new_session: bool) -> OpenSessionRequest {
        OpenSessionRequest {
            repo_slug: "my.repo".into(),
            worktree_slug: None,
            ..req(new_session)
        }
    }

    fn seed_run(
        conn: &Connection,
        id: &str,
        worktree_id: Option<&str>,
        status: &str,
        started_at: &str,
    ) {
        crate::test_helpers::insert_test_agent_run_with(
            conn,
            &crate::test_helpers::TestAgentRun {
                id,
                worktree_id,
                session_id: Some(id),
                status,
                runtime: "interactive",
                parent_run_id: None,
                started_at,
            },
        );
    }

    fn set_pane(conn: &Connection, id: &str, pane: &str) {
        conn.execute(
            "UPDATE agent_runs SET tmux_pane = ?2 WHERE id = ?1",
            [id, pane],
        )
        .unwrap();
    }

    #[test]
    fn main_checkout_starts_fresh_in_local_path_and_creates_the_tmux_session() {
        let (dir, conn, config) = setup_main();
        let tmux = FakeTmux::new();
        let out = run(&conn, &config, &main_req(false), &tmux, false).unwrap();
        assert!(tmux.called("new-session:my-repo"));
        assert_eq!(*tmux.argv.borrow(), vec!["claude", "--name", "my.repo"]);
        assert_eq!(*tmux.cwd.borrow(), dir.path().to_str().unwrap());
        match out {
            OpenSessionOutcome::Launched {
                mode,
                cwd,
                created_session,
                prompt_used,
                ..
            } => {
                assert_eq!(mode, LaunchMode::New);
                assert_eq!(cwd, dir.path().to_str().unwrap());
                assert!(created_session);
                assert!(!prompt_used);
            }
            o => panic!("unexpected {o:?}"),
        }
    }

    #[test]
    fn main_checkout_live_session_is_focused_or_reported() {
        let (_dir, conn, config) = setup_main();
        seed_run(&conn, "main", None, "idle", "2024-01-01T00:00:00Z");
        let tmux = FakeTmux::new();
        let out = run(&conn, &config, &main_req(false), &tmux, true).unwrap();
        assert_eq!(
            out,
            OpenSessionOutcome::LiveNoPane {
                run_id: "main".into()
            }
        );
        assert!(tmux.calls.borrow().is_empty());

        // With a pane it is focused, even with `--new`, as for a worktree.
        set_pane(&conn, "main", "%3");
        let tmux = FakeTmux {
            session_exists: true,
            pane_target: Some(("work".into(), "2".into())),
            ..FakeTmux::new()
        };
        let mut r = main_req(true);
        r.focus = FocusMode::Switch;
        let out = run(&conn, &config, &r, &tmux, true).unwrap();
        assert!(matches!(out, OpenSessionOutcome::Focused { .. }));
        assert_eq!(*tmux.calls.borrow(), vec!["switch:%3"]);
    }

    #[test]
    fn main_checkout_resumes_newest_without_a_template_and_new_starts_fresh() {
        let (_dir, conn, mut config) = setup_main();
        config.sessions.resume_template = Some("status of {{branch}}?".into());
        config.sessions.opener_template = Some("work on {{key}}".into());
        seed_run(&conn, "old", None, "completed", "2024-01-01T00:00:00Z");
        seed_run(&conn, "new", None, "completed", "2024-02-01T00:00:00Z");
        let tmux = FakeTmux {
            session_exists: true,
            ..FakeTmux::new()
        };
        run(&conn, &config, &main_req(false), &tmux, false).unwrap();
        assert!(tmux.called("new-window:my-repo"));
        assert_eq!(*tmux.argv.borrow(), vec!["claude", "--resume", "new"]);
        run(&conn, &config, &main_req(true), &tmux, false).unwrap();
        assert_eq!(*tmux.argv.borrow(), vec!["claude", "--name", "my.repo"]);
    }

    #[test]
    fn main_checkout_honours_prompt_and_window() {
        let (_dir, conn, config) = setup_main();
        let tmux = FakeTmux {
            session_exists: true,
            ..FakeTmux::new()
        };
        let mut r = main_req(false);
        r.prompt = Some(" triage \n".into());
        r.window = Some("a b".into());
        run(&conn, &config, &r, &tmux, false).unwrap();
        assert!(tmux.called("new-window:a-b"));
        assert_eq!(
            *tmux.argv.borrow(),
            vec!["claude", "--name", "my.repo", "triage"]
        );
    }

    #[test]
    fn main_checkout_and_worktree_sessions_are_never_mixed() {
        // Live and past sessions of one side are invisible to the other.
        let mut worktree_req = main_req(false);
        worktree_req.worktree_slug = Some("fix-1-thing".into());
        for (owner, other_req) in [(Some("w1"), main_req(false)), (None, worktree_req)] {
            let (_dir, conn, config) = setup_main();
            seed_run(&conn, "past", owner, "completed", "2024-01-01T00:00:00Z");
            seed_run(&conn, "live", owner, "idle", "2024-02-01T00:00:00Z");
            set_pane(&conn, "live", "%3");
            let tmux = FakeTmux {
                session_exists: true,
                pane_target: Some(("work".into(), "2".into())),
                ..FakeTmux::new()
            };
            let out = run(&conn, &config, &other_req, &tmux, true).unwrap();
            assert!(
                matches!(
                    out,
                    OpenSessionOutcome::Launched {
                        mode: LaunchMode::New,
                        ..
                    }
                ),
                "{owner:?}: {out:?}"
            );
        }
    }

    #[test]
    fn main_checkout_ignores_other_repos_and_headless_runs() {
        let (_dir, conn, _config) = setup_main();
        insert_test_repo(&conn, "r2", "other", "/tmp/other");
        seed_run(&conn, "main", None, "idle", "2024-01-01T00:00:00Z");
        crate::agent::AgentManager::new(&conn)
            .create_repo_run("r1", "headless", None)
            .unwrap();
        let ids = |repo: &str| -> Vec<String> {
            interactive_runs_for_main_checkout(&conn, repo)
                .unwrap()
                .into_iter()
                .map(|r| r.id)
                .collect()
        };
        assert_eq!(ids("r1"), vec!["main"]);
        assert!(ids("r2").is_empty());
    }

    #[test]
    fn main_checkout_with_missing_local_path_errors_before_tmux() {
        // `setup` registers the repo at a path that doesn't exist.
        let (conn, config) = setup();
        // Even a live session doesn't hide the missing checkout.
        seed_run(&conn, "main", None, "idle", "2024-01-01T00:00:00Z");
        set_pane(&conn, "main", "%3");
        let tmux = FakeTmux::new();
        let mut r = req(false);
        r.worktree_slug = None;
        r.focus = FocusMode::Switch;
        let err = run(&conn, &config, &r, &tmux, true)
            .unwrap_err()
            .to_string();
        assert!(err.contains("repo myrepo"), "{err}");
        assert!(err.contains("/nonexistent/myrepo"), "{err}");
        assert!(tmux.calls.borrow().is_empty());
    }

    #[test]
    fn blank_worktree_slug_does_not_open_the_main_checkout() {
        let (_dir, conn, config) = setup_main();
        let tmux = FakeTmux::new();
        let mut r = main_req(false);
        r.worktree_slug = Some(String::new());
        assert!(run(&conn, &config, &r, &tmux, false).is_err());
        assert!(tmux.calls.borrow().is_empty());
    }
}
