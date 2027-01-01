//! `conductor setup install|uninstall` against a stub `claude` on `PATH` that records its
//! arguments and `CLAUDE_CONFIG_DIR`, and keeps the registration in a file (#4611). The real
//! `claude` is never run.
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use assert_cmd::prelude::*;
use tempfile::TempDir;

use crate::common;

/// The stub `claude`. `@STATE@` is replaced by the state directory when it is written.
/// `STUB_ABSENT` picks how `mcp get` and `mcp remove` say nothing is registered (see
/// [`WORDINGS`]), and `STUB_ABSENT_STREAM` the stream they say it on (see [`STREAMS`]).
const STUB: &str = r#"#!/bin/sh
STATE='@STATE@'
echo "CLAUDE_CONFIG_DIR=${CLAUDE_CONFIG_DIR-unset} | $*" >> "$STATE/calls.log"
# Print the not-registered message on the stream `STUB_ABSENT_STREAM` names (default
# stderr), and exit 1.
absent() {
  if [ "$STUB_ABSENT_STREAM" = stdout ]; then echo "$1"; else echo "$1" >&2; fi
  exit 1
}
case "$1" in
  --version) echo "2.1.358 (Claude Code)"; exit 0 ;;
  mcp) ;;
  *) exit 0 ;;
esac
case "$2" in
  add)
    if [ -n "$STUB_FAIL_ADD" ]; then echo "stub: mcp add failed" >&2; exit 1; fi
    if [ -e "$STATE/registered" ]; then
      echo "MCP server conductor already exists in user config" >&2; exit 1
    fi
    # mcp add --scope user conductor -- <command> <args...>
    shift 6
    cmd=$1; shift
    printf '%s\n%s\n' "$cmd" "$*" > "$STATE/registered"
    echo "Added stdio MCP server conductor to user config"
    ;;
  get)
    if [ -n "$STUB_FAIL_GET" ]; then echo "stub: mcp get failed" >&2; exit 1; fi
    if [ -e "$STATE/registered" ]; then
      { read -r cmd; read -r args; } < "$STATE/registered"
      printf 'conductor:\n  Scope: User config (available in all your projects)\n  Status: Connected\n  Type: stdio\n  Command: %s\n  Args: %s\n' "$cmd" "$args"
      exit 0
    fi
    case "$STUB_ABSENT" in
      named) absent_msg='No MCP server named "conductor". Run `claude mcp add` to add one.' ;;
      named-list) absent_msg='No MCP server named "conductor". Configured servers: other' ;;
      *) absent_msg='No MCP server found with name: conductor' ;;
    esac
    absent "$absent_msg"
    ;;
  remove)
    if [ -n "$STUB_FAIL_REMOVE" ]; then echo "stub: mcp remove failed" >&2; exit 1; fi
    if [ -e "$STATE/registered" ]; then
      rm "$STATE/registered"; echo "Removed MCP server conductor from user config"; exit 0
    fi
    case "$STUB_ABSENT" in
      named*) absent 'No MCP server named "conductor" in user scope' ;;
      *) echo "No user-scoped MCP server found with name: conductor" >&2; exit 1 ;;
    esac
    ;;
esac
"#;

struct Setup {
    home: TempDir,
    bin: PathBuf,
    state: PathBuf,
}

