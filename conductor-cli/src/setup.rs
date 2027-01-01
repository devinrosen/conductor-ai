//! `conductor setup install|uninstall`: register the conductor MCP server with Claude Code.
//!
//! Claude Code reads user-scoped MCP servers from its own `.claude.json`, which it manages
//! itself, so registration goes through `claude mcp add --scope user` and is checked with
//! `claude mcp get`. Older conductors wrote `mcpServers.conductor` into Claude Code's
//! `settings.json`, where Claude Code never read it; both commands remove that entry.

use std::ffi::OsString;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use anyhow::{bail, Context, Result};

/// The name the server is registered under.
const SERVER_NAME: &str = "conductor";
/// The arguments Claude Code runs the binary with.
const SERVE_ARGS: &str = "mcp serve";

/// Commands that install the session-tracking Claude Code plugin.
const PLUGIN_MARKETPLACE_CMD: &str = "claude plugin marketplace add devinrosen/conductor-ai";
const PLUGIN_INSTALL_CMD: &str = "claude plugin install conductor@conductor-ai";
const PLUGIN_UNINSTALL_LIVELY_CMD: &str = "claude plugin uninstall conductor@lively-video";

/// Read and parse a JSON settings file, returning `Value::Object({})` if the
/// file does not exist.
fn read_settings(path: &Path) -> Result<serde_json::Value> {
    let raw = if path.exists() {
        fs::read_to_string(path).with_context(|| format!("failed to read {}", path.display()))?
    } else {
        "{}".to_string()
    };
    let value: serde_json::Value = serde_json::from_str(&raw)
        .with_context(|| format!("invalid JSON in {}", path.display()))?;
    Ok(value)
}

/// Serialize `value` and write it to `path`.
fn write_settings(path: &Path, value: &serde_json::Value) -> Result<()> {
    let updated =
        serde_json::to_string_pretty(value).context("failed to serialize settings.json")?;
    fs::write(path, updated).with_context(|| format!("failed to write {}", path.display()))?;
    Ok(())
}

/// Remove the `mcpServers.conductor` entry older conductors wrote, dropping `mcpServers` when
/// it becomes empty. The file is rewritten only when it has that entry, so nothing else in it
/// changes. Returns whether the entry was there.
fn remove_legacy_entry(path: &Path) -> Result<bool> {
    if !path.exists() {
        return Ok(false);
    }
    let mut value = read_settings(path)?;
    if !value.is_object() {
        bail!(
            "{} contains valid JSON but is not an object; refusing to modify it",
            path.display()
        );
    }
    let Some(servers) = value.get_mut("mcpServers").and_then(|v| v.as_object_mut()) else {
        return Ok(false);
    };
    if servers.remove(SERVER_NAME).is_none() {
        return Ok(false);
    }
    if servers.is_empty() {
        if let Some(obj) = value.as_object_mut() {
            obj.remove("mcpServers");
        }
    }
    write_settings(path, &value)?;
    Ok(true)
}

/// A server registration as `claude mcp get` prints it.
#[derive(Debug, PartialEq, Eq)]
struct Registration {
    user_scope: bool,
    command: String,
    args: String,
}

/// How `claude mcp get` says no server of that name is registered, lowercased. Older Claude
/// Code prints `No MCP server found with name: …`; 2.1.358 prints `No MCP server named "…"`.
const ABSENT_PHRASES: [&str; 2] = ["no mcp server found", "no mcp server named"];

/// Whether the output of a failed `claude mcp get` says the server isn't registered, in any
/// case. Any other output is a real failure, so a broken `claude` isn't taken for "absent".
fn is_absent_message(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    ABSENT_PHRASES.iter().any(|p| lower.contains(p))
}

/// Parse the text output of `claude mcp get <name>`. `None` when it has no `Scope:` or
/// `Command:` line, so a format this code doesn't know is never taken for a match.
fn parse_get(stdout: &str) -> Option<Registration> {
    let mut scope = None;
    let mut command = None;
    let mut args = String::new();
    for line in stdout.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("Scope:") {
            scope = Some(rest.trim().to_string());
        } else if let Some(rest) = line.strip_prefix("Command:") {
            command = Some(rest.trim().to_string());
        } else if let Some(rest) = line.strip_prefix("Args:") {
            args = rest.trim().to_string();
        }
    }
    Some(Registration {
        user_scope: scope?.to_ascii_lowercase().starts_with("user"),
        command: command?,
        args,
    })
}

/// Where `claude mcp get conductor` finds the server.
enum McpState {
    Absent,
    /// Registered at user scope.
    User(Registration),
    /// Registered at user scope or not, in a format this code can't read.
    Unreadable,
    /// Registered at another scope only.
    OtherScope,
}

