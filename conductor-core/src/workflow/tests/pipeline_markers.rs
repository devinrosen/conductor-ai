//! The condition ticket-to-pr reads after `call workflow rebase-worktree` must be
//! reachable (#3536). A `call workflow` step's own markers are the child's last
//! completed step's markers, so the test runs the real `rebase-worktree.wf` with
//! stub scripts under the condition found in the real `ticket-to-pr.wf`.

use super::*;
use std::os::unix::fs::PermissionsExt;

fn emit(markers: &str) -> String {
    format!(
        "echo '<<<FLOW_OUTPUT>>>'\n\
         echo '{{\"markers\": [{markers}], \"context\": \"stub\"}}'\n\
         echo '<<<END_FLOW_OUTPUT>>>'\n"
    )
}

fn write_script(path: &std::path::Path, body: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, format!("#!/bin/sh\n{body}")).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// The `<step>.<marker>` of the `if` that follows `call workflow rebase-worktree`
/// in the real ticket-to-pr.wf.
fn ticket_to_pr_condition() -> String {
    let src = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../.conductor/workflows/ticket-to-pr.wf"
    ))
    .unwrap();
    let mut lines = src.lines();
    lines
        .by_ref()
        .find(|l| l.trim() == "call workflow rebase-worktree")
        .expect("ticket-to-pr.wf calls rebase-worktree");
    let cond = lines
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.starts_with('#'))
        .and_then(|l| l.strip_prefix("if "))
        .and_then(|l| l.strip_suffix('{'))
        .expect("an `if` follows call workflow rebase-worktree");
    cond.trim().to_string()
}

/// Run rebase-worktree with the given stub outputs, then the guarded step.
/// Returns whether the guarded (re-review) step ran.
fn rereview_runs(check: &str, sync: &str) -> bool {
    let (_tmp, db_path) = make_standalone_db();
    let ws = tempfile::tempdir().unwrap();
    let ws_str = ws.path().to_str().unwrap().to_string();
    let conn = crate::db::open_database(&db_path).unwrap();
    conn.execute("UPDATE repos SET local_path = ?1", [&ws_str])
        .unwrap();
    conn.execute("UPDATE worktrees SET path = ?1", [&ws_str])
        .unwrap();
    drop(conn);

    let wf_dir = ws.path().join(".conductor/workflows");
    std::fs::create_dir_all(&wf_dir).unwrap();
    // Copy the real workflow, minus the `as = "<bot>"` line: the test config has
    // no bots to resolve it against, and it doesn't affect marker flow.
    let child_src = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../.conductor/workflows/rebase-worktree.wf"
    ))
    .unwrap();
    let child_src: String = child_src
        .lines()
        .filter(|l| !l.trim_start().starts_with("as "))
        .map(|l| format!("{l}\n"))
        .collect();
    std::fs::write(wf_dir.join("rebase-worktree.wf"), child_src).unwrap();
    // The engine checks every agent the workflow names before it starts, so
    // resolve-conflicts must exist even though these stubs never reach it.
    let agents = ws.path().join(".conductor/agents");
    std::fs::create_dir_all(&agents).unwrap();
    std::fs::write(
        agents.join("resolve-conflicts.md"),
        "---\nrole: actor\n---\n\nStub: never called by these tests.\n",
    )
    .unwrap();
    let scripts = ws.path().join(".conductor/scripts");
    write_script(&scripts.join("check-mergeability.sh"), &emit(check));
    write_script(&scripts.join("sync-with-base.sh"), &emit(sync));
    write_script(
        &scripts.join("push-rebased.sh"),
        &emit("\"pulled_new_commits\""),
    );
    write_script(
        &ws.path().join("rereview.sh"),
        &format!("touch {ws_str}/rereview-ran\n"),
    );

    let cond = ticket_to_pr_condition();
    let parent_def = runkon_flow::dsl::parse_workflow_str(
        &format!(
            r#"workflow parent-wf {{
                meta {{ trigger = "manual" targets = ["worktree"] }}
                call workflow rebase-worktree
                if {cond} {{
                    script rereview {{ run = "{ws_str}/rereview.sh" }}
                }}
            }}"#
        ),
        "<test>",
    )
    .expect("parent workflow should parse");

    let params = crate::workflow::types::WorkflowExecStandalone {
        usage_admission: Default::default(),
        worktree_id: Some("w1".to_string()),
        repo_id: Some("r1".to_string()),
        db_path: Some(db_path),
        inputs: HashMap::from([("feature_base_branch".to_string(), "main".to_string())]),
        ..WorkflowExecStandalone::new(
            Config::default(),
            parent_def,
            ws_str.clone(),
            ws_str,
            crate::workflow::WorkflowExecConfig {
                poll_interval: std::time::Duration::from_millis(50),
                ..Default::default()
            },
        )
    };
    let result =
        crate::workflow::execute_workflow_standalone(&params).expect("parent run should start");
    assert!(result.all_succeeded, "parent run should succeed");
    ws.path().join("rereview-ran").exists()
}

#[test]
fn conflict_driven_rebase_triggers_rereview() {
    assert!(rereview_runs("\"has_conflicts\"", ""));
}

#[test]
fn mergeable_pr_skips_rereview() {
    assert!(!rereview_runs("", ""));
}

#[test]
fn up_to_date_branch_skips_rereview() {
    assert!(!rereview_runs("\"has_conflicts\"", "\"is_up_to_date\""));
}