impl Setup {
    fn new() -> Self {
        let home = tempfile::tempdir().unwrap();
        let bin = home.path().join("stub-bin");
        let state = home.path().join("stub-state");
        fs::create_dir_all(&bin).unwrap();
        fs::create_dir_all(&state).unwrap();
        let stub = bin.join("claude");
        fs::write(&stub, STUB.replace("@STATE@", &state.display().to_string())).unwrap();
        fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).unwrap();
        Self { home, bin, state }
    }

    fn home(&self) -> &Path {
        self.home.path()
    }

    /// `conductor setup <sub>` with the stub first on `PATH`.
    fn cmd(&self, sub: &str) -> Command {
        let mut cmd = common::conductor_cmd(self.home());
        common::apply_fixed_env(&mut cmd, self.home(), &[&self.bin]);
        cmd.args(["setup", sub]);
        cmd
    }

    fn run(&self, sub: &str) -> Output {
        self.cmd(sub).output().unwrap()
    }

    /// The stub's `mcp` calls, in order, as `(CLAUDE_CONFIG_DIR, args)`.
    fn mcp_calls(&self) -> Vec<(String, String)> {
        let log = fs::read_to_string(self.state.join("calls.log")).unwrap_or_default();
        log.lines()
            .filter_map(|l| {
                let (env, args) = l.split_once(" | ")?;
                args.starts_with("mcp ").then(|| {
                    (
                        env.trim_start_matches("CLAUDE_CONFIG_DIR=").to_string(),
                        args.to_string(),
                    )
                })
            })
            .collect()
    }

    fn mcp_args(&self) -> Vec<String> {
        self.mcp_calls().into_iter().map(|(_, a)| a).collect()
    }

    fn register(&self, command: &str, args: &str) {
        fs::write(
            self.state.join("registered"),
            format!("{command}\n{args}\n"),
        )
        .unwrap();
    }

    fn registered(&self) -> Option<String> {
        fs::read_to_string(self.state.join("registered")).ok()
    }

    fn legacy_settings(&self) -> PathBuf {
        self.home().join(".claude").join("settings.json")
    }
}

/// The binary the tests run, as `setup install` registers it: symlinks resolved.
fn exe() -> String {
    let cmd = Command::cargo_bin("conductor").unwrap();
    Path::new(cmd.get_program())
        .canonicalize()
        .unwrap()
        .display()
        .to_string()
}

fn add_call() -> String {
    format!("mcp add --scope user conductor -- {} mcp serve", exe())
}