/// Add the hand-run command to an error.
fn with_manual(e: anyhow::Error, what: &str, manual: &str) -> anyhow::Error {
    anyhow::anyhow!("{e:#}\n\n{what} it by hand:\n  {manual}")
}

/// Remove the legacy `settings.json` entry. A failure is a warning on stderr: the
/// registration doesn't depend on that file. Returns whether the entry was removed.
fn clean_legacy(settings_path: &Path) -> bool {
    match remove_legacy_entry(settings_path) {
        Ok(removed) => {
            if removed {
                println!(
                    "Removed the old mcpServers.conductor entry from {}",
                    settings_path.display()
                );
            }
            removed
        }
        Err(e) => {
            eprintln!(
                "warning: could not remove the old mcpServers.conductor entry from {}: {e:#}",
                settings_path.display()
            );
            false
        }
    }
}

/// Runs `claude`, with `CLAUDE_CONFIG_DIR` set only when conductor's `claude_config_dir` is.
struct ClaudeCli {
    program: OsString,
    config_dir: Option<PathBuf>,
}

impl ClaudeCli {
    fn new(config_dir: Option<PathBuf>) -> Self {
        Self {
            program: OsString::from("claude"),
            config_dir,
        }
    }

    /// Run `claude <args>` and return its output, whatever its exit status. Only a failure to
    /// start it is an error.
    fn output(&self, args: &[&str]) -> Result<Output> {
        let mut cmd = Command::new(&self.program);
        cmd.args(args).stdin(Stdio::null());
        if let Some(dir) = &self.config_dir {
            cmd.env("CLAUDE_CONFIG_DIR", dir);
        }
        cmd.output().map_err(|e| {
            if e.kind() == ErrorKind::NotFound {
                anyhow::anyhow!("`claude` not found on PATH")
            } else {
                anyhow::anyhow!("failed to run `claude {}`: {e}", args.join(" "))
            }
        })
    }

    /// Run `claude <args>` and fail on a non-zero exit, with the command line and its stderr.
    fn run(&self, args: &[&str]) -> Result<Output> {
        let out = self.output(args)?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            let stdout = String::from_utf8_lossy(&out.stdout);
            let detail = if stderr.trim().is_empty() {
                stdout.trim().to_string()
            } else {
                stderr.trim().to_string()
            };
            bail!(
                "`claude {}` failed ({}): {detail}",
                args.join(" "),
                out.status
            );
        }
        Ok(out)
    }

    /// `claude mcp remove --scope user conductor`, failing on a non-zero exit.
    fn remove_user(&self) -> Result<Output> {
        self.run(&["mcp", "remove", "--scope", "user", SERVER_NAME])
    }

    /// `claude mcp get conductor`, classified. A non-zero exit is `Absent` only when its
    /// output, stdout or stderr, says no such server exists (`No MCP server found …` or
    /// `No MCP server named …`, see [`is_absent_message`]); any other failure is an error.
    fn state(&self) -> Result<McpState> {
        let out = self.output(&["mcp", "get", SERVER_NAME])?;
        if !out.status.success() {
            let text = format!(
                "{}\n{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            if is_absent_message(&text) {
                return Ok(McpState::Absent);
            }
            bail!(
                "`claude mcp get {SERVER_NAME}` failed ({}): {}",
                out.status,
                text.trim()
            );
        }
        Ok(match parse_get(&String::from_utf8_lossy(&out.stdout)) {
            None => McpState::Unreadable,
            Some(reg) if reg.user_scope => McpState::User(reg),
            Some(_) => McpState::OtherScope,
        })
    }

    /// `CLAUDE_CONFIG_DIR=<dir> ` when it is set for the `claude` commands, else empty.
    fn env_prefix(&self) -> String {
        match &self.config_dir {
            Some(dir) => format!("CLAUDE_CONFIG_DIR={} ", dir.display()),
            None => String::new(),
        }
    }

    fn manual_add_command(&self, exe: &Path) -> String {
        format!(
            "{}claude mcp add --scope user {SERVER_NAME} -- {} {SERVE_ARGS}",
            self.env_prefix(),
            exe.display()
        )
    }

    fn manual_remove_command(&self) -> String {
        format!(
            "{}claude mcp remove --scope user {SERVER_NAME}",
            self.env_prefix()
        )
    }
}

