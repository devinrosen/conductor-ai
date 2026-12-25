//! CI as the full test run after a review fix (#4367), run for real: the **real** `iterate-pr.wf`,
//! `ci-at-approval.wf`, `verify-at-approval.wf` and `approval-outcome.sh` over a fixture base, with
//! stub scripts, stub `review-pr` and `verify` workflows and a stub agent.
//!
//! The stubs log what matters to `log` in a state directory: `review`, `agent`, `quick`, `verify`,
//! `push` or `push-nothing`, `wait` (for CI), `checks` (what CI has no result for) and
//! `device-pending`, and `base-in` (the base merged before the wait). The checks and the outcome
//! write the head they were given to `env`, so `log` stays as it was. Files there drive them:
//! - `quick`: the repo has `after_review = "quick"`; `quick-fails` makes the quick check fail;
//! - `findings-<n>`: review `n` (from 1) has findings to address;
//! - `red-<n>`: a CI check fails while `n` pushes were made; `red` always; `slow`: CI never ends;
//! - `no-commit`: the agent commits nothing;
//! - `base-moved`: the base moved, so the first `merge-base-at-approval` merges it (#4417).
//!
//! What the scripts themselves decide is in `.conductor/tests/test-quick-check.sh`,
//! `test-ci-at-approval.sh` and `test-merge-base-at-approval.sh`.

use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

use super::replaceable_verify::{env, real, wf, Env, OK_SCRIPT};
use super::*;
use crate::pipeline::base_cache_root;
use crate::pipeline::resolve::install_fixture_base;

/// The start of every stub: the state directory, `log` and `out MARKERS CONTEXT [FIELDS]`.
const PRELUDE: &str = r#"#!/usr/bin/env bash
S='@S'
log() { echo "$1" >> "$S/log"; }
count() { grep -cx "$1" "$S/log" 2>/dev/null || true; }
out() {
  echo '<<<FLOW_OUTPUT>>>'
  echo "{\"markers\": [$1], \"context\": \"$2\"${3:+, $3}}"
  echo '<<<END_FLOW_OUTPUT>>>'
}
"#;

const STUBS: &[(&str, &str)] = &[
    ("log-review", "log review; out '' reviewed"),
    ("run-verify", "log verify; out '' PASS"),
    (
        "needs-triage",
        r#"m=''; [ ! -e "$S/findings-$(count review)" ] || m='"needs_triage"'; out "$m" triage"#,
    ),
    (
        "quick-check",
        r#"log quick
m=''; [ ! -e "$S/quick" ] || [ -e "$S/quick-fails" ] || m='"quick_passed"'
out "$m" checked"#,
    ),
    (
        "push",
        r#"if [ -e "$S/commit" ]; then rm "$S/commit"; log push; out '"pushed_new_commits"' pushed
else log push-nothing; out '' 'nothing to push'; fi"#,
    ),
    (
        "approval-mode",
        r#"m=''; [ ! -e "$S/quick" ] || m='"ci_at_approval"'
n=$(jq '[.[] | select(.step == "fix-ci-failures")] | length' <<< "$PRIOR_CONTEXTS")
out "$m" mode "\"ci_fix_rounds\": \"$n\"""#,
    ),
    (
        "wait-for-pr-checks",
        r#"log wait
if [ -e "$S/slow" ]; then
  out '"checks_failed"' 'required checks still running on abc after 2700s: Test' '"failed_checks": "Test"'
elif [ -e "$S/red" ] || [ -e "$S/red-$(count push)" ]; then
  out '"checks_failed"' 'required check failing on abc: Test' '"failed_checks": "Test"'
else
  out '"checks_green"' green
fi"#,
    ),
    (
        "merge-base-at-approval",
        r#"if [ -e "$S/base-moved" ]; then
  rm "$S/base-moved"; log base-in
  out '"base_merged"' merged '"approval_head": "m3rg3d", "approval_merged_from": "4pprov3d"'
else
  out '' 'up to date' "\"approval_head\": \"$HEAD_SHA\", \"approval_merged_from\": \"\""
fi"#,
    ),
    (
        "acceptance-checks",
        r#"log checks; echo "checks $HEAD_SHA $MERGED_FROM" >> "$S/env"; out '' ran"#,
    ),
    ("device-pending", "log device-pending; out '' 'not pending'"),
    // The real script needs a git repo to tell whether the fix is committed.
    (
        "approval-outcome",
        r#"if [ "${OUTCOME:-}" = fixed ]; then
  [ -e "$S/commit" ] || { echo 'no new commit to push' >&2; exit 1; }
  out '' committed
else
  echo "outcome $HEAD_SHA" >> "$S/env"
  exec bash "$(dirname "$0")/approval-outcome-real.sh"
fi"#,
    ),
];

