//! `verify.wf` is a replaceable base child workflow (#3599): ticket-to-pr, iterate-pr and
//! quick-fix-pr run their checks through `call workflow verify`, and a repo that ships its own
//! `.conductor/workflows/verify.wf` replaces the whole loop.
//!
//! verify.wf calls `lint-fix` before its checks (#4113).
//!
//! The replacement tests are dry-run smokes of a caller over a fixture base that holds the
//! **real** `verify.wf` and `lint-fix.wf` with stub scripts and stub agents. A smoke skips script steps and
//! stops at the first agent step, so it shows which workflow was resolved and which steps it
//! contains, not the loop's behaviour; the failure path (`fail-verify.sh` exiting 1) is covered
//! by the script's own fixtures and the pipeline smokes, because the test harness can't stub an
//! agent through a full run. The lint tests at the end are real runs that stay on paths with
//! no agent step, so they do show the order, the failure and the resume.

use super::*;
use crate::pipeline::base_cache_root;
use crate::pipeline::resolve::install_fixture_base;
use crate::workflow::{smoke_run_workflow, SmokeResult};
use std::os::unix::fs::PermissionsExt;

struct Env {
    _tmp: tempfile::NamedTempFile,
    db_path: std::path::PathBuf,
    ws: tempfile::TempDir,
}

fn env(version: &str) -> Env {
    let (tmp, db_path) = make_standalone_db();
    let ws = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(ws.path().join(".conductor")).unwrap();
    std::fs::write(
        ws.path().join(".conductor/pipeline.toml"),
        format!("base = \"{version}\"\n"),
    )
    .unwrap();
    Env {
        _tmp: tmp,
        db_path,
        ws,
    }
}

fn write_repo_file(e: &Env, rel: &str, content: &str) {
    let path = e.ws.path().join(".conductor").join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, content).unwrap();
    if rel.starts_with("scripts/") {
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
}

const OK_SCRIPT: &str = "#!/bin/sh\necho '<<<FLOW_OUTPUT>>>'\n\
    echo '{\"markers\": [], \"context\": \"ok\"}'\necho '<<<END_FLOW_OUTPUT>>>'\n";

fn real(rel: &str) -> String {
    std::fs::read_to_string(format!("{}/../{rel}", env!("CARGO_MANIFEST_DIR")))
        .unwrap_or_else(|e| panic!("read {rel}: {e}"))
}

fn wf(name: &str, body: &str) -> String {
    format!(
        "workflow {name} {{\n meta {{ trigger = \"manual\" targets = [\"worktree\"] }}\n{body}\n}}\n"
    )
}

/// A base holding the real verify.wf and lint-fix.wf, the scripts they name as stubs, stub
/// fix-verify and lint-fix-impl agents, and the base's developer-context snippet, which the
/// fix steps load (#3601).
fn install_verify_base(version: &str) {
    let verify_wf = real(".conductor/workflows/verify.wf");
    let lint_fix_wf = real(".conductor/workflows/lint-fix.wf");
    let developer_context = real("pipeline/base-overrides/prompts/developer-context.md");
    install_fixture_base(
        &base_cache_root(),
        version,
        &[
            ("workflows/verify.wf", verify_wf.as_str()),
            ("workflows/lint-fix.wf", lint_fix_wf.as_str()),
            ("prompts/developer-context.md", developer_context.as_str()),
            ("scripts/verify.sh", OK_SCRIPT),
            ("scripts/fmt-fix.sh", OK_SCRIPT),
            ("scripts/verify-progress.sh", OK_SCRIPT),
            ("scripts/fail-verify.sh", OK_SCRIPT),
            ("scripts/analyze-lint.sh", OK_SCRIPT),
            ("scripts/lint-fix-progress.sh", OK_SCRIPT),
            (
                "agents/lint-fix-impl.md",
                "---\nrole: actor\n---\n\nStub: never called by these tests.\n",
            ),
            (
                "agents/fix-verify.md",
                "---\nrole: actor\n---\n\nStub: never called by a smoke.\n",
            ),
        ],
    );
}