/// Register `exe mcp serve` as the user-scoped `conductor` MCP server, then confirm it with
/// `claude mcp get`. Every error carries the command to run by hand.
fn install_with(claude: &ClaudeCli, exe: &Path, settings_path: &Path) -> Result<()> {
    let manual = claude.manual_add_command(exe);
    let hand = |e: anyhow::Error| with_manual(e, "Register", &manual);
    let exe_str = exe.display().to_string();

    let same = match claude.state().map_err(hand)? {
        // Registered, but in a format this code can't read: replace it.
        McpState::Unreadable => {
            let _ = claude.remove_user();
            false
        }
        McpState::User(reg) if reg.command == exe_str && reg.args == SERVE_ARGS => true,
        McpState::User(_) => {
            claude.remove_user().map_err(hand)?;
            false
        }
        McpState::Absent | McpState::OtherScope => false,
    };

    if !same {
        claude
            .run(&[
                "mcp",
                "add",
                "--scope",
                "user",
                SERVER_NAME,
                "--",
                &exe_str,
                "mcp",
                "serve",
            ])
            .map_err(hand)?;
    }

    let confirmed = claude.run(&["mcp", "get", SERVER_NAME]).map_err(hand)?;
    let confirmed = String::from_utf8_lossy(&confirmed.stdout).into_owned();
    if let Some(reg) = parse_get(&confirmed) {
        if reg.command != exe_str {
            return Err(hand(anyhow::anyhow!(
                "`claude mcp get {SERVER_NAME}` shows command {} instead of {exe_str}",
                reg.command
            )));
        }
    }

    if same {
        println!("Conductor MCP server already registered in Claude Code.");
    } else {
        println!("Conductor MCP server registered in Claude Code.");
    }
    println!("  {exe_str} {SERVE_ARGS} (user scope)");
    clean_legacy(settings_path);
    println!();
    println!("`claude mcp get {SERVER_NAME}`:");
    for line in confirmed.lines() {
        println!("  {line}");
    }
    println!();
    println!("Restart Claude Code to activate the MCP server.");
    println!();
    println!("Session tracking (Claude Code plugin):");
    println!("  {PLUGIN_MARKETPLACE_CMD}");
    println!("  {PLUGIN_INSTALL_CMD}");
    println!("  If you installed conductor@lively-video, remove it first:");
    println!("  {PLUGIN_UNINSTALL_LIVELY_CMD}");

    Ok(())
}

/// Remove the user-scoped `conductor` MCP server. Succeeds when nothing is registered there.
fn uninstall_with(claude: &ClaudeCli, settings_path: &Path) -> Result<()> {
    let manual = claude.manual_remove_command();
    let hand = |e: anyhow::Error| with_manual(e, "Unregister", &manual);

    match claude.remove_user() {
        Ok(_) => println!("Conductor MCP server unregistered from Claude Code."),
        Err(remove_err) => match claude.state() {
            Ok(McpState::Absent | McpState::OtherScope) => {
                println!("Nothing registered at user scope: conductor MCP server not found.");
            }
            // Still registered, or can't tell: keep the remove error.
            Ok(McpState::User(_) | McpState::Unreadable) => return Err(hand(remove_err)),
            Err(get_err) => {
                return Err(hand(remove_err.context(format!("and {get_err:#}"))));
            }
        },
    }
    clean_legacy(settings_path);
    Ok(())
}

/// The installed binary, with symlinks resolved.
fn current_exe() -> Result<PathBuf> {
    let exe = std::env::current_exe().context("cannot determine the conductor binary's path")?;
    Ok(exe.canonicalize().unwrap_or(exe))
}

/// The `claude` runner and the `settings.json` that may hold the old entry: the directory the
/// `claude` commands use (`claude_config_dir`, then `$CLAUDE_CONFIG_DIR`, then `~/.claude`).
fn claude_and_settings() -> Result<(ClaudeCli, PathBuf)> {
    let config = conductor_core::config::load_config()?;
    let claude = ClaudeCli::new(config.general.resolve_optional_claude_dir());
    let settings = conductor_core::session::launch::claude_dir(&config)
        .context("cannot determine Claude Code's config directory")?
        .join("settings.json");
    Ok((claude, settings))
}

/// Register the conductor MCP server with Claude Code at user scope, through
/// `claude mcp add --scope user conductor -- <this binary> mcp serve`, and confirm it with
/// `claude mcp get conductor`. Also prints the commands that install the session-tracking
/// plugin (it does not run them).
pub fn install() -> Result<()> {
    let (claude, settings) = claude_and_settings()?;
    install_with(&claude, &current_exe()?, &settings)
}