/// The scripts the workflows name that only have to pass.
const PASSING: &[&str] = &[
    "disputed-reviewers",
    "fetch-change-requests",
    "fmt-fix",
    "hook-context",
    "pushback-disputed",
    "record-review-acceptance",
    "reuse-review",
    "review-scope",
    "review-stop",
    "stop-gate-rejected",
    "triage-coverage",
    "unpushed-commits",
    "update-pr-smokes",
    "verify",
];

const STUB_VERIFY: &str = r#"workflow verify {
  meta { trigger = "manual" targets = ["worktree"] }
  inputs { defer_device boolean }
  script run-verify { run = ".conductor/scripts/run-verify" }
}
"#;

const STUB_REVIEW_PR: &str = r#"workflow review-pr {
  meta { trigger = "manual" targets = ["worktree"] }
  inputs {
    scope          default = ""
    since          default = ""
    paths          default = ""
    plan_decisions default = ""
    only_reviewers default = ""
  }
  script log-review { run = ".conductor/scripts/log-review" }
}
"#;

/// The workflow without what the test's config can't resolve: the bots' `as`, and the schemas the
/// stub agent's output doesn't have.
fn real_workflow(name: &str) -> String {
    real(&format!(".conductor/workflows/{name}.wf"))
        .lines()
        .filter(|l| {
            let l = l.trim_start();
            !l.starts_with("as ") && !l.starts_with("output ")
        })
        .map(|l| format!("{l}\n"))
        .collect()
}

struct Iterate {
    e: Env,
    state: tempfile::TempDir,
    agent: PathBuf,
}

