//! fix-ci (#4786), run for real: the **real** `fix-ci.wf` over a fixture base with stub scripts and
//! a stub agent. The agent only commits; script steps push and wait for CI.
//!
//! The stubs log `wait` (for CI), `agent`, `push` and `push-nothing`. Files in the state directory
//! drive them: `red-<n>`, a check fails while `n` pushes were made, `red`, one always does, and
//! `no-commit`, the agent commits nothing. What `ci-status.sh` itself decides is in
//! `.conductor/tests/test-ci-status.sh`.

use std::os::unix::fs::PermissionsExt;

use super::ci_at_approval::{real_workflow, PRELUDE};
use super::replaceable_verify::{env, real, OK_SCRIPT};
use super::*;
use crate::pipeline::base_cache_root;
use crate::pipeline::resolve::install_fixture_base;

const STUBS: &[(&str, &str)] = &[
    (
        "ci-status",
        r#"log wait
if [ -e "$S/red" ] || [ -e "$S/red-$(count push)" ]; then
  out '"has_failures"' 'needs a fix' "\"ci_failures\": \"- Test failed after $(count push) pushes\""
else
  out '' green '"ci_failures": ""'
fi"#,
    ),
    (
        "approval-outcome",
        r#"[ "${OUTCOME:-}" = fixed ] || { echo "OUTCOME is ${OUTCOME:-}" >&2; exit 1; }
[ -e "$S/commit" ] || { echo 'no new commit to push' >&2; exit 1; }
out '' committed '"ci_failures": ""'"#,
    ),
    (
        "push",
        r#"if [ -e "$S/commit" ]; then rm "$S/commit"; log push; out '"pushed_new_commits"' pushed
else log push-nothing; out '' 'nothing to push'; fi"#,
    ),
];

/// Run fix-ci over a fixture base `version` with the state files `state` to the end `status`. What
/// the stubs logged, and the prompts the agent got.
#[track_caller]
fn fix_ci(version: &str, state: &[&str], status: WorkflowRunStatus) -> (Vec<String>, String) {
    let dir = tempfile::tempdir().unwrap();
    let s = dir.path().display().to_string();
    for f in state {
        std::fs::write(dir.path().join(f), "").unwrap();
    }
    let mut files = vec![
        ("workflows/fix-ci.wf".to_string(), real_workflow("fix-ci")),
        ("scripts/fmt-fix.sh".to_string(), OK_SCRIPT.to_string()),
        (
            "agents/fix-ci-failures.md".to_string(),
            real(".conductor/agents/fix-ci-failures.md"),
        ),
    ];
    for (name, body) in STUBS {
        let text = format!("{}{body}\n", PRELUDE.replace("@S", &s));
        files.push((format!("scripts/{name}.sh"), text));
    }
    let refs: Vec<(&str, &str)> = files
        .iter()
        .map(|(p, t)| (p.as_str(), t.as_str()))
        .collect();
    install_fixture_base(&base_cache_root(), version, &refs);

    let agent = dir.path().join("agent.sh");
    let init = r#"{"type":"system","subtype":"init","session_id":"s1","model":"stub"}"#;
    let result = r#"{"type":"result","result":"<<<FLOW_OUTPUT>>>\n{\"markers\":[],\"context\":\"fixed\"}\n<<<END_FLOW_OUTPUT>>>","session_id":"s1"}"#;
    std::fs::write(
        &agent,
        format!(
            "#!/bin/sh\n\
             echo agent >> '{s}/log'\n\
             while [ $# -gt 0 ]; do\n\
             \x20 [ \"$1\" != --prompt-file ] || cat \"$2\" >> '{s}/prompts'\n\
             \x20 shift\n\
             done\n\
             [ -e '{s}/no-commit' ] || : > '{s}/commit'\n\
             printf '%s\\n' '{init}'\n\
             printf '%s\\n' '{result}'\n"
        ),
    )
    .unwrap();
    std::fs::set_permissions(&agent, std::fs::Permissions::from_mode(0o755)).unwrap();

    let e = env(version);
    let ws = e.ws.path().to_str().unwrap().to_string();
    let conn = crate::db::open_database(&e.db_path).unwrap();
    conn.execute("UPDATE repos SET local_path = ?1 WHERE id = 'r1'", [&ws])
        .unwrap();
    conn.execute("UPDATE worktrees SET path = ?1 WHERE id = 'w1'", [&ws])
        .unwrap();
    let def = crate::workflow::load_def_by_name(&ws, &ws, "fix-ci").expect("loads");
    let params = WorkflowExecStandalone {
        worktree_id: Some("w1".to_string()),
        repo_id: Some("r1".to_string()),
        db_path: Some(e.db_path.clone()),
        agent_bin: Some(agent),
        ..WorkflowExecStandalone::new(
            Config::default(),
            def,
            ws.clone(),
            ws,
            WorkflowExecConfig::default(),
        )
    };
    let _ = crate::workflow::execute_workflow_standalone(&params);

    let read = |file: &str| std::fs::read_to_string(dir.path().join(file)).unwrap_or_default();
    let log: Vec<String> = read("log").lines().map(str::to_string).collect();
    let (got, error): (String, Option<String>) = conn
        .query_row(
            "SELECT status, result_summary FROM workflow_runs WHERE workflow_name = 'fix-ci'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(got, status.to_string(), "{error:?}\nlog: {log:?}");
    (log, read("prompts"))
}

#[test]
fn a_script_step_pushes_the_agents_commit_and_waits_for_ci() {
    let (log, prompts) = fix_ci("7.7.41", &["red-0", "red-1"], WorkflowRunStatus::Completed);
    assert_eq!(
        log,
        ["wait", "agent", "push", "wait", "agent", "push", "wait"]
    );
    // Each round's agent reads what failed on the commit before it.
    for failed in [
        "- Test failed after 0 pushes",
        "- Test failed after 1 pushes",
    ] {
        assert!(prompts.contains(failed), "{failed}: {prompts}");
    }
}

#[test]
fn green_ci_starts_no_agent_and_pushes_nothing() {
    let (log, _) = fix_ci("7.7.42", &[], WorkflowRunStatus::Completed);
    assert_eq!(log, ["wait"]);
}

#[test]
fn a_fix_that_commits_nothing_fails_the_run_without_a_push() {
    let (log, _) = fix_ci("7.7.43", &["red", "no-commit"], WorkflowRunStatus::Failed);
    assert_eq!(log, ["wait", "agent"]);
}

#[test]
fn ci_that_stays_red_fails_the_run_after_three_fixes() {
    let (log, _) = fix_ci("7.7.44", &["red"], WorkflowRunStatus::Failed);
    let count = |line: &str| log.iter().filter(|l| *l == line).count();
    assert_eq!((count("agent"), count("push")), (3, 3), "{log:?}");
}
