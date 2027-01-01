//! verify.wf's stage loop (#4115), run for real: the **real** `verify.wf`, `verify-next.sh` and
//! `fail-verify.sh` over a fixture base, with a stub `verify.sh` that plays a scenario and a
//! stub agent (`agent_bin`) for `lint-fix-impl` and `fix-verify`.
//!
//! The scenario lives in a state directory. A stage fails when the file `fail-<stage>-<n>`
//! exists, `n` being the number of agent runs so far, with the JSON list in it as its failures;
//! it stops (exits 1) while `stop-<stage>` exists. The stub's summary (`VERIFY_SUMMARY=1`) adds
//! up the stage entries of `PRIOR_CONTEXTS` after the last `verify` entry, as the real one does.
//! `log` records each stage, summary, formatter and agent run.
//!
//! The pool a repo gives `verify-device` is attached to that step only: that is a test of
//! `resources.rs`, on the real verify.wf.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use super::replaceable_verify::{env, real, wf, Env, OK_SCRIPT};
use super::*;
use crate::pipeline::base_cache_root;
use crate::pipeline::resolve::install_fixture_base;

/// The stub verify.sh for the state directory `s`.
fn stub_verify(s: &Path) -> String {
    let s = s.display();
    format!(
        r#"#!/usr/bin/env bash
set -u
S='{s}'
fixes=$(cat "$S/fixes" 2>/dev/null || echo 0)
out() {{ echo '<<<FLOW_OUTPUT>>>'; printf '%s\n' "$1"; echo '<<<END_FLOW_OUTPUT>>>'; }}
if [ "${{VERIFY_SUMMARY:-}}" = 1 ]; then
  echo summary >> "$S/log"
  out "$(printf '%s' "${{PRIOR_CONTEXTS:-[]}}" | jq -c '
    def so: (.structured_output | if type == "string" then (try fromjson catch null) else . end);
    ([to_entries[] | select(.value.step == "verify") | .key] | last) as $i
    | (if $i == null then . else .[($i + 1):] end)
    | [.[] | select((.step // "") | startswith("verify-")) | so
       | select(type == "object" and has("stage"))] as $ran
    | ([$ran[] | select(.passed == false)] | first) as $bad
    | {{markers: (if $bad then ["has_failures"] else [] end),
       context: (if $bad then ("FAIL:\n[" + $bad.stage + "] " + ($bad.failures | join(", ")))
                 else "PASS: every stage." end),
       passed: ($bad == null and ($ran | length) == 4),
       failures: ($bad.failures // []), failure_count: (($bad.failures // []) | length),
       checks: [], smokes: [], leaky: [], fix_checks: "- Lint: `stub lint`",
       tested_sha: "", stage: "all",
       stages: [["build", "lint", "test", "device"][] as $s
         | ([$ran[] | select(.stage == $s)] | first) as $r
         | {{stage: $s, status: (if $r == null then "not_run" elif $r.passed then "pass" else "fail" end)}}]}}')"
  exit 0
fi
st="${{VERIFY_STAGE:?}}"
echo "$st" >> "$S/log"
if [ -e "$S/stop-$st" ]; then
  echo "stub: the $st stage stopped" >&2
  exit 1
fi
f="$S/fail-$st-$fixes"
if [ -e "$f" ]; then
  out "$(jq -c --arg st "$st" '{{markers: ["has_failures"], context: ("FAIL:\n[" + $st + "] " + join(", ")),
    passed: false, failures: ., failure_count: length, checks: [], smokes: [], leaky: [],
    fix_checks: "", tested_sha: "", stage: $st, stages: [{{stage: $st, status: "fail"}}]}}' "$f")"
else
  out "$(jq -cn --arg st "$st" '{{markers: [], context: "PASS", passed: true, failures: [],
    failure_count: 0, checks: [], smokes: [], leaky: [], fix_checks: "", tested_sha: "",
    stage: $st, stages: [{{stage: $st, status: "pass"}}]}}')"
fi
"#
    )
}

/// The stub formatter: logs `fmt` and passes.
fn stub_fmt(s: &Path) -> String {
    OK_SCRIPT.replacen("\n", &format!("\necho fmt >> '{}/log'\n", s.display()), 1)
}