/// iterate-pr over a fixture base `version`, with the state files `state`.
fn iterate(version: &str, state: &[&str]) -> Iterate {
    let dir = tempfile::tempdir().unwrap();
    let s = dir.path().display().to_string();
    for f in state {
        std::fs::write(dir.path().join(f), "").unwrap();
    }
    let mut files: Vec<(String, String)> = Vec::new();
    for name in ["iterate-pr", "ci-at-approval", "verify-at-approval"] {
        files.push((format!("workflows/{name}.wf"), real_workflow(name)));
    }
    files.push(("workflows/verify.wf".into(), STUB_VERIFY.into()));
    files.push(("workflows/review-pr.wf".into(), STUB_REVIEW_PR.into()));
    for name in ["rebase-worktree", "lint-fix"] {
        let body = " script fmt-fix { run = \".conductor/scripts/fmt-fix\" }";
        files.push((format!("workflows/{name}.wf"), wf(name, body)));
    }
    files.push((
        "workflows/push-after-lint-fix.wf".into(),
        real_workflow("push-after-lint-fix"),
    ));
    for (name, body) in STUBS {
        let text = format!("{}{body}\n", PRELUDE.replace("@S", &s));
        files.push((format!("scripts/{name}.sh"), text));
    }
    for name in PASSING {
        files.push((format!("scripts/{name}.sh"), OK_SCRIPT.into()));
    }
    files.push((
        "scripts/approval-outcome-real.sh".into(),
        real(".conductor/scripts/approval-outcome.sh"),
    ));
    files.push((
        "scripts/lib-path.sh".into(),
        real(".conductor/scripts/lib-path.sh"),
    ));
    files.push((
        "scripts/lib-env-value.sh".into(),
        real(".conductor/scripts/lib-env-value.sh"),
    ));
    files.push((
        "prompts/developer-context.md".into(),
        real("pipeline/base-overrides/prompts/developer-context.md"),
    ));
    for name in ["triage-reviews", "address-reviews", "fix-ci-failures"] {
        let text = "---\nrole: actor\n---\n\nStub: the test's agent_bin answers.\n";
        files.push((format!("agents/{name}.md"), text.into()));
    }
    let refs: Vec<(&str, &str)> = files
        .iter()
        .map(|(p, t)| (p.as_str(), t.as_str()))
        .collect();
    install_fixture_base(&base_cache_root(), version, &refs);

    // The agent: logs, commits and says there is something to address, which only the condition
    // on triage-reviews reads.
    let agent = dir.path().join("agent.sh");
    let init = r#"{"type":"system","subtype":"init","session_id":"s1","model":"stub"}"#;
    let result = r#"{"type":"result","result":"<<<FLOW_OUTPUT>>>\n{\"markers\":[\"has_to_address\"],\"context\":\"done\"}\n<<<END_FLOW_OUTPUT>>>","session_id":"s1"}"#;
    std::fs::write(
        &agent,
        format!(
            "#!/bin/sh\n\
             echo agent >> '{s}/log'\n\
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
    Iterate {
        e,
        state: dir,
        agent,
    }
}

impl Iterate {
    /// Run iterate-pr; its status, with the failed steps' errors of every run.
    fn run(&self) -> (WorkflowRunStatus, String) {
        let ws = self.e.ws.path().to_str().unwrap().to_string();
        let def = crate::workflow::load_def_by_name(&ws, &ws, "iterate-pr").expect("loads");
        let params = WorkflowExecStandalone {
            worktree_id: Some("w1".to_string()),
            repo_id: Some("r1".to_string()),
            db_path: Some(self.e.db_path.clone()),
            agent_bin: Some(self.agent.clone()),
            inputs: [("skip_start_hook".to_string(), "true".to_string())].into(),
            ..WorkflowExecStandalone::new(
                Config::default(),
                def,
                ws.clone(),
                ws,
                WorkflowExecConfig::default(),
            )
        };
        let _ = crate::workflow::execute_workflow_standalone(&params);
        let conn = crate::db::open_database(&self.e.db_path).unwrap();
        let id: String = conn
            .query_row(
                "SELECT id FROM workflow_runs WHERE workflow_name = 'iterate-pr'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let run = crate::workflow::get_workflow_run(&conn, &id)
            .unwrap()
            .expect("run row");
        let mut stmt = conn
            .prepare(
                "SELECT step_name || ': ' || COALESCE(result_text, '') FROM workflow_run_steps \
                 WHERE status = 'failed'",
            )
            .unwrap();
        let errors: Vec<String> = stmt
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        (run.status.clone(), errors.join("\n"))
    }

    fn log(&self) -> Vec<String> {
        self.lines("log")
    }

    fn lines(&self, file: &str) -> Vec<String> {
        std::fs::read_to_string(self.state.path().join(file))
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }
}

/// Run iterate-pr with the state files `state` to the end `status`; what it logged.
#[track_caller]
fn logged(version: &str, state: &[&str], status: WorkflowRunStatus) -> Vec<String> {
    let it = iterate(version, state);
    let (got, errors) = it.run();
    let log = it.log();
    assert_eq!(got, status, "{errors}\nlog: {log:?}");
    log
}

#[test]
fn the_next_review_starts_without_waiting_for_ci_and_the_approval_waits() {
    assert_eq!(
        logged(
            "7.7.1",
            &["quick", "findings-1"],
            WorkflowRunStatus::Completed
        ),
        [
            "review",
            "agent", // triage-reviews
            "agent", // address-reviews
            "quick",
            "push",
            "review",
            "push-nothing",
            "wait",
            "checks",
            "device-pending",
        ]
    );
}

#[test]
fn a_failed_quick_check_gets_the_full_verify_before_the_push() {
    let log = logged(
        "7.7.2",
        &["quick", "quick-fails", "findings-1"],
        WorkflowRunStatus::Completed,
    );
    assert_eq!(log[3..6], ["quick", "verify", "push"], "{log:?}");
}

#[test]
fn a_ci_fix_at_the_approval_is_pushed_reviewed_and_waited_for() {
    assert_eq!(
        logged("7.7.3", &["quick", "red-0"], WorkflowRunStatus::Completed),
        [
            "review",
            "push-nothing",
            "wait",
            "agent", // fix-ci-failures
            "quick",
            "push",
            "review",
            "push-nothing",
            "wait",
            "checks",
            "device-pending",
        ]
    );
}

#[test]
fn a_run_whose_ci_stays_red_fails_after_three_fixes() {
    let log = logged("7.7.4", &["quick", "red"], WorkflowRunStatus::Failed);
    let count = |line: &str| log.iter().filter(|l| *l == line).count();
    assert_eq!((count("agent"), count("push")), (3, 3), "{log:?}");
    assert_eq!(count("wait"), 4, "{log:?}");
    assert_eq!(log.last().map(String::as_str), Some("wait"), "{log:?}");
}

#[test]
fn a_run_whose_ci_never_ends_fails_and_fixes_nothing() {
    assert_eq!(
        logged("7.7.5", &["quick", "slow"], WorkflowRunStatus::Failed),
        ["review", "push-nothing", "wait"]
    );
}

#[test]
fn a_ci_fix_that_commits_nothing_fails_the_run() {
    assert_eq!(
        logged(
            "7.7.6",
            &["quick", "red-0", "no-commit"],
            WorkflowRunStatus::Failed
        ),
        ["review", "push-nothing", "wait", "agent"]
    );
}

#[test]
fn without_the_setting_the_full_verify_runs_and_nothing_waits_for_ci() {
    assert_eq!(
        logged(
            "7.7.7",
            &["findings-1", "red"],
            WorkflowRunStatus::Completed
        ),
        [
            "review",
            "agent",
            "agent",
            "quick", // decides, and leaves it to verify
            "verify",
            "push",
            "review",
            "push-nothing",
            "device-pending",
        ]
    );
}

#[test]
fn ci_at_approval_pushes_from_a_step_named_push_and_reviews_nothing_itself() {
    let src = real(".conductor/workflows/ci-at-approval.wf");
    let src = src.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(src.contains("script push { run = \".conductor/scripts/push\""));
    // It would nest past the depth cap under iterate-pr, whose loop reviews the fix.
    assert!(!src.contains("call workflow review-pr"));
    assert!(src.contains(
        "unless quick-check.quick_passed { call workflow verify { inputs { defer_device = \"true\" } } }"
    ));
}

#[test]
fn a_base_merge_at_the_approval_starts_no_review_round_and_ci_is_waited_for_once() {
    let it = iterate("7.7.8", &["quick", "base-moved"]);
    let (status, errors) = it.run();
    let log = it.log();
    assert_eq!(
        status,
        WorkflowRunStatus::Completed,
        "{errors}\nlog: {log:?}"
    );
    assert_eq!(
        log,
        [
            "review",
            "push-nothing",
            "base-in",
            "wait",
            "checks",
            "device-pending",
        ]
    );
    // The checks count the merge's files, and both they and the outcome read the merged head.
    assert_eq!(
        it.lines("env"),
        ["checks m3rg3d 4pprov3d", "outcome m3rg3d"]
    );
}

#[test]
fn a_red_ci_on_the_merged_head_goes_to_fix_ci_failures() {
    let it = iterate("7.7.9", &["quick", "base-moved", "red-0"]);
    let (status, errors) = it.run();
    let log = it.log();
    assert_eq!(
        status,
        WorkflowRunStatus::Completed,
        "{errors}\nlog: {log:?}"
    );
    assert_eq!(
        log,
        [
            "review",
            "push-nothing",
            "base-in",
            "wait",
            "agent", // fix-ci-failures
            "quick",
            "push",
            "review",
            "push-nothing",
            "wait",
            "checks",
            "device-pending",
        ]
    );
    let env = it.lines("env");
    assert_eq!(
        env.first().map(String::as_str),
        Some("outcome m3rg3d"),
        "{env:?}"
    );
}

#[test]
fn ci_at_approval_brings_the_base_in_before_the_wait_from_a_step_not_named_push() {
    let src = real(".conductor/workflows/ci-at-approval.wf");
    let src = src.split_whitespace().collect::<Vec<_>>().join(" ");
    let step =
        "script merge-base-at-approval { run = \".conductor/scripts/merge-base-at-approval\"";
    let merge = src.find(step).expect("the merge step");
    let wait = src
        .find("script wait-for-approval-checks {")
        .expect("the wait");
    assert!(merge < wait, "the base must come in before the wait for CI");
    // The only push iterate-pr loops on stays the step named push.
    assert_eq!(src.matches("run = \".conductor/scripts/push\"").count(), 1);
    assert!(
        src.contains("HEAD_SHA = \"{{approval_head}}\" MERGED_FROM = \"{{approval_merged_from}}\"")
    );
    assert!(src.contains("HEAD_SHA = \"{{approval_head}}\" CI_FIX_ROUNDS = \"{{ci_fix_rounds}}\""));
    assert!(src.contains("head_sha = \"{{approval_head}}\""));
    // It never sets the marker iterate-pr's loop reads, outside its comments.
    let script = real(".conductor/scripts/merge-base-at-approval.sh");
    let code: Vec<&str> = script
        .lines()
        .filter(|l| !l.trim_start().starts_with('#'))
        .collect();
    assert!(
        !code.iter().any(|l| l.contains("pushed_new_commits")),
        "merge-base-at-approval.sh must not emit pushed_new_commits"
    );
}