/// Unregister the conductor MCP server, through `claude mcp remove --scope user conductor`.
pub fn uninstall() -> Result<()> {
    let (claude, settings) = claude_and_settings()?;
    uninstall_with(&claude, &settings)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings_in(dir: &tempfile::TempDir, body: &str) -> PathBuf {
        let path = dir.path().join("settings.json");
        fs::write(&path, body).unwrap();
        path
    }

    fn read(path: &Path) -> serde_json::Value {
        serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap()
    }

    #[test]
    fn legacy_entry_removed_keeping_other_servers_and_keys() {
        let dir = tempfile::tempdir().unwrap();
        let path = settings_in(
            &dir,
            r#"{"mcpServers": {"conductor": {"command": "conductor"}, "other-server": {"command": "other"}}, "someOtherKey": true}"#,
        );

        assert!(remove_legacy_entry(&path).unwrap());

        let v = read(&path);
        assert!(v["mcpServers"].get("conductor").is_none());
        assert!(v["mcpServers"]["other-server"].is_object());
        assert!(v["someOtherKey"].as_bool().unwrap());
    }

    #[test]
    fn legacy_entry_removal_drops_empty_mcp_servers() {
        let dir = tempfile::tempdir().unwrap();
        let path = settings_in(
            &dir,
            r#"{"mcpServers": {"conductor": {"command": "conductor"}}, "theme": "dark"}"#,
        );

        assert!(remove_legacy_entry(&path).unwrap());

        let v = read(&path);
        assert!(
            v.get("mcpServers").is_none(),
            "mcpServers should have been removed (was empty)"
        );
        assert_eq!(v["theme"], "dark");
    }

    #[test]
    fn legacy_entry_removal_leaves_file_without_entry_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let body = r#"{"otherKey":   1}"#;
        let path = settings_in(&dir, body);

        assert!(!remove_legacy_entry(&path).unwrap());

        assert_eq!(fs::read_to_string(&path).unwrap(), body);
    }

    #[test]
    fn legacy_entry_removal_is_noop_when_file_absent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nonexistent_settings.json");

        assert!(!remove_legacy_entry(&path).unwrap());
        assert!(!path.exists());
    }

    #[test]
    fn legacy_entry_removal_rejects_non_object_settings_json() {
        let dir = tempfile::tempdir().unwrap();
        let path = settings_in(&dir, r#"["not", "an", "object"]"#);

        let err = remove_legacy_entry(&path).unwrap_err();
        assert!(
            err.to_string().contains("not an object"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn legacy_entry_removal_rejects_invalid_json() {
        let dir = tempfile::tempdir().unwrap();
        let path = settings_in(&dir, "not json at all");

        let err = remove_legacy_entry(&path).unwrap_err();
        assert!(
            err.to_string().contains("invalid JSON"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn parse_get_reads_user_scope_registration() {
        let out = "conductor:\n  Scope: User config (available in all your projects)\n  Status: ✓ Connected\n  Type: stdio\n  Command: /usr/local/bin/conductor\n  Args: mcp serve\n  Environment:\n\nTo remove this server, run: claude mcp remove \"conductor\" -s user\n";
        assert_eq!(
            parse_get(out),
            Some(Registration {
                user_scope: true,
                command: "/usr/local/bin/conductor".to_string(),
                args: "mcp serve".to_string(),
            })
        );
    }

    #[test]
    fn parse_get_reads_another_scope() {
        let out = "conductor:\n  Scope: Local config (private to you in this project)\n  Type: stdio\n  Command: conductor\n  Args: mcp serve\n";
        let reg = parse_get(out).unwrap();
        assert!(!reg.user_scope);
        assert_eq!(reg.command, "conductor");
    }

    #[test]
    fn parse_get_rejects_unknown_format() {
        assert_eq!(parse_get("something else entirely\n"), None);
        assert_eq!(parse_get(""), None);
    }

    #[test]
    fn absent_message_accepts_both_wordings() {
        assert!(is_absent_message(
            "No MCP server found with name: conductor"
        ));
        assert!(is_absent_message(
            "No MCP server named \"conductor\". Run `claude mcp add` to add one."
        ));
        assert!(is_absent_message(
            "No MCP server named \"conductor\". Configured servers: other, foo"
        ));
        assert!(is_absent_message("\nNO MCP Server Named \"conductor\"\n"));
        assert!(is_absent_message(
            "no mcp server FOUND with name: conductor"
        ));
    }

    #[test]
    fn absent_message_rejects_other_failures() {
        assert!(!is_absent_message("stub: mcp get failed"));
        assert!(!is_absent_message("Error: config file is corrupt"));
        assert!(!is_absent_message(""));
    }
}
