//! `conductor_create_gh_issue` and `conductor agent create-issue` follow `allow-agent-issues`
//! (#4735). `gh` is a stub that logs its calls.
#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::process::{Command, Output};

use conductor_core::agent::AgentManager;
use conductor_core::config::Config;
use conductor_core::repo::RepoManager;
use conductor_core::test_helpers::{
    count_rows, insert_test_agent_run, insert_test_worktree, open_test_db_file,
};
use rusqlite::Connection;
use serde_json::{json, Value};

use crate::common::mcp::Mcp;
use crate::common::{apply_fixed_env, conductor_cmd};

const RUN: &str = "01TESTRUN";
const URL: &str = "https://github.com/acme/my-repo/issues/42";
const REFUSAL: &str = "agents may not create issues in my-repo. Don't create it another way: put \
    what you wanted to file in your result. The owner can allow it with `conductor repo \
    allow-agent-issues my-repo`.";

/// A home with the repo `my-repo`, a worktree of it and the agent run [`RUN`], and a stub `gh`.
struct Fixture {
    conn: Connection,
    home: tempfile::TempDir,
    stub: tempfile::TempDir,
}

impl Fixture {
    fn new(allow: bool) -> Self {
        let home = tempfile::tempdir().unwrap();
        let stub = tempfile::tempdir().unwrap();
        let conn = open_test_db_file(&home.path().join("conductor.db"));
        let config = Config::default();
        let mgr = RepoManager::new(&conn, &config);
        let path = home.path().to_str().unwrap();
        let repo = mgr
            .register("my-repo", path, "https://github.com/acme/my-repo", None)
            .unwrap();
        mgr.set_allow_agent_issue_creation(&repo.id, allow).unwrap();
        insert_test_worktree(&conn, "w1", &repo.id, "feat-test", path);
        insert_test_agent_run(&conn, RUN, "w1");

        let gh = stub.path().join("gh");
        let log = stub.path().join("gh.log");
        std::fs::write(
            &gh,
            format!(
                "#!/bin/sh\necho \"$*\" >> '{}'\ncase \"$1 $2\" in\n  \"issue create\") echo '{URL}' ;;\n  \"api repos/acme/my-repo\") echo false ;;\n  *) exit 1 ;;\nesac\n",
                log.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();
        Fixture { conn, home, stub }
    }

    /// The binary with the stub `gh` first on `PATH`, and `CONDUCTOR_RUN_ID` set to `run` or unset.
    fn conductor(&self, run: Option<&str>) -> Command {
        let mut cmd = conductor_cmd(self.home.path());
        apply_fixed_env(&mut cmd, self.home.path(), &[self.stub.path()]);
        if let Some(run) = run {
            cmd.env("CONDUCTOR_RUN_ID", run);
        }
        cmd
    }

    /// The reply of `conductor_create_gh_issue` from a server whose `CONDUCTOR_RUN_ID` is `run`.
    fn mcp_create(&self, run: Option<&str>, run_id_arg: Option<&str>) -> Value {
        let mut args = json!({"repo": "my-repo", "title": "Crash", "body": "It crashes."});
        if let Some(id) = run_id_arg {
            args["run_id"] = json!(id);
        }
        Mcp::start(self.conductor(run)).call("conductor_create_gh_issue", args)
    }

    /// `conductor agent create-issue`, with the run as `--run-id` or in the variable.
    fn cli_create(&self, as_flag: bool) -> Output {
        let mut cmd = self.conductor((!as_flag).then_some(RUN));
        cmd.args(["agent", "create-issue", "--title", "Crash"])
            .args(["--body", "It crashes."]);
        if as_flag {
            cmd.args(["--run-id", RUN]);
        }
        cmd.output().unwrap()
    }

    /// The calls the stub logged, without the `gh --version` probe the binary makes at start.
    fn gh_calls(&self) -> String {
        std::fs::read_to_string(self.stub.path().join("gh.log"))
            .unwrap_or_default()
            .lines()
            .filter(|l| *l != "--version")
            .map(|l| format!("{l}\n"))
            .collect()
    }

    fn assert_nothing_created(&self) {
        assert_eq!(self.gh_calls(), "");
        assert_eq!(count_rows(&self.conn, "agent_created_issues"), 0);
    }

    fn assert_created(&self) {
        let calls = self.gh_calls();
        let created = calls
            .lines()
            .filter(|l| l.starts_with("issue create --repo acme/my-repo"))
            .count();
        assert_eq!(created, 1, "{calls}");
    }

    fn assert_linked(&self) {
        let issues = AgentManager::new(&self.conn)
            .list_created_issues_for_run(RUN)
            .unwrap();
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].source_id, "42");
        assert_eq!(issues[0].url, URL);
    }
}

fn created_reply() -> String {
    format!("Created issue #42: Crash\nURL: {URL}")
}

#[test]
fn mcp_refuses_an_agent_of_a_run_in_a_repo_that_does_not_allow_agent_issues() {
    let f = Fixture::new(false);
    let reply = f.mcp_create(Some(RUN), None);
    assert_eq!(reply["isError"], true, "{reply}");
    assert_eq!(
        reply["content"][0],
        format!("agent_issues_not_allowed: {REFUSAL}")
    );
    f.assert_nothing_created();
}

#[test]
fn mcp_creates_the_issue_of_an_agent_in_a_repo_that_allows_agent_issues() {
    let f = Fixture::new(true);
    let reply = f.mcp_create(Some(RUN), None);
    assert_eq!(reply["content"][0], created_reply(), "{reply}");
    f.assert_created();
}

#[test]
fn mcp_creates_the_issue_of_a_session_without_a_calling_run() {
    let f = Fixture::new(false);
    let reply = f.mcp_create(None, None);
    assert_ne!(reply["isError"], true, "{reply}");
    assert_eq!(reply["content"][0], created_reply());
    f.assert_created();
    assert_eq!(count_rows(&f.conn, "agent_created_issues"), 0);
}

#[test]
fn mcp_takes_an_empty_variable_as_no_calling_run() {
    let f = Fixture::new(false);
    let reply = f.mcp_create(Some(""), None);
    assert_eq!(reply["content"][0], created_reply(), "{reply}");
    f.assert_created();
}

#[test]
fn mcp_does_not_take_the_run_id_argument_as_the_calling_run() {
    let f = Fixture::new(false);
    let reply = f.mcp_create(None, Some(RUN));
    assert_ne!(reply["isError"], true, "{reply}");
    assert_eq!(reply["content"][0], created_reply());
    f.assert_created();
    f.assert_linked();
}

#[test]
fn agent_create_issue_is_refused_with_exit_code_1_in_a_repo_that_does_not_allow_it() {
    for as_flag in [true, false] {
        let f = Fixture::new(false);
        let output = f.cli_create(as_flag);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{stderr}");
        assert!(stderr.contains(&format!("Error: {REFUSAL}")), "{stderr}");
        assert!(!stderr.contains("agent_issues_not_allowed"), "{stderr}");
        f.assert_nothing_created();
    }
}

#[test]
fn agent_create_issue_creates_and_links_the_issue_in_a_repo_that_allows_it() {
    for as_flag in [true, false] {
        let f = Fixture::new(true);
        let output = f.cli_create(as_flag);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{stderr}");
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            format!("Created issue #42: {URL}\n")
        );
        f.assert_created();
        f.assert_linked();
    }
}