/// Smoke the caller (`call workflow verify`, then a script) and return the run's pipeline
/// record plus every step name any run of the smoke executed.
fn smoke_caller(e: &Env) -> (Option<crate::workflow::RecordedPipeline>, Vec<String>) {
    write_repo_file(
        e,
        "workflows/caller.wf",
        &wf(
            "caller",
            " call workflow verify\n script after { run = \".conductor/scripts/after.sh\" }",
        ),
    );
    write_repo_file(e, "scripts/after.sh", OK_SCRIPT);
    let ws = e.ws.path().to_str().unwrap().to_string();
    let def = crate::workflow::load_def_by_name(&ws, &ws, "caller").expect("caller loads");
    let params = WorkflowExecStandalone {
        db_path: Some(e.db_path.clone()),
        ..WorkflowExecStandalone::new(
            Config::default(),
            def,
            ws.clone(),
            ws,
            WorkflowExecConfig::default(),
        )
    };
    let outcome = smoke_run_workflow(params);
    assert!(
        matches!(outcome.result, SmokeResult::Passed { .. }),
        "{:?}",
        outcome.result
    );
    let conn = crate::db::open_database(&e.db_path).unwrap();
    let id: String = conn
        .query_row(
            "SELECT id FROM workflow_runs WHERE workflow_name = 'caller'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let rec = crate::workflow::get_workflow_run_pipeline(&conn, &id).unwrap();
    let mut stmt = conn
        .prepare("SELECT step_name FROM workflow_run_steps")
        .unwrap();
    let steps = stmt
        .query_map([], |r| r.get::<_, String>(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    (rec, steps)
}

#[test]
fn the_base_verify_workflow_runs_when_the_repo_ships_none() {
    let version = "7.4.3";
    install_verify_base(version);
    let e = env(version);
    let (rec, steps) = smoke_caller(&e);
    assert!(steps.iter().any(|s| s == "verify"), "{steps:?}");
    assert!(steps.iter().any(|s| s == "after"), "{steps:?}");
    assert!(!steps.iter().any(|s| s == "repo-verify"), "{steps:?}");
    assert!(
        rec.expect("the base is recorded").overrides.is_empty(),
        "no override expected"
    );
}

#[test]
fn a_repo_verify_workflow_replaces_the_whole_loop_and_is_recorded_as_an_override() {
    let version = "7.4.4";
    install_verify_base(version);
    let e = env(version);
    write_repo_file(
        &e,
        "workflows/verify.wf",
        &wf(
            "verify",
            " script repo-verify { run = \".conductor/scripts/repo-verify.sh\" }",
        ),
    );
    write_repo_file(&e, "scripts/repo-verify.sh", OK_SCRIPT);
    let (rec, steps) = smoke_caller(&e);
    assert!(steps.iter().any(|s| s == "repo-verify"), "{steps:?}");
    assert!(steps.iter().any(|s| s == "after"), "{steps:?}");
    // None of the base loop's steps ran.
    for base_step in [
        "workflow:lint-fix",
        "analyze-lint",
        "verify",
        "fmt-fix-pre-reverify",
        "verify-progress",
        "fail-verify",
    ] {
        assert!(
            !steps.iter().any(|s| s == base_step),
            "{base_step}: {steps:?}"
        );
    }
    assert_eq!(
        rec.expect("the base is recorded").overrides,
        vec!["workflows/verify.wf".to_string()]
    );
}

/// The loop lives in verify.wf only: the three callers must not run verify.sh themselves.
#[test]
fn the_callers_run_verify_through_the_workflow_not_inline() {
    for name in ["ticket-to-pr", "iterate-pr", "quick-fix-pr"] {
        let src = real(&format!(".conductor/workflows/{name}.wf"));
        assert!(
            src.contains("call workflow verify"),
            "{name}.wf should call verify.wf"
        );
        assert!(
            !src.contains("scripts/verify.sh") && !src.contains("scripts/verify\""),
            "{name}.wf runs verify.sh inline"
        );
        assert!(
            !src.contains("fail-verify"),
            "{name}.wf carries the verify loop inline"
        );
    }
}

/// Run the caller for real on worktree `w1`, whose path is the test workspace so that a
/// resume finds the same files. The outcome is read from the stored rows.
fn run_caller(e: &Env) {
    let ws = e.ws.path().to_str().unwrap().to_string();
    {
        let conn = crate::db::open_database(&e.db_path).unwrap();
        conn.execute("UPDATE repos SET local_path = ?1 WHERE id = 'r1'", [&ws])
            .unwrap();
        conn.execute("UPDATE worktrees SET path = ?1 WHERE id = 'w1'", [&ws])
            .unwrap();
    }
    let def =
        runkon_flow::dsl::parse_workflow_str(&wf("caller", " call workflow verify"), "<test>")
            .unwrap();
    let params = WorkflowExecStandalone {
        worktree_id: Some("w1".to_string()),
        repo_id: Some("r1".to_string()),
        db_path: Some(e.db_path.clone()),
        ..WorkflowExecStandalone::new(
            Config::default(),
            def,
            ws.clone(),
            ws,
            WorkflowExecConfig::default(),
        )
    };
    let _ = crate::workflow::execute_workflow_standalone(&params);
}

fn resume_caller(e: &Env, from_step: Option<&str>) {
    let params = WorkflowResumeStandalone {
        config: Config::default(),
        workflow_run_id: runs_of(e, "caller")[0].id.clone(),
        model: None,
        runtime: None,
        from_step: from_step.map(String::from),
        restart: false,
        db_path: Some(e.db_path.clone()),
        conductor_bin_dir: None,
        shutdown: None,
        event_sinks: vec![],
        usage_admission: crate::workflow::UsageAdmission::Skip,
    };
    let _ = crate::workflow::resume_workflow_standalone(&params);
}

/// Every run of `workflow`, oldest first.
fn runs_of(e: &Env, workflow: &str) -> Vec<ConductorWorkflowRun> {
    let conn = crate::db::open_database(&e.db_path).unwrap();
    let mut stmt = conn
        .prepare("SELECT id FROM workflow_runs WHERE workflow_name = ?1 ORDER BY id")
        .unwrap();
    let ids: Vec<String> = stmt
        .query_map([workflow], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    ids.iter()
        .map(|id| {
            crate::workflow::get_workflow_run(&conn, id)
                .unwrap()
                .expect("run row")
        })
        .collect()
}

/// The names of the completed steps of run `run_id`, in order.
fn completed_steps(e: &Env, run_id: &str) -> Vec<String> {
    let conn = crate::db::open_database(&e.db_path).unwrap();
    crate::workflow::get_workflow_steps(&conn, run_id)
        .unwrap()
        .into_iter()
        .filter(|s| s.status == WorkflowStepStatus::Completed)
        .map(|s| s.step_name.clone())
        .collect()
}

/// A repo `lint-fix.wf` of one script step, so no agent is needed to reach its outcome.
fn write_repo_lint_fix(e: &Env, script: &str) {
    write_repo_file(
        e,
        "workflows/lint-fix.wf",
        &wf(
            "lint-fix",
            " script repo-lint { run = \".conductor/scripts/repo-lint.sh\" }",
        ),
    );
    write_repo_file(e, "scripts/repo-lint.sh", script);
}

#[test]
fn clean_lint_runs_before_verify_and_calls_no_agent() {
    let version = "7.4.5";
    install_verify_base(version);
    let e = env(version);
    run_caller(&e);

    let caller = &runs_of(&e, "caller")[0];
    assert_eq!(
        caller.status,
        WorkflowRunStatus::Completed,
        "{:?}",
        caller.error
    );
    assert_eq!(
        completed_steps(&e, &runs_of(&e, "lint-fix")[0].id),
        ["analyze-lint"]
    );
    // Code that doesn't compile is left to the checks and fix-verify.
    assert_eq!(
        runs_of(&e, "lint-fix")[0].inputs.get("compile_errors"),
        Some(&"defer".to_string())
    );
    assert_eq!(
        completed_steps(&e, &runs_of(&e, "verify")[0].id),
        ["workflow:lint-fix", "verify"]
    );
}

#[test]
fn a_lint_fix_is_formatted_before_verify() {
    let version = "7.4.6";
    install_verify_base(version);
    let e = env(version);
    write_repo_lint_fix(&e, &OK_SCRIPT.replace("[]", "[\"lint_fixed\"]"));
    run_caller(&e);

    let caller = &runs_of(&e, "caller")[0];
    assert_eq!(
        caller.status,
        WorkflowRunStatus::Completed,
        "{:?}",
        caller.error
    );
    assert_eq!(
        completed_steps(&e, &runs_of(&e, "verify")[0].id),
        ["workflow:lint-fix", "fmt-fix-post-lint", "verify"]
    );
}

/// A caller run that failed in lint-fix, whose cause is then fixed: the script passes once
/// the `fixed` file exists.
fn failed_in_lint_fix(version: &str) -> Env {
    install_verify_base(version);
    let e = env(version);
    let fixed = e.ws.path().join("fixed");
    write_repo_lint_fix(
        &e,
        &format!(
            "#!/bin/sh\n[ -f '{}' ] && exit 0\necho 'unfixable lint error' >&2\nexit 1\n",
            fixed.display()
        ),
    );
    run_caller(&e);

    let caller = &runs_of(&e, "caller")[0];
    assert_eq!(caller.status, WorkflowRunStatus::Failed);
    // The run's `error` only names the failed step; the explanation is on the step.
    let conn = crate::db::open_database(&e.db_path).unwrap();
    let steps = crate::workflow::get_workflow_steps(&conn, &caller.id).unwrap();
    let error = steps[0].result_text.as_deref().unwrap_or_default();
    assert!(error.contains("unfixable lint error"), "{error}");
    let verify_runs = runs_of(&e, "verify");
    assert_eq!(verify_runs.len(), 1);
    assert!(
        completed_steps(&e, &verify_runs[0].id).is_empty(),
        "no check runs after a lint failure"
    );

    std::fs::write(&fixed, "").unwrap();
    e
}

#[test]
fn an_unfixable_lint_error_fails_the_run_and_a_plain_resume_continues_the_same_child() {
    let e = failed_in_lint_fix("7.4.7");
    resume_caller(&e, None);

    let caller = &runs_of(&e, "caller")[0];
    assert_eq!(
        caller.status,
        WorkflowRunStatus::Completed,
        "{:?}",
        caller.error
    );
    let verify_runs = runs_of(&e, "verify");
    assert_eq!(verify_runs.len(), 1, "the failed child is resumed");
    assert_eq!(runs_of(&e, "lint-fix").len(), 1);
    assert_eq!(
        completed_steps(&e, &verify_runs[0].id),
        ["workflow:lint-fix", "verify"]
    );
}

#[test]
fn resuming_from_workflow_verify_after_a_lint_failure_starts_a_fresh_child() {
    let e = failed_in_lint_fix("7.4.8");
    resume_caller(&e, Some("workflow:verify"));

    let caller = &runs_of(&e, "caller")[0];
    assert_eq!(
        caller.status,
        WorkflowRunStatus::Completed,
        "{:?}",
        caller.error
    );
    let verify_runs = runs_of(&e, "verify");
    assert_eq!(verify_runs.len(), 2, "verify starts again");
    assert_eq!(
        completed_steps(&e, &verify_runs[1].id),
        ["workflow:lint-fix", "verify"]
    );
}
