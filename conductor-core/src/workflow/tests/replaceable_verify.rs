//! `verify.wf` is a replaceable base child workflow (#3599): ticket-to-pr, iterate-pr and
//! quick-fix-pr run their checks through `call workflow verify`, and a repo that ships its own
//! `.conductor/workflows/verify.wf` replaces the whole loop.
//!
//! The replacement tests are dry-run smokes of a caller over a fixture base that holds the
//! **real** `verify.wf` with stub scripts and stub agents. A smoke skips script steps and stops
//! at the first agent step, so it shows which workflow was resolved and which steps it
//! contains, not the loop's behaviour. The stage loop's real runs, with a scenario-driven stub
//! verify.sh and a stub agent, are in `staged_verify.rs` (#4115).

use super::*;
use crate::pipeline::base_cache_root;
use crate::pipeline::resolve::install_fixture_base;
use crate::workflow::{smoke_run_workflow, SmokeResult};
use std::os::unix::fs::PermissionsExt;

pub(super) struct Env {
    pub(super) _tmp: TestDb,
    pub(super) db_path: std::path::PathBuf,
    pub(super) ws: tempfile::TempDir,
}

pub(super) fn env(version: &str) -> Env {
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

pub(super) fn write_repo_file(e: &Env, rel: &str, content: &str) {
    let path = e.ws.path().join(".conductor").join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, content).unwrap();
    if rel.starts_with("scripts/") {
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
}

pub(super) const OK_SCRIPT: &str = "#!/bin/sh\necho '<<<FLOW_OUTPUT>>>'\n\
    echo '{\"markers\": [], \"context\": \"ok\"}'\necho '<<<END_FLOW_OUTPUT>>>'\n";

pub(super) fn real(rel: &str) -> String {
    std::fs::read_to_string(format!("{}/../{rel}", env!("CARGO_MANIFEST_DIR")))
        .unwrap_or_else(|e| panic!("read {rel}: {e}"))
}

pub(super) fn wf(name: &str, body: &str) -> String {
    format!(
        "workflow {name} {{\n meta {{ trigger = \"manual\" targets = [\"worktree\"] }}\n{body}\n}}\n"
    )
}

/// A base holding the real verify.wf, the scripts it names as stubs, stub fix-verify and
/// lint-fix-impl agents, the base's developer-context snippet, which the fix steps load
/// (#3601), and fix-verify's output schema (#4365).
fn install_verify_base(version: &str) {
    let verify_wf = real(".conductor/workflows/verify.wf");
    let developer_context = real("pipeline/base-overrides/prompts/developer-context.md");
    let change_report = real(".conductor/schemas/change-report.yaml");
    install_fixture_base(
        &base_cache_root(),
        version,
        &[
            ("workflows/verify.wf", verify_wf.as_str()),
            ("prompts/developer-context.md", developer_context.as_str()),
            ("schemas/change-report.yaml", change_report.as_str()),
            ("scripts/verify.sh", OK_SCRIPT),
            ("scripts/fmt-fix.sh", OK_SCRIPT),
            ("scripts/verify-next.sh", OK_SCRIPT),
            ("scripts/fail-verify.sh", OK_SCRIPT),
            (
                "agents/lint-fix-impl.md",
                "---\nrole: actor\n---\n\nStub: never called by a smoke.\n",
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
    for stage in [
        "verify-build",
        "verify-lint",
        "verify-test",
        "verify-device",
        "verify",
    ] {
        assert!(steps.iter().any(|s| s == stage), "{stage}: {steps:?}");
    }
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
        "verify-build",
        "verify-lint",
        "verify-test",
        "verify-device",
        "verify",
        "verify-next",
        "fmt-fix-pre-reverify",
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