fn text(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn assert_ok(out: &Output) {
    assert!(out.status.success(), "command failed:\n{}", text(out));
}

const LEGACY: &str = r#"{"mcpServers":{"conductor":{"command":"conductor","args":["mcp","serve"]},"other":{"command":"other"}},"theme":"dark"}"#;

fn assert_legacy_cleaned(path: &Path) {
    let v: serde_json::Value = serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap();
    assert!(
        v["mcpServers"].get("conductor").is_none(),
        "mcpServers.conductor should be gone: {v}"
    );
    assert_eq!(v["mcpServers"]["other"]["command"], "other", "{v}");
    assert_eq!(v["theme"], "dark", "{v}");
}

#[test]
fn install_registers_via_claude_mcp_add_then_get() {
    let s = Setup::new();

    let out = s.run("install");

    assert_ok(&out);
    assert_eq!(
        s.mcp_args(),
        vec![
            "mcp get conductor".to_string(),
            add_call(),
            "mcp get conductor".to_string(),
        ]
    );
    assert_eq!(s.registered(), Some(format!("{}\nmcp serve\n", exe())));
    assert!(
        !s.legacy_settings().exists(),
        "install must not write settings.json"
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("registered in Claude Code"), "{stdout}");
    assert!(
        stdout.contains("claude plugin install conductor@conductor-ai"),
        "{stdout}"
    );
}

#[test]
fn install_removes_legacy_entry_keeping_others() {
    let s = Setup::new();
    fs::create_dir_all(s.legacy_settings().parent().unwrap()).unwrap();
    fs::write(s.legacy_settings(), LEGACY).unwrap();

    let out = s.run("install");

    assert_ok(&out);
    assert_legacy_cleaned(&s.legacy_settings());
}

#[test]
fn uninstall_removes_legacy_entry_keeping_others() {
    let s = Setup::new();
    fs::create_dir_all(s.legacy_settings().parent().unwrap()).unwrap();
    fs::write(s.legacy_settings(), LEGACY).unwrap();

    let out = s.run("uninstall");

    assert_ok(&out);
    assert_legacy_cleaned(&s.legacy_settings());
}

#[test]
fn second_install_leaves_one_registration() {
    let s = Setup::new();
    assert_ok(&s.run("install"));

    let out = s.run("install");

    assert_ok(&out);
    let adds = s
        .mcp_args()
        .into_iter()
        .filter(|a| a.starts_with("mcp add"))
        .count();
    assert_eq!(adds, 1, "calls: {:?}", s.mcp_args());
    assert!(
        !s.mcp_args().iter().any(|a| a.starts_with("mcp remove")),
        "calls: {:?}",
        s.mcp_args()
    );
    assert_eq!(s.registered(), Some(format!("{}\nmcp serve\n", exe())));
}

#[test]
fn install_replaces_other_command() {
    let s = Setup::new();
    s.register("/old/conductor", "mcp serve");

    let out = s.run("install");

    assert_ok(&out);
    assert_eq!(
        s.mcp_args(),
        vec![
            "mcp get conductor".to_string(),
            "mcp remove --scope user conductor".to_string(),
            add_call(),
            "mcp get conductor".to_string(),
        ]
    );
    assert_eq!(s.registered(), Some(format!("{}\nmcp serve\n", exe())));
}

#[test]
fn claude_config_dir_is_passed_as_env() {
    let s = Setup::new();
    let cc = s.home().join("cc");
    fs::create_dir_all(&cc).unwrap();
    fs::write(
        s.home().join("config.toml"),
        format!("[general]\nclaude_config_dir = \"{}\"\n", cc.display()),
    )
    .unwrap();
    fs::write(cc.join("settings.json"), LEGACY).unwrap();

    assert_ok(&s.run("install"));
    assert_ok(&s.run("uninstall"));

    let calls = s.mcp_calls();
    assert!(!calls.is_empty());
    for (env, args) in &calls {
        assert_eq!(env, &cc.display().to_string(), "for `{args}`");
    }
    assert_legacy_cleaned(&cc.join("settings.json"));
}

#[test]
fn claude_config_dir_unset_leaves_env_unset() {
    let s = Setup::new();

    assert_ok(&s.run("install"));

    let calls = s.mcp_calls();
    assert!(!calls.is_empty());
    for (env, args) in &calls {
        assert_eq!(env, "unset", "for `{args}`");
    }
}

fn assert_failed_with_manual_command(out: &Output) {
    assert_eq!(out.status.code(), Some(1), "output:\n{}", text(out));
    let all = text(out);
    assert!(
        all.contains(&format!(
            "claude mcp add --scope user conductor -- {} mcp serve",
            exe()
        )),
        "the manual command should be printed:\n{all}"
    );
    assert!(
        !String::from_utf8_lossy(&out.stdout).contains("registered in Claude Code"),
        "must not report success:\n{all}"
    );
}

#[test]
fn install_without_claude_exits_1_with_manual_command() {
    let s = Setup::new();
    let empty = s.home().join("empty-bin");
    fs::create_dir_all(&empty).unwrap();
    let mut cmd = s.cmd("install");
    // Only an empty directory, so no `claude` from the system directories is found either.
    cmd.env("PATH", &empty);

    let out = cmd.output().unwrap();

    assert_failed_with_manual_command(&out);
    assert!(text(&out).contains("`claude` not found"), "{}", text(&out));
}

#[test]
fn install_fails_when_mcp_add_fails() {
    let s = Setup::new();
    let mut cmd = s.cmd("install");
    cmd.env("STUB_FAIL_ADD", "1");

    let out = cmd.output().unwrap();

    assert_failed_with_manual_command(&out);
    assert!(
        text(&out).contains("stub: mcp add failed"),
        "{}",
        text(&out)
    );
}

#[test]
fn install_fails_when_mcp_get_fails() {
    let s = Setup::new();
    let mut cmd = s.cmd("install");
    cmd.env("STUB_FAIL_GET", "1");

    let out = cmd.output().unwrap();

    assert_failed_with_manual_command(&out);
    assert!(
        text(&out).contains("stub: mcp get failed"),
        "{}",
        text(&out)
    );
    assert!(
        !s.mcp_args().iter().any(|a| a.starts_with("mcp add")),
        "a failed `mcp get` must not be taken for no registration: {:?}",
        s.mcp_args()
    );
}

/// The not-registered wordings of the stub: Claude Code's older `No MCP server found …`, and
/// 2.1.358's `No MCP server named …`, without and with the list of configured servers.
const WORDINGS: [&str; 3] = ["found", "named", "named-list"];
const STREAMS: [&str; 2] = ["stdout", "stderr"];

fn with_absent(cmd: &mut Command, wording: &str, stream: &str) {
    cmd.env("STUB_ABSENT", wording)
        .env("STUB_ABSENT_STREAM", stream);
}

#[test]
fn install_registers_with_each_absent_wording() {
    for wording in WORDINGS {
        for stream in STREAMS {
            let case = format!("{wording} on {stream}");
            let s = Setup::new();
            let mut cmd = s.cmd("install");
            with_absent(&mut cmd, wording, stream);

            let out = cmd.output().unwrap();

            assert!(out.status.success(), "{case}: failed:\n{}", text(&out));
            assert_eq!(
                s.mcp_args(),
                vec![
                    "mcp get conductor".to_string(),
                    add_call(),
                    "mcp get conductor".to_string(),
                ],
                "{case}"
            );
            assert_eq!(
                s.registered(),
                Some(format!("{}\nmcp serve\n", exe())),
                "{case}"
            );
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert!(
                stdout.contains("registered in Claude Code"),
                "{case}: {stdout}"
            );
        }
    }
}

#[test]
fn uninstall_succeeds_with_each_absent_wording() {
    for wording in WORDINGS {
        for stream in STREAMS {
            let case = format!("{wording} on {stream}");
            let s = Setup::new();
            let mut cmd = s.cmd("uninstall");
            with_absent(&mut cmd, wording, stream);

            let out = cmd.output().unwrap();

            assert!(out.status.success(), "{case}: failed:\n{}", text(&out));
            assert!(
                String::from_utf8_lossy(&out.stdout).contains("Nothing registered"),
                "{case}: {}",
                text(&out)
            );
            assert_eq!(
                s.mcp_args().first().map(String::as_str),
                Some("mcp remove --scope user conductor"),
                "{case}"
            );
        }
    }
}

#[test]
fn uninstall_runs_mcp_remove() {
    let s = Setup::new();
    s.register(&exe(), "mcp serve");

    let out = s.run("uninstall");

    assert_ok(&out);
    assert_eq!(
        s.mcp_args(),
        vec!["mcp remove --scope user conductor".to_string()]
    );
    assert_eq!(s.registered(), None);
}

#[test]
fn uninstall_succeeds_when_nothing_registered() {
    let s = Setup::new();

    let out = s.run("uninstall");

    assert_ok(&out);
    assert_eq!(
        s.mcp_args()[0],
        "mcp remove --scope user conductor".to_string()
    );
}

#[test]
fn uninstall_fails_when_remove_and_get_both_fail() {
    let s = Setup::new();
    s.register(&exe(), "mcp serve");
    let mut cmd = s.cmd("uninstall");
    cmd.env("STUB_FAIL_REMOVE", "1").env("STUB_FAIL_GET", "1");

    let out = cmd.output().unwrap();

    assert_eq!(out.status.code(), Some(1), "output:\n{}", text(&out));
    let all = text(&out);
    assert!(all.contains("stub: mcp remove failed"), "{all}");
    assert!(
        all.contains("claude mcp remove --scope user conductor"),
        "{all}"
    );
    assert!(!all.contains("Nothing registered"), "{all}");
    assert!(s.registered().is_some());
}

#[test]
fn uninstall_fails_when_remove_fails_and_server_still_registered() {
    let s = Setup::new();
    s.register(&exe(), "mcp serve");
    let mut cmd = s.cmd("uninstall");
    cmd.env("STUB_FAIL_REMOVE", "1");

    let out = cmd.output().unwrap();

    assert_eq!(out.status.code(), Some(1), "output:\n{}", text(&out));
    assert!(!text(&out).contains("Nothing registered"), "{}", text(&out));
}

#[test]
fn malformed_legacy_settings_do_not_block_install_or_uninstall() {
    let s = Setup::new();
    fs::create_dir_all(s.legacy_settings().parent().unwrap()).unwrap();
    fs::write(s.legacy_settings(), "{ not json").unwrap();

    let out = s.run("install");
    assert_ok(&out);
    assert!(s.registered().is_some());
    assert!(
        text(&out).contains("warning: could not remove"),
        "{}",
        text(&out)
    );

    let out = s.run("uninstall");
    assert_ok(&out);
    assert_eq!(s.registered(), None);
    assert_eq!(
        fs::read_to_string(s.legacy_settings()).unwrap(),
        "{ not json"
    );
}