/// The stub agent: counts the fix, logs `agent` and ends its turn as the Claude runtime's
/// stream-json does.
fn write_stub_agent(path: &Path, s: &Path) {
    let s = s.display();
    let init = r#"{"type":"system","subtype":"init","session_id":"s1","model":"stub"}"#;
    let result = r#"{"type":"result","result":"<<<FLOW_OUTPUT>>>\n{\"markers\":[],\"context\":\"fixed\"}\n<<<END_FLOW_OUTPUT>>>","session_id":"s1"}"#;
    let body = format!(
        "#!/bin/sh\n\
         n=$(cat '{s}/fixes' 2>/dev/null || echo 0)\n\
         echo $((n + 1)) > '{s}/fixes'\n\
         echo agent >> '{s}/log'\n\
         printf '%s\\n' '{init}'\n\
         printf '%s\\n' '{result}'\n"
    );
    std::fs::write(path, body).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// A test's workspace, base, state directory and stub agent.
struct Staged {
    e: Env,
    state: tempfile::TempDir,
    agent: PathBuf,
}

fn staged(version: &str) -> Staged {
    let state = tempfile::tempdir().unwrap();
    let verify_wf = real(".conductor/workflows/verify.wf");
    let verify_next = real(".conductor/scripts/verify-next.sh");
    let lib_path = real(".conductor/scripts/lib-path.sh");
    let lib_env_value = real(".conductor/scripts/lib-env-value.sh");
    let fail_verify = real(".conductor/scripts/fail-verify.sh");
    let developer_context = real("pipeline/base-overrides/prompts/developer-context.md");
    let change_report = real(".conductor/schemas/change-report.yaml");
    let verify = stub_verify(state.path());
    let fmt = stub_fmt(state.path());
    let agent_md = "---\nrole: actor\n---\n\nStub: the test's agent_bin answers.\n";
    install_fixture_base(
        &base_cache_root(),
        version,
        &[
            ("workflows/verify.wf", verify_wf.as_str()),
            ("prompts/developer-context.md", developer_context.as_str()),
            ("schemas/change-report.yaml", change_report.as_str()),
            ("scripts/verify.sh", verify.as_str()),
            ("scripts/lib-path.sh", lib_path.as_str()),
            ("scripts/lib-env-value.sh", lib_env_value.as_str()),
            ("scripts/verify-next.sh", verify_next.as_str()),
            ("scripts/fail-verify.sh", fail_verify.as_str()),
            ("scripts/fmt-fix.sh", fmt.as_str()),
            ("agents/lint-fix-impl.md", agent_md),
            ("agents/fix-verify.md", agent_md),
        ],
    );
    let agent = state.path().join("agent.sh");
    write_stub_agent(&agent, state.path());
    let st = Staged {
        e: env(version),
        state,
        agent,
    };
    // Worktree `w1` is the test workspace, so that a resume finds the same files.
    let ws = st.ws();
    let conn = crate::db::open_database(&st.e.db_path).unwrap();
    conn.execute("UPDATE repos SET local_path = ?1 WHERE id = 'r1'", [&ws])
        .unwrap();
    conn.execute("UPDATE worktrees SET path = ?1 WHERE id = 'w1'", [&ws])
        .unwrap();
    st
}

impl Staged {
    fn ws(&self) -> String {
        self.e.ws.path().to_str().unwrap().to_string()
    }

    /// Stage `stage` fails with `failures` after `fixes` agent runs.
    fn fail(&self, stage: &str, fixes: u32, failures: &[&str]) {
        std::fs::write(
            self.state.path().join(format!("fail-{stage}-{fixes}")),
            serde_json::to_string(failures).unwrap(),
        )
        .unwrap();
    }

    fn unfail(&self, stage: &str, fixes: u32) {
        std::fs::remove_file(self.state.path().join(format!("fail-{stage}-{fixes}"))).unwrap();
    }

    /// Stage `stage` stops (exits 1) until [`Staged::unstop`].
    fn stop(&self, stage: &str) {
        std::fs::write(self.state.path().join(format!("stop-{stage}")), "").unwrap();
    }

    fn unstop(&self, stage: &str) {
        std::fs::remove_file(self.state.path().join(format!("stop-{stage}"))).unwrap();
    }

    fn log(&self) -> Vec<String> {
        std::fs::read_to_string(self.state.path().join("log"))
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    fn params(&self, def: runkon_flow::dsl::WorkflowDef) -> WorkflowExecStandalone {
        let ws = self.ws();
        WorkflowExecStandalone {
            worktree_id: Some("w1".to_string()),
            repo_id: Some("r1".to_string()),
            db_path: Some(self.e.db_path.clone()),
            agent_bin: Some(self.agent.clone()),
            ..WorkflowExecStandalone::new(
                Config::default(),
                def,
                ws.clone(),
                ws,
                WorkflowExecConfig::default(),
            )
        }
    }

    /// Run verify.wf itself, from the base, with the stub agent.
    fn run_verify(&self) -> ConductorWorkflowRun {
        let ws = self.ws();
        let def = crate::workflow::load_def_by_name(&ws, &ws, "verify").expect("verify loads");
        let _ = crate::workflow::execute_workflow_standalone(&self.params(def));
        self.runs_of("verify").remove(0)
    }

    /// Run a caller of one `call workflow verify` step. Its child gets no stub agent, so only a
    /// scenario without a fix runs this way.
    fn run_caller(&self) -> ConductorWorkflowRun {
        let def =
            runkon_flow::dsl::parse_workflow_str(&wf("caller", " call workflow verify"), "<test>")
                .unwrap();
        let _ = crate::workflow::execute_workflow_standalone(&self.params(def));
        self.runs_of("caller").remove(0)
    }

    fn resume(&self, run_id: &str, from_step: Option<&str>) {
        let params = WorkflowResumeStandalone {
            config: Config::default(),
            workflow_run_id: run_id.to_string(),
            model: None,
            runtime: None,
            from_step: from_step.map(String::from),
            restart: false,
            db_path: Some(self.e.db_path.clone()),
            conductor_bin_dir: None,
            branch_build: None,
            shutdown: None,
            event_sinks: vec![],
            usage_admission: crate::workflow::UsageAdmission::Skip,
        };
        let _ = crate::workflow::resume_workflow_standalone(&params);
    }

    /// Every run of `workflow`, oldest first, read again from the database.
    fn runs_of(&self, workflow: &str) -> Vec<ConductorWorkflowRun> {
        let conn = crate::db::open_database(&self.e.db_path).unwrap();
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

    fn run(&self, id: &str) -> ConductorWorkflowRun {
        let conn = crate::db::open_database(&self.e.db_path).unwrap();
        crate::workflow::get_workflow_run(&conn, id)
            .unwrap()
            .expect("run row")
    }

    /// The names of the completed steps of run `run_id`, in order.
    fn completed(&self, run_id: &str) -> Vec<String> {
        let conn = crate::db::open_database(&self.e.db_path).unwrap();
        crate::workflow::get_workflow_steps(&conn, run_id)
            .unwrap()
            .into_iter()
            .filter(|s| s.status == WorkflowStepStatus::Completed)
            .map(|s| s.step_name.clone())
            .collect()
    }

    /// The error text of run `run_id`'s failed steps.
    fn failed_step_errors(&self, run_id: &str) -> String {
        let conn = crate::db::open_database(&self.e.db_path).unwrap();
        crate::workflow::get_workflow_steps(&conn, run_id)
            .unwrap()
            .into_iter()
            .filter(|s| s.status == WorkflowStepStatus::Failed)
            .map(|s| format!("{}: {}", s.step_name, s.result_text.unwrap_or_default()))
            .collect::<Vec<_>>()
            .join("\n")
    }
}

const PASS_ROUND: [&str; 5] = [
    "verify-build",
    "verify-lint",
    "verify-test",
    "verify-device",
    "verify",
];

fn steps(groups: &[&[&str]]) -> Vec<String> {
    groups
        .iter()
        .flat_map(|g| g.iter().map(|s| s.to_string()))
        .collect()
}

#[track_caller]
fn assert_completed(st: &Staged, run: &ConductorWorkflowRun) {
    assert_eq!(
        run.status,
        WorkflowRunStatus::Completed,
        "{:?}\n{}\nlog: {:?}",
        run.error,
        st.failed_step_errors(&run.id),
        st.log()
    );
}

// --- the design's three cases ---------------------------------------------------------------

#[test]
fn when_everything_passes_the_stages_run_in_order_and_no_agent_runs() {
    let st = staged("7.5.1");
    let run = st.run_verify();
    assert_completed(&st, &run);
    assert_eq!(st.completed(&run.id), PASS_ROUND);
    assert_eq!(st.log(), ["build", "lint", "test", "device", "summary"]);
}

#[test]
fn only_lint_fails_the_lint_agent_fixes_it_and_the_formatter_runs_before_the_next_round() {
    let st = staged("7.5.2");
    st.fail("lint", 0, &["clippy: unused import"]);
    let run = st.run_verify();
    assert_completed(&st, &run);
    assert_eq!(
        st.completed(&run.id),
        steps(&[
            &["verify-build", "verify-lint", "verify", "verify-next"],
            &["lint-fix-impl", "fmt-fix-post-lint"],
            &PASS_ROUND,
        ])
    );
    assert_eq!(
        st.log(),
        [
            "build", "lint", "summary", "agent", "fmt", "build", "lint", "test", "device",
            "summary"
        ]
    );
}

#[test]
fn a_device_failure_whose_fix_breaks_lint_goes_to_fix_verify_then_the_lint_agent() {
    let st = staged("7.5.3");
    st.fail("device", 0, &["ui: login"]);
    st.fail("lint", 1, &["clippy: needless borrow"]);
    let run = st.run_verify();
    assert_completed(&st, &run);
    assert_eq!(
        st.completed(&run.id),
        steps(&[
            &PASS_ROUND,
            &["verify-next", "fix-verify", "fmt-fix-pre-reverify"],
            &["verify-build", "verify-lint", "verify", "verify-next"],
            &["lint-fix-impl", "fmt-fix-post-lint"],
            &PASS_ROUND,
        ])
    );
}

// --- the limits -----------------------------------------------------------------------------

#[test]
fn the_same_failures_again_stop_the_run_at_fail_verify() {
    let st = staged("7.5.4");
    st.fail("test", 0, &["nextest: t1"]);
    st.fail("test", 1, &["nextest: t1"]);
    let run = st.run_verify();
    assert_eq!(run.status, WorkflowRunStatus::Failed);
    let round = [
        "verify-build",
        "verify-lint",
        "verify-test",
        "verify",
        "verify-next",
    ];
    assert_eq!(
        st.completed(&run.id),
        steps(&[&round, &["fix-verify", "fmt-fix-pre-reverify"], &round])
    );
    let errors = st.failed_step_errors(&run.id);
    assert!(errors.starts_with("fail-verify: "), "{errors}");
    assert!(errors.contains("same failures"), "{errors}");
    assert!(errors.contains("--from-step verify-build"), "{errors}");
}

#[test]
fn two_lint_fixes_are_the_most_a_verify_gets() {
    let st = staged("7.5.5");
    st.fail("lint", 0, &["clippy: a", "clippy: b", "clippy: c"]);
    st.fail("lint", 1, &["clippy: a", "clippy: b"]);
    st.fail("lint", 2, &["clippy: a"]);
    let run = st.run_verify();
    assert_eq!(run.status, WorkflowRunStatus::Failed);
    let round = ["verify-build", "verify-lint", "verify", "verify-next"];
    let fix = ["lint-fix-impl", "fmt-fix-post-lint"];
    assert_eq!(
        st.completed(&run.id),
        steps(&[&round, &fix, &round, &fix, &round])
    );
    assert!(
        st.failed_step_errors(&run.id)
            .contains("lint fixes are used up"),
        "{}",
        st.failed_step_errors(&run.id)
    );
}

#[test]
fn a_stage_skipped_in_a_round_leaves_no_marker_for_the_next() {
    let st = staged("7.5.6");
    // Round 1: lint fails. Round 2: the build fails, so lint and later are skipped. Round 3:
    // everything passes; round 1's lint failure must not count anywhere after it.
    st.fail("lint", 0, &["clippy: a"]);
    st.fail("build", 1, &["cargo build: E0308"]);
    let run = st.run_verify();
    assert_completed(&st, &run);
    assert_eq!(
        st.completed(&run.id),
        steps(&[
            &["verify-build", "verify-lint", "verify", "verify-next"],
            &["lint-fix-impl", "fmt-fix-post-lint"],
            &["verify-build", "verify", "verify-next"],
            &["fix-verify", "fmt-fix-pre-reverify"],
            &PASS_ROUND,
        ])
    );
}

// --- resume ---------------------------------------------------------------------------------

#[test]
fn a_stop_in_each_stage_resumes_with_a_plain_resume() {
    for (i, stage) in ["build", "lint", "test", "device"].iter().enumerate() {
        let st = staged(&format!("7.5.{}", 10 + i));
        st.stop(stage);
        let run = st.run_verify();
        assert_eq!(run.status, WorkflowRunStatus::Failed, "{stage}");
        st.unstop(stage);
        st.resume(&run.id, None);
        let run = st.run(&run.id);
        assert_completed(&st, &run);
        assert_eq!(st.completed(&run.id), PASS_ROUND, "{stage}");
    }
}

#[test]
fn a_stop_in_a_later_round_resumes_in_that_round() {
    let st = staged("7.5.20");
    st.fail("lint", 0, &["clippy: a"]);
    // Round 1 fails at lint and never reaches test, so the stop is in round 2, after the fix.
    st.stop("test");
    let run = st.run_verify();
    assert_eq!(run.status, WorkflowRunStatus::Failed);
    let fixes = std::fs::read_to_string(st.state.path().join("fixes")).unwrap();
    assert_eq!(fixes.trim(), "1");
    st.unstop("test");
    st.resume(&run.id, None);
    let run = st.run(&run.id);
    assert_completed(&st, &run);
    assert_eq!(
        st.completed(&run.id),
        steps(&[
            &["verify-build", "verify-lint", "verify", "verify-next"],
            &["lint-fix-impl", "fmt-fix-post-lint"],
            &PASS_ROUND,
        ])
    );
}

#[test]
fn after_fail_verify_a_plain_resume_fails_again_and_from_the_first_stage_starts_over() {
    let st = staged("7.5.21");
    st.fail("test", 0, &["nextest: t1"]);
    st.fail("test", 1, &["nextest: t1"]);
    let run = st.run_verify();
    assert_eq!(run.status, WorkflowRunStatus::Failed);

    // The cause is fixed by hand.
    st.unfail("test", 1);
    st.resume(&run.id, None);
    assert_eq!(st.run(&run.id).status, WorkflowRunStatus::Failed);

    let before = st.log().len();
    st.resume(&run.id, Some("verify-build"));
    let run = st.run(&run.id);
    assert_completed(&st, &run);
    // The loop started again at build and passed, with no further fix.
    assert_eq!(
        st.log()[before..],
        ["build", "lint", "test", "device", "summary"]
    );
}

#[test]
fn a_stop_in_a_stage_under_a_caller_resumes_the_same_child() {
    let st = staged("7.5.22");
    st.stop("lint");
    let caller = st.run_caller();
    assert_eq!(caller.status, WorkflowRunStatus::Failed);
    st.unstop("lint");
    st.resume(&caller.id, None);
    assert_completed(&st, &st.run(&caller.id));
    let children = st.runs_of("verify");
    assert_eq!(children.len(), 1, "the failed child is resumed");
    assert_eq!(st.completed(&children[0].id), PASS_ROUND);
}

#[test]
fn resuming_a_caller_from_workflow_verify_starts_a_fresh_child() {
    let st = staged("7.5.23");
    st.stop("test");
    let caller = st.run_caller();
    assert_eq!(caller.status, WorkflowRunStatus::Failed);
    st.unstop("test");
    st.resume(&caller.id, Some("workflow:verify"));
    assert_completed(&st, &st.run(&caller.id));
    let children = st.runs_of("verify");
    assert_eq!(children.len(), 2, "verify starts again");
    assert_eq!(st.completed(&children[1].id), PASS_ROUND);
}
