//! The device stage once at the end of a review (#4117, decision 9 of the verify-in-stages
//! design), run for real: the **real** `verify.wf`, `verify-at-approval.wf`, `device-pending.sh`,
//! `lib-path.sh`, `verify-next.sh` and `fail-verify.sh` over a fixture base, with a stub
//! `verify.sh`, stub push scripts, a stub `review-pr` workflow and a stub agent for the fixes.
//!
//! The stub verify.sh keeps the device stage's state in a directory. While `device-covered`
//! exists a file the stage covers changed since it last passed: the stage then defers with
//! `VERIFY_DEFER` (logging `device-deferred` and emitting `device_pending`), and otherwise runs
//! (logging `device`, failing while `fail-device-<n>` exists, `n` being the agent runs so far)
//! and a pass removes the file. With `VERIFY_EARLY` (#4470) it runs the early check instead
//! (logging `device-early`, failing while `fail-device-<n>` exists): a pass keeps
//! `device-covered` and emits `device_pending`, as the runner does. Without it the stage is skipped (`device-skipped`). With
//! `no-device` the repo has no device checks (`device-none`). The other stages log their name.
//! `fixes` counts the agent's fixes and `pushed` the fixes the stub push has pushed.
//!
//! The structural tests read the real callers: iterate-pr and quick-fix-pr defer the device stage
//! after review fixes and run verify-at-approval at the end, ticket-to-pr's pre-PR verify doesn't
//! defer, and prepare-merge checks the stage before the acceptance verification.
//!
//! The checks before the acceptance agent (#4364): the real `reverify-acceptance-fix.wf` with a
//! stub acceptance-checks.sh, which logs its part and its split (#4400) and fails while
//! `fail-<part>` exists, and a stub check-proof.sh (#4365), which logs the tests it got and fails
//! while `fail-proof` exists. A resume after a stop in the wait step or the checks step, and one of
//! a run created with the definition from before the split.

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
result() {{ # STAGE PASSED STATUS MARKERS NOTE
  jq -cn --arg st "$1" --argjson ok "$2" --arg status "$3" --argjson m "$4" --arg note "$5" \
    '{{markers: $m, context: (if $ok then "PASS" else "FAIL:\n[" + $st + "] broken" end),
      passed: $ok, failures: (if $ok then [] else [$st + ": broken"] end),
      failure_count: (if $ok then 0 else 1 end), checks: [], smokes: [], leaky: [],
      fix_checks: "", tested_sha: "", stage: $st,
      stages: [{{stage: $st, status: $status, seconds: 0}} + (if $note == "" then {{}} else {{note: $note}} end)]}}'
}}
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
         | {{stage: $s, status: (if $r == null then "not_run" elif $r.passed then ($r.stages[0].status // "pass") else "fail" end)}}]}}')"
  exit 0
fi
st="${{VERIFY_STAGE:?}}"
if [ "$st" != device ]; then
  echo "$st" >> "$S/log"
  out "$(result "$st" true pass '[]' '')"
  exit 0
fi
if [ -e "$S/no-device" ]; then
  echo device-none >> "$S/log"
  out "$(result device true pass '[]' 'nothing to run')"
elif [ ! -e "$S/device-covered" ]; then
  echo device-skipped >> "$S/log"
  out "$(result device true pass '[]' 'skipped: files unchanged since it passed at 0123456789ab')"
elif [ "${{VERIFY_DEFER:-}}" = true ] || [ "${{VERIFY_DEFER:-}}" = 1 ]; then
  echo device-deferred >> "$S/log"
  out "$(result device true deferred '["device_pending"]' 'deferred: left for the end of the review; last passed at 0123456789ab')"
elif [ "${{VERIFY_EARLY:-}}" = true ] || [ "${{VERIFY_EARLY:-}}" = 1 ]; then
  echo device-early >> "$S/log"
  if [ -e "$S/fail-device-$fixes" ]; then
    out "$(result device false fail '["has_failures"]' 'early: ran the early check `ui.sh --smoke`; the full one (`ui.sh`) runs at approval')"
  else
    out "$(result device true deferred '["device_pending"]' 'early: ran the early check `ui.sh --smoke`; the full one (`ui.sh`) runs at approval')"
  fi
elif [ -e "$S/fail-device-$fixes" ]; then
  echo device >> "$S/log"
  out "$(result device false fail '["has_failures"]' '')"
else
  echo device >> "$S/log"
  rm -f "$S/device-covered"
  out "$(result device true pass '[]' '')"
fi
"#
    )
}

/// A stub script that logs `name` and passes.
fn logging(s: &Path, name: &str) -> String {
    OK_SCRIPT.replacen(
        "\n",
        &format!("\necho {name} >> '{}/log'\n", s.display()),
        1,
    )
}

/// The stub update-pr-smokes.sh: logs `update-pr-smokes`, or `update-pr-smokes only-head` for
/// record-verified-head's run with ONLY_PR_HEAD (#4412), and passes.
fn stub_smokes(s: &Path) -> String {
    OK_SCRIPT.replacen(
        "\n",
        &format!(
            "\nif [ \"${{ONLY_PR_HEAD:-}}\" = true ]; then echo 'update-pr-smokes only-head' >> '{s}/log'; \
             else echo update-pr-smokes >> '{s}/log'; fi\n",
            s = s.display()
        ),
        1,
    )
}

/// The stub push (both the caller's and verify-at-approval's): pushes, logging `push` and
/// emitting pushed_new_commits, when the agent made a fix it hasn't pushed; else logs
/// `push-nothing`.
fn stub_push(s: &Path) -> String {
    let s = s.display();
    format!(
        r#"#!/usr/bin/env bash
S='{s}'
fixes=$(cat "$S/fixes" 2>/dev/null || echo 0)
pushed=$(cat "$S/pushed" 2>/dev/null || echo 0)
echo '<<<FLOW_OUTPUT>>>'
if [ "$fixes" -gt "$pushed" ]; then
  echo "$fixes" > "$S/pushed"
  echo push >> "$S/log"
  echo '{{"markers": ["pushed_new_commits"], "context": "pushed"}}'
else
  echo push-nothing >> "$S/log"
  echo '{{"markers": [], "context": "nothing to push"}}'
fi
echo '<<<END_FLOW_OUTPUT>>>'
"#
    )
}

/// The stub unpushed-commits: has_unpushed_commits when a fix isn't pushed yet.
fn stub_unpushed(s: &Path) -> String {
    let s = s.display();
    format!(
        r#"#!/usr/bin/env bash
S='{s}'
fixes=$(cat "$S/fixes" 2>/dev/null || echo 0)
pushed=$(cat "$S/pushed" 2>/dev/null || echo 0)
echo '<<<FLOW_OUTPUT>>>'
if [ "$fixes" -gt "$pushed" ]; then
  echo '{{"markers": ["has_unpushed_commits"], "context": "a fix to push"}}'
else
  echo '{{"markers": [], "context": "nothing to push"}}'
fi
echo '<<<END_FLOW_OUTPUT>>>'
"#
    )
}

/// The stub review-pr workflow: logs `review <scope>`.
const STUB_REVIEW_PR: &str = r#"workflow review-pr {
  meta { trigger = "manual" targets = ["worktree"] }
  inputs {
    scope default = "auto"
    since default = ""
  }
  script log-review {
    run = ".conductor/scripts/log-review"
    env = { SCOPE = "{{scope}}" }
  }
}
"#;

fn stub_log_review(s: &Path) -> String {
    format!(
        "#!/bin/sh\necho \"review $SCOPE\" >> '{}/log'\necho '<<<FLOW_OUTPUT>>>'\n\
         echo '{{\"markers\": [], \"context\": \"reviewed\"}}'\necho '<<<END_FLOW_OUTPUT>>>'\n",
        s.display()
    )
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

struct Device {
    e: Env,
    state: tempfile::TempDir,
    agent: PathBuf,
}

fn device(version: &str) -> Device {
    let state = tempfile::tempdir().unwrap();
    let s = state.path();
    let verify_wf = real(".conductor/workflows/verify.wf");
    // Minus the push's `as = "developer"`: the test config has no bots to resolve it against
    // (as in pipeline_markers.rs), and it doesn't affect the flow.
    let at_approval_wf: String = real(".conductor/workflows/verify-at-approval.wf")
        .lines()
        .filter(|l| !l.trim_start().starts_with("as "))
        .map(|l| format!("{l}\n"))
        .collect();
    let at_approval_review_wf: String = real(".conductor/workflows/verify-at-approval-review.wf")
        .lines()
        .filter(|l| !l.trim_start().starts_with("as "))
        .map(|l| format!("{l}\n"))
        .collect();
    let device_pending = real(".conductor/scripts/device-pending.sh");
    let lib_path = real(".conductor/scripts/lib-path.sh");
    let lib_env_value = real(".conductor/scripts/lib-env-value.sh");
    let verify_next = real(".conductor/scripts/verify-next.sh");
    let fail_verify = real(".conductor/scripts/fail-verify.sh");
    let developer_context = real("pipeline/base-overrides/prompts/developer-context.md");
    let change_report = real(".conductor/schemas/change-report.yaml");
    let verify = stub_verify(s);
    let fmt = logging(s, "fmt");
    let smokes = stub_smokes(s);
    let push = stub_push(s);
    let unpushed = stub_unpushed(s);
    let log_review = stub_log_review(s);
    let agent_md = "---\nrole: actor\n---\n\nStub: the test's agent_bin answers.\n";
    install_fixture_base(
        &base_cache_root(),
        version,
        &[
            ("workflows/verify.wf", verify_wf.as_str()),
            ("workflows/verify-at-approval.wf", at_approval_wf.as_str()),
            (
                "workflows/verify-at-approval-review.wf",
                at_approval_review_wf.as_str(),
            ),
            ("workflows/review-pr.wf", STUB_REVIEW_PR),
            ("prompts/developer-context.md", developer_context.as_str()),
            ("schemas/change-report.yaml", change_report.as_str()),
            ("scripts/verify.sh", verify.as_str()),
            ("scripts/device-pending.sh", device_pending.as_str()),
            ("scripts/lib-path.sh", lib_path.as_str()),
            ("scripts/lib-env-value.sh", lib_env_value.as_str()),
            ("scripts/verify-next.sh", verify_next.as_str()),
            ("scripts/fail-verify.sh", fail_verify.as_str()),
            ("scripts/fmt-fix.sh", fmt.as_str()),
            ("scripts/update-pr-smokes.sh", smokes.as_str()),
            ("scripts/push.sh", push.as_str()),
            ("scripts/unpushed-commits.sh", unpushed.as_str()),
            ("scripts/log-review.sh", log_review.as_str()),
            ("agents/lint-fix-impl.md", agent_md),
            ("agents/fix-verify.md", agent_md),
        ],
    );
    let agent = s.join("agent.sh");
    write_stub_agent(&agent, s);
    let d = Device {
        e: env(version),
        state,
        agent,
    };
    let ws = d.ws();
    let conn = crate::db::open_database(&d.e.db_path).unwrap();
    conn.execute("UPDATE repos SET local_path = ?1 WHERE id = 'r1'", [&ws])
        .unwrap();
    conn.execute("UPDATE worktrees SET path = ?1 WHERE id = 'w1'", [&ws])
        .unwrap();
    d
}

impl Device {
    fn ws(&self) -> String {
        self.e.ws.path().to_str().unwrap().to_string()
    }

    fn touch(&self, name: &str) {
        std::fs::write(self.state.path().join(name), "").unwrap();
    }

    /// A commit changes a file the device stage covers.
    fn cover(&self) {
        self.touch("device-covered");
    }

    fn log(&self) -> Vec<String> {
        std::fs::read_to_string(self.state.path().join("log"))
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    /// How many lines of the log are `line`.
    fn count(&self, line: &str) -> usize {
        self.log().iter().filter(|l| *l == line).count()
    }

    fn run_def(&self, def: runkon_flow::dsl::WorkflowDef, inputs: &[(&str, &str)]) {
        let ws = self.ws();
        let params = WorkflowExecStandalone {
            worktree_id: Some("w1".to_string()),
            repo_id: Some("r1".to_string()),
            db_path: Some(self.e.db_path.clone()),
            agent_bin: Some(self.agent.clone()),
            inputs: inputs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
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

    /// Run the base's workflow `name` with `inputs`; its newest run.
    fn run(&self, name: &str, inputs: &[(&str, &str)]) -> ConductorWorkflowRun {
        let ws = self.ws();
        let def = crate::workflow::load_def_by_name(&ws, &ws, name).expect("workflow loads");
        self.run_def(def, inputs);
        self.runs_of(name).pop().expect("a run")
    }

    /// Every run of `workflow`, oldest first.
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

#[track_caller]
fn assert_completed(d: &Device, run: &ConductorWorkflowRun) {
    assert_eq!(
        run.status,
        WorkflowRunStatus::Completed,
        "{:?}\n{}\nlog: {:?}",
        run.error,
        d.failed_step_errors(&run.id),
        d.log()
    );
}

const DEFER: [(&str, &str); 1] = [("defer_device", "true")];
const EARLY: [(&str, &str); 1] = [("early_device", "true")];

// --- real runs ------------------------------------------------------------------------------

#[test]
fn with_two_rounds_of_review_fixes_the_device_stage_runs_before_the_pr_and_once_at_approval() {
    let d = device("7.6.1");
    d.cover();
    // Before the PR: all four stages.
    assert_completed(&d, &d.run("verify", &[]));
    // Two rounds of review fixes that touch covered files: deferred, and still a pass.
    for _ in 0..2 {
        d.cover();
        let run = d.run("verify", &DEFER);
        assert_completed(&d, &run);
    }
    assert_eq!(d.count("device-deferred"), 2);
    assert_eq!(d.count("device"), 1);
    // The approval: once.
    let run = d.run("verify-at-approval", &[]);
    assert_completed(&d, &run);
    assert_eq!(d.count("device"), 2, "{:?}", d.log());
    let steps = d.completed(&run.id);
    assert!(steps.contains(&"device-pending".to_string()), "{steps:?}");
    assert!(steps.contains(&"workflow:verify".to_string()), "{steps:?}");
    assert!(
        !steps.contains(&"push".to_string()),
        "nothing to push: {steps:?}"
    );
    // Nothing more is pending.
    let run = d.run("verify-at-approval", &[]);
    assert_completed(&d, &run);
    assert_eq!(d.count("device"), 2);
}

#[test]
fn an_early_check_before_the_pr_leaves_the_full_one_for_approval_even_with_no_review_change() {
    let d = device("7.6.21");
    d.cover();
    // ticket-to-pr's verify: the early check, not the full one.
    assert_completed(&d, &d.run("verify", &EARLY));
    assert_eq!(
        d.log(),
        ["build", "lint", "test", "device-early", "summary"]
    );
    // The review changed nothing; the approval runs the full check once.
    let run = d.run("verify-at-approval", &[]);
    assert_completed(&d, &run);
    assert_eq!(d.count("device"), 1, "{:?}", d.log());
    assert_eq!(d.count("device-early"), 1);
    let steps = d.completed(&run.id);
    assert!(steps.contains(&"workflow:verify".to_string()), "{steps:?}");
    // Nothing more is pending.
    let run = d.run("verify-at-approval", &[]);
    assert_completed(&d, &run);
    assert_eq!(d.count("device"), 1);
}

#[test]
fn a_failing_early_check_reaches_the_fix_agent_and_the_next_round_runs_it_again() {
    let d = device("7.6.22");
    d.cover();
    d.touch("fail-device-0");
    let run = d.run("verify", &EARLY);
    assert_completed(&d, &run);
    assert_eq!(
        d.log(),
        [
            "build",
            "lint",
            "test",
            "device-early",
            "summary",
            "agent",
            "fmt",
            "build",
            "lint",
            "test",
            "device-early",
            "summary",
        ]
    );
    assert_eq!(d.count("device"), 0, "never the full check");
    // The fix agent was fix-verify, called for the failed device stage.
    let steps = d.completed(&run.id);
    assert!(steps.contains(&"fix-verify".to_string()), "{steps:?}");
}

#[test]
fn without_early_device_verify_runs_the_full_check() {
    let d = device("7.6.23");
    d.cover();
    assert_completed(&d, &d.run("verify", &[]));
    assert_eq!(d.count("device"), 1);
    assert_eq!(d.count("device-early"), 0);
    // Its pass is remembered: nothing is pending at approval.
    let run = d.run("verify-at-approval", &[]);
    assert_completed(&d, &run);
    assert_eq!(d.count("device"), 1);
    assert_eq!(d.completed(&run.id), ["device-pending"]);
}

#[test]
fn review_fixes_that_touch_no_covered_file_never_run_it_again() {
    let d = device("7.6.2");
    d.cover();
    assert_completed(&d, &d.run("verify", &[]));
    assert_completed(&d, &d.run("verify", &DEFER));
    assert_eq!(d.count("device-skipped"), 1);
    assert_eq!(d.count("device-deferred"), 0);
    let runs = d.runs_of("verify").len();
    let run = d.run("verify-at-approval", &[]);
    assert_completed(&d, &run);
    assert_eq!(d.runs_of("verify").len(), runs, "no verify at approval");
    assert_eq!(d.count("device"), 1);
    assert_eq!(d.completed(&run.id), ["device-pending"]);
}

#[test]
fn a_device_fix_pushed_at_approval_goes_round_the_callers_loop_again() {
    let d = device("7.6.3");
    d.cover();
    d.touch("fail-device-0");
    // iterate-pr's shape: an end-of-cycle push, then verify-at-approval when it pushed nothing,
    // in a loop while push.pushed_new_commits.
    let caller = wf(
        "caller",
        r#" do {
    max_iterations = 4
    on_max_iter    = fail
    script push { run = ".conductor/scripts/push" }
    unless push.pushed_new_commits {
      call workflow verify-at-approval
    }
  } while push.pushed_new_commits"#,
    );
    let def = runkon_flow::dsl::parse_workflow_str(&caller, "<test>").unwrap();
    d.run_def(def, &[]);
    let run = d.runs_of("caller").pop().unwrap();
    assert_completed(&d, &run);
    // Cycle 1: the device stage fails, is fixed and passes, and the fix is pushed by the child's
    // push step; cycle 2 pushes nothing and finds nothing pending.
    assert_eq!(d.runs_of("verify-at-approval").len(), 2, "{:?}", d.log());
    assert_eq!(
        d.log(),
        [
            "push-nothing",
            "device-deferred",
            "build",
            "lint",
            "test",
            "device",
            "summary",
            "agent",
            "fmt",
            "build",
            "lint",
            "test",
            "device",
            "summary",
            "push",
            "update-pr-smokes",
            "push-nothing",
            "device-skipped",
        ]
    );
}

#[test]
fn a_device_fix_at_approval_is_reviewed_when_review_is_on() {
    let d = device("7.6.4");
    d.cover();
    d.touch("fail-device-0");
    let run = d.run("verify-at-approval-review", &[]);
    assert_completed(&d, &run);
    let log = d.log();
    let push = log.iter().position(|l| l == "push").expect("pushed");
    let review = log
        .iter()
        .position(|l| l == "review incremental")
        .expect("reviewed incrementally");
    assert!(push < review, "{log:?}");
    assert_eq!(d.count("device"), 2);
    // A pushed fix keeps the plain update-pr-smokes after the push, and nothing else (#4412).
    let smokes = log
        .iter()
        .position(|l| l == "update-pr-smokes")
        .expect("the record after the push");
    assert!(push < smokes && smokes < review, "{log:?}");
    assert_eq!(d.count("update-pr-smokes only-head"), 0, "{log:?}");
}

#[test]
fn a_device_pass_with_nothing_to_push_records_the_head() {
    for (n, workflow) in ["verify-at-approval", "verify-at-approval-review"]
        .into_iter()
        .enumerate()
    {
        let d = device(&format!("7.6.{}", 11 + n));
        d.cover();
        let run = d.run(workflow, &[]);
        assert_completed(&d, &run);
        // The device stage passed on the head as it is: nothing pushed, nothing reviewed, and
        // the pass recorded by record-verified-head with ONLY_PR_HEAD.
        assert_eq!(
            d.log(),
            [
                "device-deferred",
                "build",
                "lint",
                "test",
                "device",
                "summary",
                "update-pr-smokes only-head",
            ],
            "{workflow}"
        );
        let steps = d.completed(&run.id);
        assert!(
            steps.contains(&"record-verified-head".to_string()),
            "{workflow}: {steps:?}"
        );
        assert!(
            !steps.contains(&"push".to_string()),
            "{workflow}: {steps:?}"
        );
        assert!(
            !steps.contains(&"update-pr-smokes".to_string()),
            "{workflow}: {steps:?}"
        );
    }
}

#[test]
fn a_repo_without_device_checks_never_defers_and_runs_nothing_at_approval() {
    let d = device("7.6.5");
    d.touch("no-device");
    assert_completed(&d, &d.run("verify", &[]));
    assert_completed(&d, &d.run("verify", &DEFER));
    let run = d.run("verify-at-approval", &[]);
    assert_completed(&d, &run);
    assert_eq!(d.completed(&run.id), ["device-pending"]);
    assert_eq!(d.runs_of("verify").len(), 2);
    assert_eq!(d.count("device-none"), 3, "{:?}", d.log());
    assert_eq!(d.count("device-deferred"), 0);
}

// --- the checks before the acceptance agent ------------------------------------------------

/// The stub acceptance-checks.sh. It logs `checks:<PART>:<SPLIT>`. Without SPLIT, and as the
/// wait step (SPLIT=wait) while `all-covered` exists, it is the whole step: `checks` leaves a
/// device check while `device-left` exists and fails while `fail-<part>` exists. Otherwise the
/// wait step hands over (#4400): checks_left, device_checks_left while `device-left` exists, and
/// ci_evidence `from-wait`. The checks step (SPLIT=run) adds the CI_EVIDENCE it got to
/// `ci-evidence`. A step stops once while `fail-once-<SPLIT, or whole>` exists.
const STUB_ACCEPTANCE_CHECKS: &str = r#"#!/bin/sh
S='@S'
# Only the checks part has a SPLIT. The step's own env is the whole truth: an SPLIT in the
# environment of whoever runs the tests (the verifier's reruns run inside a SPLIT=run step) must
# not reach the device step.
split="${SPLIT:-}"
[ "$PART" = checks ] || split=""
echo "checks:$PART:$split" >> "$S/log"
if [ "$PART" = checks ] && [ -e "$S/fail-once-${split:-whole}" ]; then
  rm "$S/fail-once-${split:-whole}"
  echo "FLOW_STOP: stopped in the $split step" >&2
  exit 1
fi
[ "$split" != run ] || printf '%s\n' "${CI_EVIDENCE:-}" >> "$S/ci-evidence"
markers=''
report=''
table='table'
proof='listed'
ci=''
if [ "$split" = wait ] && [ ! -e "$S/all-covered" ]; then
  markers='"checks_left"'
  if [ -e "$S/device-left" ]; then markers="$markers, \"device_checks_left\""; fi
  table=''
  proof=''
  ci='from-wait'
else
  if [ "$PART" = checks ] && [ -e "$S/device-left" ]; then markers='"device_checks_left"'; fi
  if [ -e "$S/fail-$PART" ]; then markers='"suites_failed"'; report="$PART failed"; fi
fi
echo '<<<FLOW_OUTPUT>>>'
echo "{\"markers\": [$markers], \"context\": \"ran\", \"suite_report\": \"$report\", \"checks_report\": \"$table\", \"device_report\": \"\", \"checks_evidence\": \"\", \"proof_tests\": \"$proof\", \"ci_evidence\": \"$ci\"}"
echo '<<<END_FLOW_OUTPUT>>>'
"#;

/// The stub check-proof.sh: a listed test failed while `fail-proof` exists.
const STUB_CHECK_PROOF: &str = r#"#!/bin/sh
echo "proof:$PROOF_TESTS" >> '@S/log'
markers=''
report=''
if [ -e '@S/fail-proof' ]; then markers='"suites_failed"'; report='proof failed'; fi
echo '<<<FLOW_OUTPUT>>>'
echo "{\"markers\": [$markers], \"context\": \"compared\", \"suite_report\": \"$report\", \"proof_report\": \"\"}"
echo '<<<END_FLOW_OUTPUT>>>'
"#;

const STUB_POST_VERIFICATION: &str = r#"#!/bin/sh
echo "post:$SUITE_REPORT" >> '@S/log'
echo '<<<FLOW_OUTPUT>>>'
echo '{"markers": [], "context": "posted"}'
echo '<<<END_FLOW_OUTPUT>>>'
"#;

/// The stub wait-criterion-checks.sh (#4521): logs that it ran, after the agent.
const STUB_CRITERION_CHECKS: &str = r#"#!/bin/sh
echo "criterion-checks" >> '@S/log'
echo '<<<FLOW_OUTPUT>>>'
echo '{"markers": [], "context": "waited"}'
echo '<<<END_FLOW_OUTPUT>>>'
"#;

/// reverify-acceptance-fix.wf as it was before its checks were split into a wait step and a
/// checks step (#4400), without its comments: a run created then has this definition stored.
const ONE_STEP_REVERIFY: &str = r#"workflow reverify-acceptance-fix {
  meta {
    description = "verify-and-merge: verify every acceptance criterion again after the one fix of a failed verification"
    trigger     = "manual"
    targets     = ["worktree"]
    group       = "Development"
  }

  inputs {
    first_verification required
    pr_number          required
    head_sha           required
    base_branch        required
    linked_issues      default = ""
    suites_from        default = ""
    sent_back          default = ""
  }

  script fixed-checks {
    run     = ".conductor/scripts/acceptance-checks"
    env     = { PART = "checks" SPLIT = "" MERGED_FROM = "{{suites_from}}" HEAD_SHA = "{{head_sha}}" PR_NUMBER = "{{pr_number}}" BASE_BRANCH = "{{base_branch}}" DRY_RUN = "{{dry_run}}" }
    timeout = 9000
  }

  unless fixed-checks.suites_failed {
    if fixed-checks.device_checks_left {
      script fixed-suites {
        run     = ".conductor/scripts/acceptance-checks"
        env     = { PART = "device" MERGED_FROM = "{{suites_from}}" HEAD_SHA = "{{head_sha}}" PR_NUMBER = "{{pr_number}}" BASE_BRANCH = "{{base_branch}}" EVIDENCE = "{{checks_evidence}}" DRY_RUN = "{{dry_run}}" }
        timeout = 5400
      }
    }

    unless fixed-suites.suites_failed {
      script check-fixed-proof {
        run = ".conductor/scripts/check-proof"
        env = { PR_NUMBER = "{{pr_number}}" LINKED_ISSUES = "{{linked_issues}}" PROOF_TESTS = "{{proof_tests}}" DEVICE_PROOF_TESTS = "{{device_proof_tests}}" HEAD_SHA = "{{head_sha}}" DRY_RUN = "{{dry_run}}" }
      }

      unless check-fixed-proof.suites_failed {
        call verify-acceptance {
          output  = "verify-acceptance"
          retries = 1
        }
      }
    }
  }

  script post-fixed-verification {
    run = ".conductor/scripts/post-verification"
    env = { PRIOR_OUTPUT = "{{prior_output}}" SUITE_REPORT = "{{suite_report}}" CHECKS_REPORT = "{{checks_report}}" DEVICE_REPORT = "{{device_report}}" PR_NUMBER = "{{pr_number}}" HEAD_SHA = "{{head_sha}}" DRY_RUN = "{{dry_run}}" AFTER_FIX = "true" TRUSTED_REVIEW_BOTS = "conductor-ai-reviewer[bot]" }
  }
}
"#;

const REVERIFY_INPUTS: [(&str, &str); 4] = [
    ("first_verification", "{}"),
    ("pr_number", "7"),
    ("head_sha", "0123456789abcdef0123456789abcdef01234567"),
    ("base_branch", "main"),
];

/// `src` minus the bots' `as` (see `device`) and the schema the stub agent's output doesn't have.
fn without_as_and_output(src: &str) -> String {
    src.lines()
        .filter(|l| {
            let l = l.trim_start();
            !l.starts_with("as ") && !l.starts_with("output ")
        })
        .map(|l| format!("{l}\n"))
        .collect()
}

/// A fixture with the real reverify-acceptance-fix and the stubs above in the repo's own
/// `.conductor/`, and the state files `state`.
fn reverify_fixture(version: &str, state: &[&str]) -> Device {
    let d = device(version);
    for f in state {
        d.touch(f);
    }
    let workflow = without_as_and_output(&real(".conductor/workflows/reverify-acceptance-fix.wf"));
    let s = d.state.path().display().to_string();
    let files = [
        ("workflows/reverify-acceptance-fix.wf", workflow),
        (
            "scripts/acceptance-checks.sh",
            STUB_ACCEPTANCE_CHECKS.replace("@S", &s),
        ),
        ("scripts/check-proof.sh", STUB_CHECK_PROOF.replace("@S", &s)),
        (
            "scripts/post-verification.sh",
            STUB_POST_VERIFICATION.replace("@S", &s),
        ),
        (
            "scripts/wait-criterion-checks.sh",
            STUB_CRITERION_CHECKS.replace("@S", &s),
        ),
        (
            "agents/verify-acceptance.md",
            "---\nrole: actor\n---\n\nStub: the test's agent_bin answers.\n".to_string(),
        ),
    ];
    for (rel, text) in files {
        let path = d.e.ws.path().join(".conductor").join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, text).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    d
}

/// The real reverify-acceptance-fix with the stubs above, run with the state files `state`; what
/// it logged.
fn reverify(version: &str, state: &[&str]) -> Vec<String> {
    let d = reverify_fixture(version, state);
    let run = d.run("reverify-acceptance-fix", &REVERIFY_INPUTS);
    assert_completed(&d, &run);
    d.log()
}

impl Device {
    /// Resume run `run_id` as `conductor workflow resume` does; the run as it is then.
    fn resume(&self, run_id: &str) -> ConductorWorkflowRun {
        let params = WorkflowResumeStandalone {
            config: Config::default(),
            workflow_run_id: run_id.to_string(),
            model: None,
            runtime: None,
            from_step: None,
            restart: false,
            db_path: Some(self.e.db_path.clone()),
            conductor_bin_dir: None,
            branch_build: None,
            shutdown: None,
            event_sinks: vec![],
            usage_admission: crate::workflow::UsageAdmission::Skip,
        };
        let _ = crate::workflow::resume_workflow_standalone(&params);
        let conn = crate::db::open_database(&self.e.db_path).unwrap();
        crate::workflow::get_workflow_run(&conn, run_id)
            .unwrap()
            .expect("run row")
    }

    /// The CI_EVIDENCE values the checks step got, one per run of it.
    fn ci_evidence(&self) -> Vec<String> {
        std::fs::read_to_string(self.state.path().join("ci-evidence"))
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }
}

#[test]
fn a_failing_check_starts_no_acceptance_agent() {
    assert_eq!(
        reverify("7.6.6", &["fail-checks", "device-left"]),
        [
            "checks:checks:wait",
            "checks:checks:run",
            "post:checks failed"
        ]
    );
    assert_eq!(
        reverify("7.6.7", &["fail-device", "device-left"]),
        [
            "checks:checks:wait",
            "checks:checks:run",
            "checks:device:",
            "post:device failed"
        ]
    );
}

#[test]
fn the_acceptance_agent_starts_after_the_checks_and_the_device_step_only_when_one_is_left() {
    assert_eq!(
        reverify("7.6.8", &[]),
        [
            "checks:checks:wait",
            "checks:checks:run",
            "proof:listed",
            "agent",
            "criterion-checks",
            "post:"
        ]
    );
    assert_eq!(
        reverify("7.6.9", &["device-left"]),
        [
            "checks:checks:wait",
            "checks:checks:run",
            "checks:device:",
            "proof:listed",
            "agent",
            "criterion-checks",
            "post:"
        ]
    );
}

#[test]
fn a_failed_test_of_the_proof_list_starts_no_acceptance_agent() {
    assert_eq!(
        reverify("7.6.10", &["fail-proof"]),
        [
            "checks:checks:wait",
            "checks:checks:run",
            "proof:listed",
            "post:proof failed"
        ]
    );
}

/// Nothing left after the wait for CI (#4400): the wait step ends the checks itself, the checks
/// step is skipped, and the rest goes on with the wait step's report.
#[test]
fn with_every_check_covered_the_checks_step_is_skipped() {
    let d = reverify_fixture("7.6.13", &["all-covered"]);
    let run = d.run("reverify-acceptance-fix", &REVERIFY_INPUTS);
    assert_completed(&d, &run);
    assert_eq!(
        d.log(),
        [
            "checks:checks:wait",
            "proof:listed",
            "agent",
            "criterion-checks",
            "post:"
        ]
    );
    let steps = d.completed(&run.id);
    assert!(!steps.contains(&"fixed-checks".to_string()), "{steps:?}");
    // The device step goes on the wait step's marker too.
    assert_eq!(
        reverify("7.6.14", &["all-covered", "device-left"]),
        [
            "checks:checks:wait",
            "checks:device:",
            "proof:listed",
            "agent",
            "criterion-checks",
            "post:"
        ]
    );
}

/// A failure in CI with nothing else left is the wait step's: it skips the agent, and the report
/// reaches post-verification.
#[test]
fn a_ci_failure_with_nothing_left_reaches_post_from_the_wait_step() {
    assert_eq!(
        reverify("7.6.15", &["all-covered", "fail-checks", "device-left"]),
        ["checks:checks:wait", "post:checks failed"]
    );
}

#[test]
fn the_checks_step_gets_the_wait_steps_evidence() {
    let d = reverify_fixture("7.6.16", &[]);
    assert_completed(&d, &d.run("reverify-acceptance-fix", &REVERIFY_INPUTS));
    assert_eq!(d.ci_evidence(), ["from-wait"]);
}

/// A run that stopped in the wait step or in the checks step goes on from that step when it is
/// resumed (#4400): the wait step isn't run again after it completed, and the checks step gets
/// the wait step's evidence back. A listed test that failed ends the run before the agent, which
/// a resume has no stub for.
#[test]
fn a_resume_goes_on_from_the_wait_step_or_the_checks_step() {
    for (n, stop, want) in [
        (
            17,
            "fail-once-wait",
            vec![
                "checks:checks:wait",
                "checks:checks:wait",
                "checks:checks:run",
                "proof:listed",
                "post:proof failed",
            ],
        ),
        (
            18,
            "fail-once-run",
            vec![
                "checks:checks:wait",
                "checks:checks:run",
                "checks:checks:run",
                "proof:listed",
                "post:proof failed",
            ],
        ),
    ] {
        let d = reverify_fixture(&format!("7.6.{n}"), &[stop, "fail-proof"]);
        let run = d.run("reverify-acceptance-fix", &REVERIFY_INPUTS);
        assert_eq!(
            run.status,
            WorkflowRunStatus::Stopped,
            "{stop}: {:?}",
            d.log()
        );
        let resumed = d.resume(&run.id);
        assert_completed(&d, &resumed);
        assert_eq!(d.log(), want, "{stop}");
        // The stopped checks step stops before it reads it: one value, after the resume too.
        assert_eq!(d.ci_evidence(), ["from-wait"], "{stop}");
    }
}

/// A run created before the split has the one-step definition stored: a resume finishes it with
/// that definition, the repo's new two-step file notwithstanding.
#[test]
fn a_run_created_before_the_split_finishes_with_its_stored_definition() {
    let d = reverify_fixture("7.6.19", &["fail-once-whole", "fail-proof"]);
    let def = runkon_flow::dsl::parse_workflow_str(
        &without_as_and_output(ONE_STEP_REVERIFY),
        "<before #4400>",
    )
    .unwrap();
    d.run_def(def, &REVERIFY_INPUTS);
    let run = d.runs_of("reverify-acceptance-fix").pop().expect("a run");
    assert_eq!(run.status, WorkflowRunStatus::Stopped, "{:?}", d.log());
    let snapshot = run.definition_snapshot.clone();
    let resumed = d.resume(&run.id);
    assert_completed(&d, &resumed);
    assert_eq!(
        d.log(),
        [
            "checks:checks:",
            "checks:checks:",
            "proof:listed",
            "post:proof failed"
        ]
    );
    assert_eq!(resumed.definition_snapshot, snapshot);
    assert!(d.ci_evidence().is_empty());
}

// --- the callers ----------------------------------------------------------------------------

/// `src` with every run of whitespace made one space.
fn squash(src: &str) -> String {
    src.split_whitespace().collect::<Vec<_>>().join(" ")
}

const DEFERRED_VERIFY: &str = r#"call workflow verify { inputs { defer_device = "true" } }"#;

#[track_caller]
fn pos(hay: &str, needle: &str) -> usize {
    hay.find(needle)
        .unwrap_or_else(|| panic!("`{needle}` not found"))
}

#[test]
fn iterate_pr_defers_in_its_rounds_and_runs_the_stage_when_a_cycle_pushes_nothing() {
    let src = squash(&real(".conductor/workflows/iterate-pr.wf"));
    assert_eq!(
        src.matches("call workflow verify").count(),
        src.matches("call workflow verify-").count() + 1,
        "one call of verify.wf"
    );
    assert!(
        src.contains(DEFERRED_VERIFY),
        "the review-round verify defers"
    );
    let smokes = pos(&src, "script update-pr-smokes {");
    let unless = pos(
        &src,
        "unless push.pushed_new_commits { script hook-context-device {",
    );
    let child = pos(&src, "call workflow verify-at-approval {");
    let end = pos(&src, "} while push.pushed_new_commits");
    assert!(smokes < unless && unless < child && child < end);
    // iterate-pr reviews the fix in its next cycle, so the child doesn't (and calling review-pr
    // from it nests past the depth cap).
    assert!(!real(".conductor/workflows/verify-at-approval.wf").contains("call workflow review-pr"));
}

#[test]
fn quick_fix_pr_defers_its_review_fix_verify_and_reviews_a_device_fix_itself() {
    let src = squash(&real(".conductor/workflows/quick-fix-pr.wf"));
    // The pre-PR verify runs all four stages.
    assert!(src.contains("call workflow verify script fmt-fix {"));
    assert!(src.contains(DEFERRED_VERIFY));
    let child = pos(&src, "call workflow verify-at-approval-review {");
    assert!(child < pos(&src, "call workflow hook-after-iterate"));
    assert!(child > pos(&src, DEFERRED_VERIFY));
}

#[test]
fn ticket_to_pr_runs_every_stage_before_the_pr() {
    let src = real(".conductor/workflows/ticket-to-pr.wf");
    assert!(src.contains("call workflow verify"));
    assert!(
        !src.contains("defer_device"),
        "ticket-to-pr's verify defers nothing"
    );
}

#[test]
fn only_ticket_to_pr_asks_for_the_early_device_check() {
    let src = squash(&real(".conductor/workflows/ticket-to-pr.wf"));
    assert_eq!(src.matches("call workflow verify").count(), 1);
    assert!(
        src.contains(r#"call workflow verify { inputs { early_device = "true" } }"#),
        "ticket-to-pr's first verify runs the early check"
    );
    for file in [
        ".conductor/workflows/iterate-pr.wf",
        ".conductor/workflows/quick-fix-pr.wf",
        ".conductor/workflows/verify-at-approval.wf",
        ".conductor/workflows/verify-at-approval-review.wf",
        ".conductor/workflows/prepare-merge.wf",
        ".conductor/workflows/merge-prepared.wf",
        "conductor-core/templates/iterate-pr.wft",
        "conductor-core/templates/quick-fix-pr.wft",
        "conductor-core/templates/prepare-merge.wft",
        "conductor-core/templates/merge-prepared.wft",
    ] {
        assert!(
            !real(file).contains("early_device"),
            "{file} runs the full device check"
        );
    }
    let verify = squash(&real(".conductor/workflows/verify.wf"));
    let env = r#"VERIFY_DEFER = "{{defer_device}}" VERIFY_EARLY = "{{early_device}}""#;
    assert!(verify.contains(env), "verify-device passes both on");
    assert_eq!(
        verify.matches("VERIFY_EARLY =").count(),
        1,
        "only verify-device runs the early check"
    );
}

#[test]
fn prepare_merge_checks_the_device_stage_before_the_acceptance_verification() {
    for file in [
        ".conductor/workflows/prepare-merge.wf",
        "conductor-core/templates/prepare-merge.wft",
    ] {
        let src = squash(&real(file));
        // The device suites left to the base branch (#4492): device-on-base decides first, and
        // device-pending with its block runs only without its marker.
        let on_base = pos(&src, "script device-on-base {");
        let pending = pos(
            &src,
            "unless device-on-base.device_on_base { script device-pending {",
        );
        assert!(on_base < pending, "{file}");
        let child = pos(
            &src,
            "if device-pending.device_pending { call workflow verify-at-approval-review script wait-for-device-checks {",
        );
        let recheck = pos(&src, "script recheck-after-device {");
        let checks = pos(&src, "script wait-for-acceptance-checks {");
        // The checks run only when the wait for CI left some (#4400).
        let run = pos(
            &src,
            "if wait-for-acceptance-checks.checks_left { script acceptance-checks {",
        );
        let suites = pos(
            &src,
            "unless wait-for-acceptance-checks.suites_failed { unless acceptance-checks.suites_failed { if wait-for-acceptance-checks.device_checks_left { unless device-on-base.device_on_base { script merged-suites {",
        );
        assert!(checks < run && run < suites, "{file}");
        // A comment sits between the `unless` and the step, so look for each apart.
        let proof_guard = pos(&src, "unless merged-suites.suites_failed {");
        let proof = pos(&src, "script check-proof {");
        assert!(proof_guard < proof);
        let acceptance = pos(
            &src,
            "unless check-proof.suites_failed { call verify-acceptance {",
        );
        assert!(
            pending < child && child < recheck && recheck < checks,
            "{file}"
        );
        assert!(
            checks < suites && suites < proof && proof < acceptance,
            "{file}"
        );
        // The wait for the checks a criterion depends on comes after the agent, before the
        // report is posted (#4521).
        let criterion_checks = pos(&src, "script wait-for-criterion-checks {");
        let post = pos(&src, "script post-verification {");
        assert!(
            acceptance < criterion_checks && criterion_checks < post,
            "{file}"
        );
        let recheck_env = &src[recheck..checks];
        assert!(recheck_env.contains(r#"AUTO_REREVIEW = "false""#), "{file}");
        assert!(recheck_env.contains(r#"DEFER_BASE = "true""#), "{file}");
    }
}

#[test]
fn both_verify_at_approval_workflows_record_a_pass_with_nothing_to_push() {
    for file in [
        ".conductor/workflows/verify-at-approval.wf",
        ".conductor/workflows/verify-at-approval-review.wf",
    ] {
        let src = squash(&real(file));
        let pending = pos(&src, "if device-pending.device_pending {");
        let pushed = pos(&src, "if unpushed-commits.has_unpushed_commits {");
        let record = pos(
            &src,
            r#"unless unpushed-commits.has_unpushed_commits { script record-verified-head { run = ".conductor/scripts/update-pr-smokes" env = { PR_NUMBER = "{{pr_number}}" PRIOR_CONTEXTS = "{{prior_contexts}}" ONLY_PR_HEAD = "true" } } }"#,
        );
        assert!(pending < pushed && pushed < record, "{file}");
    }
}

#[test]
fn verify_at_approval_pushes_from_a_step_named_push_and_verify_passes_the_defer_on() {
    let src = squash(&real(".conductor/workflows/verify-at-approval.wf"));
    assert!(src.contains("script push { run = \".conductor/scripts/push\""));
    let verify = squash(&real(".conductor/workflows/verify.wf"));
    assert!(verify.contains(r#"VERIFY_STAGE = "device" VERIFY_DEFER = "{{defer_device}}""#));
    assert_eq!(
        verify.matches("VERIFY_DEFER =").count(),
        1,
        "only verify-device defers"
    );
}
