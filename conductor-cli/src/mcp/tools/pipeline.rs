use conductor_core::Conductor;
use rmcp::model::CallToolResult;
use serde_json::Value;

use crate::mcp::helpers::{get_arg, get_bool_arg, tool_err, tool_ok};

/// Same JSON as `conductor pipeline drift --json`. Drift is reported in the payload
/// (`drift: true`), not as a tool error.
pub(super) fn tool_pipeline_drift(
    conductor: &Conductor,
    args: &serde_json::Map<String, Value>,
) -> CallToolResult {
    let repo_slug = require_arg!(args, "repo");
    let repo = match conductor_core::repo::RepoManager::new(&conductor.conn, &conductor.config)
        .get_by_slug(repo_slug)
    {
        Ok(r) => r,
        Err(e) => return tool_err(e),
    };
    let report = match conductor_core::pipeline::drift_for_repo(
        Some(&conductor.conn),
        &conductor.config,
        std::path::Path::new(&repo.local_path),
        get_arg(args, "base"),
        get_arg(args, "since"),
    ) {
        Ok(r) => r,
        Err(e) => return tool_err(e),
    };
    match serde_json::to_string_pretty(&report) {
        Ok(json) => tool_ok(json),
        Err(e) => tool_err(e),
    }
}

/// Move a repo to a new pipeline base and open the PR: runs
/// `conductor pipeline bump <version> --repo <repo> --json` as a subprocess of this binary
/// (the worktree, the checks and the push take a while, and `validate` exits the process)
/// and returns its JSON report. A failed check or any error is a tool error carrying the
/// command's output, which names the failure and the worktree holding the changes.
pub(super) fn tool_pipeline_bump(
    conductor: &Conductor,
    args: &serde_json::Map<String, Value>,
) -> CallToolResult {
    let repo_slug = require_arg!(args, "repo");
    let version = require_arg!(args, "version");
    if let Err(e) = conductor_core::pipeline::validate_version(version) {
        return tool_err(e);
    }
    if let Err(e) = conductor_core::repo::RepoManager::new(&conductor.conn, &conductor.config)
        .get_by_slug(repo_slug)
    {
        return tool_err(e);
    }
    let exe = match std::env::current_exe() {
        Ok(e) => e,
        Err(e) => return tool_err(format!("cannot find the conductor executable: {e}")),
    };
    let mut cmd = std::process::Command::new(exe);
    cmd.args(["pipeline", "bump", version, "--repo", repo_slug, "--json"]);
    for (flag, key) in [("--ticket", "ticket"), ("--from", "from")] {
        if let Some(v) = get_arg(args, key) {
            cmd.args([flag, v]);
        }
    }
    if get_bool_arg(args, "dry_run") {
        cmd.arg("--dry-run");
    }
    if get_bool_arg(args, "keep_stale") {
        cmd.arg("--keep-stale");
    }
    let out = match cmd.stdin(std::process::Stdio::null()).output() {
        Ok(o) => o,
        Err(e) => return tool_err(format!("failed to run conductor pipeline bump: {e}")),
    };
    let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if out.status.success() {
        return tool_ok(stdout);
    }
    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
    tool_err(format!("{stdout}\n{stderr}").trim())
}

#[cfg(test)]
mod tests {
    use super::super::test_helpers::{err_text, make_test_conductor};
    use super::*;
    use conductor_core::test_helpers::{git_fixture, write_fixture};

    #[test]
    fn requires_repo() {
        let (_f, conductor) = make_test_conductor();
        let result = tool_pipeline_drift(&conductor, &serde_json::Map::new());
        assert!(err_text(&result).contains("Missing required argument: repo"));
    }

    #[test]
    fn unknown_repo_is_an_error() {
        let (_f, conductor) = make_test_conductor();
        let mut args = serde_json::Map::new();
        args.insert("repo".into(), "nope".into());
        let result = tool_pipeline_drift(&conductor, &args);
        assert_eq!(result.is_error, Some(true));
    }

    #[test]
    fn returns_report_json_for_a_registered_conductor_ai_checkout() {
        // The registered repo is itself the conductor-ai checkout that holds the ref.
        let dir = tempfile::tempdir().unwrap();
        git_fixture(dir.path(), &["init", "-q", "-b", "main"]);
        git_fixture(
            dir.path(),
            &[
                "remote",
                "add",
                "origin",
                "https://github.com/devinrosen/conductor-ai.git",
            ],
        );
        write_fixture(dir.path(), ".conductor/scripts/a.sh", "echo a\n");
        git_fixture(dir.path(), &["add", "-A"]);
        git_fixture(dir.path(), &["commit", "-q", "-m", "base"]);
        git_fixture(dir.path(), &["tag", "v9.9.9"]);
        write_fixture(dir.path(), ".conductor/scripts/a.sh", "echo b\n");

        let (_f, conductor) = make_test_conductor();
        conductor
            .conn
            .execute(
                "INSERT INTO repos (id, slug, local_path, remote_url, workspace_dir, created_at) \
                 VALUES ('r1', 'cai', ?1, 'https://github.com/devinrosen/conductor-ai.git', ?2, \
                 '2026-01-01T00:00:00Z')",
                rusqlite::params![dir.path().to_string_lossy(), dir.path().to_string_lossy()],
            )
            .unwrap();
        let mut args = serde_json::Map::new();
        args.insert("repo".into(), "cai".into());
        args.insert("base".into(), "v9.9.9".into());
        let result = tool_pipeline_drift(&conductor, &args);
        assert_ne!(result.is_error, Some(true), "{result:?}");
        let v: Value = serde_json::from_str(&result.content[0].as_text().unwrap().text).unwrap();
        assert_eq!(v["base_source"], "checkout");
        assert_eq!(v["overrides"][0]["path"], "scripts/a.sh");
        assert_eq!(v["drift"], true);
    }

    #[test]
    fn bump_requires_repo_and_version() {
        let (_f, conductor) = make_test_conductor();
        let result = tool_pipeline_bump(&conductor, &serde_json::Map::new());
        assert!(err_text(&result).contains("Missing required argument: repo"));
        let mut args = serde_json::Map::new();
        args.insert("repo".into(), "alpha".into());
        let result = tool_pipeline_bump(&conductor, &args);
        assert!(err_text(&result).contains("Missing required argument: version"));
    }

    #[test]
    fn bump_refuses_an_invalid_version() {
        let (_f, conductor) = make_test_conductor();
        let mut args = serde_json::Map::new();
        args.insert("repo".into(), "alpha".into());
        args.insert("version".into(), "v0.26".into());
        let result = tool_pipeline_bump(&conductor, &args);
        assert!(err_text(&result).contains("X.Y.Z"), "{result:?}");
    }

    #[test]
    fn bump_with_an_unknown_repo_is_an_error() {
        let (_f, conductor) = make_test_conductor();
        let mut args = serde_json::Map::new();
        args.insert("repo".into(), "nope".into());
        args.insert("version".into(), "0.26.0".into());
        let result = tool_pipeline_bump(&conductor, &args);
        assert_eq!(result.is_error, Some(true));
    }
}
