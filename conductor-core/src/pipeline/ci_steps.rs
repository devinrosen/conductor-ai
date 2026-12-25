//! conductor-ai's own CI says what it ran (#4364): a step named `ran: <check>` in
//! `.github/workflows/ci.yml` makes the merge workflow skip that check of `conductor pipeline
//! verify`. A wrong one would skip a check nothing ran, so these tests hold each of them to its
//! job: the name is one verify uses, the step right before it runs that check's command, both
//! run under the same condition, and neither may fail without failing the job.
//!
//! [`RELEASE_ONLY`] names are read by conductor-ai's release alone (`release-ci-checks.sh`,
//! #4368). verify must not know them, or the merge workflow would skip a check on their word.

use serde_yml::Value;

use super::verify_config::{load_verify_config, VerifyConfig};
use super::verify_plan::{decide, stage_of, WorkflowIndex};

const ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/..");
const RAN: &str = "ran: ";
const RELEASE_ONLY: [&str; 2] = ["cargo build --workspace", BASE_TESTS];
const BASE_TESTS: &str = "pipeline base tests";

fn ci_yml() -> String {
    std::fs::read_to_string(format!("{ROOT}/.github/workflows/ci.yml")).unwrap()
}

fn config() -> VerifyConfig {
    let path = format!("{ROOT}/.conductor/verify.toml");
    load_verify_config(std::path::Path::new(&path), "verify.toml").unwrap()
}

fn text<'a>(step: &'a Value, key: &str) -> &'a str {
    step.get(key).and_then(Value::as_str).unwrap_or_default()
}

/// The command CI runs for `check`: it covers all of what verify's check of that name does, or
/// what the release's does for a [`RELEASE_ONLY`] name.
fn command_of(check: &str, crates: &[String]) -> Option<&'static str> {
    if let Some(krate) = check.strip_prefix("cargo clippy -p ") {
        return crates
            .iter()
            .any(|c| c == krate)
            .then_some("cargo clippy --workspace --all-targets -- -D warnings");
    }
    match check {
        "cargo fmt" => Some("cargo fmt --all --check"),
        "conductor workflow validate" => {
            Some("cargo run --bin conductor -- workflow validate --all --templates --path .")
        }
        "pipeline script tests" => Some(".conductor/tests/run.sh"),
        "cargo build --workspace" => Some("cargo build --workspace"),
        BASE_TESTS => Some(".conductor/tests/run.sh test-pipeline-base.sh"),
        _ => None,
    }
}

/// The `ran:` names of the workflow `yaml`, and what is wrong with them.
fn ran_steps(yaml: &str, cfg: &VerifyConfig) -> (Vec<String>, Vec<String>) {
    let ci: Value = serde_yml::from_str(yaml).unwrap();
    let crates = cfg.crates.clone().unwrap_or_default();
    let plan = decide(Some(&[]), cfg, &[], &WorkflowIndex::default());
    let mut names = Vec::new();
    let mut problems = Vec::new();
    for (id, job) in ci.get("jobs").and_then(Value::as_mapping).unwrap() {
        let id = id.as_str().unwrap_or_default();
        let steps = job.get("steps").and_then(Value::as_sequence).unwrap();
        for (i, step) in steps.iter().enumerate() {
            let Some(check) = text(step, "name").strip_prefix(RAN) else {
                continue;
            };
            names.push(check.to_string());
            let mut problem = |what: String| problems.push(format!("{id}, `{check}`: {what}"));
            match (stage_of(check, &plan), RELEASE_ONLY.contains(&check)) {
                (None, false) => problem("verify has no check of that name".to_string()),
                (Some(_), true) => problem("verify knows a release-only name".to_string()),
                _ => {}
            }
            let Some(want) = command_of(check, &crates) else {
                problem("no command is known that covers it".to_string());
                continue;
            };
            let Some(before) = steps[..i]
                .iter()
                .rev()
                .find(|s| !text(s, "name").starts_with(RAN))
            else {
                problem("no step runs before it".to_string());
                continue;
            };
            if text(before, "run").trim() != want {
                problem(format!("the step before it doesn't run `{want}`"));
            }
            // Without it the file skips the nested run of the base's own tests.
            let full = before.get("env").map(|e| text(e, "PIPELINE_BASE_FULL"));
            if check == BASE_TESTS && full != Some("1") {
                problem("the step before it doesn't set PIPELINE_BASE_FULL to \"1\"".to_string());
            }
            if text(before, "if") != text(step, "if") {
                problem("it has another `if` than the step before it".to_string());
            }
            if [job, before, step]
                .iter()
                .any(|v| v.get("continue-on-error").is_some())
            {
                problem("continue-on-error hides a failure".to_string());
            }
        }
    }
    (names, problems)
}

fn problems(yaml: &str) -> Vec<String> {
    ran_steps(yaml, &config()).1
}

/// `ci.yml` with its one `from` replaced.
fn broken(from: &str, to: &str) -> String {
    let ci = ci_yml();
    assert_eq!(ci.matches(from).count(), 1, "{from}");
    ci.replace(from, to)
}

#[test]
fn every_ran_step_names_what_its_job_runs() {
    let cfg = config();
    let (names, problems) = ran_steps(&ci_yml(), &cfg);
    assert_eq!(problems, Vec::<String>::new());
    let mut want = vec!["cargo fmt".to_string()];
    want.extend(
        cfg.crates
            .unwrap()
            .iter()
            .map(|c| format!("cargo clippy -p {c}")),
    );
    want.push("conductor workflow validate".to_string());
    want.push("cargo build --workspace".to_string());
    want.push("pipeline script tests".to_string());
    want.push("pipeline base tests".to_string());
    assert_eq!(names, want);
}

#[test]
fn a_ran_step_that_doesnt_match_its_job_is_found() {
    let cases = [
        // A renamed check, and a crate verify doesn't know.
        ("\"ran: cargo fmt\"", "\"ran: cargo format\"", "no check"),
        (
            "\"ran: cargo clippy -p conductor-tui\"",
            "\"ran: cargo clippy -p conductor-gui\"",
            "no command",
        ),
        // Another check's name.
        (
            "\"ran: pipeline script tests\"",
            "\"ran: cargo fmt\"",
            "doesn't run `cargo fmt",
        ),
        // The check runs less than verify's.
        (
            "run: cargo clippy --workspace --all-targets -- -D warnings",
            "run: cargo clippy --workspace",
            "doesn't run `cargo clippy",
        ),
        (
            "run: cargo fmt --all --check",
            "run: cargo fmt --all --check || true",
            "doesn't run `cargo fmt",
        ),
        // It runs when the check doesn't.
        (
            "      - name: \"ran: cargo fmt\"\n        if: needs.changes.outputs.rust == 'true'\n",
            "      - name: \"ran: cargo fmt\"\n",
            "another `if`",
        ),
        // A failure that doesn't fail the job.
        (
            "      - run: cargo fmt --all --check\n",
            "      - run: cargo fmt --all --check\n        continue-on-error: true\n",
            "continue-on-error",
        ),
        // The release's own two names (#4368) are held to their jobs too.
        (
            "run: cargo build --workspace\n",
            "run: cargo build --bin conductor\n",
            "doesn't run `cargo build --workspace`",
        ),
        (
            "      - name: \"ran: cargo build --workspace\"\n        if: needs.changes.outputs.pipeline_scripts == 'true'\n",
            "      - name: \"ran: cargo build --workspace\"\n",
            "another `if`",
        ),
        (
            "\"ran: cargo build --workspace\"",
            "\"ran: cargo build\"",
            "no command",
        ),
        (
            "run: .conductor/tests/run.sh test-pipeline-base.sh\n",
            "run: .conductor/tests/run.sh test-pipeline-base.sh || true\n",
            "doesn't run `.conductor/tests/run.sh test-pipeline-base.sh`",
        ),
        (
            "PIPELINE_BASE_FULL: \"1\"",
            "PIPELINE_BASE_FULL: \"\"",
            "doesn't set PIPELINE_BASE_FULL",
        ),
        (
            "      - name: \"ran: pipeline base tests\"\n        if: needs.changes.outputs.pipeline_base == 'true'\n",
            "      - name: \"ran: pipeline base tests\"\n",
            "another `if`",
        ),
    ];
    for (from, to, want) in cases {
        let got = problems(&broken(from, to));
        assert!(got.iter().any(|p| p.contains(want)), "{to}: {got:?}");
    }
}

#[test]
fn the_test_job_uploads_the_passed_tests_and_still_decides() {
    let ci: Value = serde_yml::from_str(&ci_yml()).unwrap();
    let steps = |job: &str| {
        ci.get("jobs")
            .and_then(|j| j.get(job))
            .and_then(|j| j.get("steps"))
            .and_then(Value::as_sequence)
            .unwrap()
            .clone()
    };
    let uploads = |job: &str, name: &str| {
        steps(job)
            .iter()
            .filter(|s| text(s, "uses").starts_with("actions/upload-artifact@"))
            .filter_map(|s| s.get("with"))
            .filter(|w| text(w, "name") == name)
            .map(|w| text(w, "path").to_string())
            .collect::<Vec<_>>()
    };
    assert_eq!(
        uploads("test-partition", "test-results-${{ matrix.partition }}"),
        ["target/nextest/ci/junit.xml"]
    );
    assert!(steps("test-partition")
        .iter()
        .any(|s| text(s, "run").contains("cargo nextest run --profile ci ")));
    assert_eq!(
        uploads("test", "passed-tests"),
        ["${{ runner.temp }}/passed-tests"]
    );
    // Only the last step, the verdict of the required check, can fail the job.
    let test = steps("test");
    let (verdict, before) = test.split_last().unwrap();
    assert!(verdict.get("continue-on-error").is_none());
    assert!(text(verdict, "run").contains("a test partition failed"));
    for s in before {
        assert_eq!(
            s.get("continue-on-error").and_then(Value::as_bool),
            Some(true),
            "{s:?}"
        );
    }
}

/// The test partitions agree on their count K in the matrix, the job name and nextest's
/// `--partition` (#4419), and the required check `Test` still waits for the build, every
/// partition and Query Plans, so a failure of any of them fails it.
#[test]
fn the_test_partitions_agree_on_their_count_and_test_waits_for_them() {
    let ci: Value = serde_yml::from_str(&ci_yml()).unwrap();
    let job = |name: &str| ci.get("jobs").and_then(|j| j.get(name)).unwrap().clone();
    let needs = |name: &str| {
        job(name)
            .get("needs")
            .and_then(Value::as_sequence)
            .unwrap()
            .iter()
            .map(|n| n.as_str().unwrap().to_string())
            .collect::<Vec<_>>()
    };

    let partition = job("test-partition");
    let matrix: Vec<u64> = partition
        .get("strategy")
        .and_then(|s| s.get("matrix"))
        .and_then(|m| m.get("partition"))
        .and_then(Value::as_sequence)
        .unwrap()
        .iter()
        .map(|p| p.as_u64().unwrap())
        .collect();
    let k = matrix.len() as u64;
    assert!(k >= 2, "{matrix:?}");
    assert_eq!(matrix, (1..=k).collect::<Vec<_>>());
    assert_eq!(
        text(&partition, "name"),
        format!("Test (${{{{ matrix.partition }}}}/{k})")
    );
    let runs = partition
        .get("steps")
        .and_then(Value::as_sequence)
        .unwrap()
        .iter()
        .filter(|s| text(s, "run").contains("cargo nextest run "))
        .map(|s| text(s, "run").to_string())
        .collect::<Vec<_>>();
    assert_eq!(runs.len(), 1, "{runs:?}");
    assert!(
        runs[0].contains(&format!("--partition hash:${{{{ matrix.partition }}}}/{k}")),
        "{}",
        runs[0]
    );

    for want in ["test-build", "test-partition", "query-plans"] {
        assert!(needs("test").iter().any(|n| n == want), "test needs {want}");
    }
    assert!(needs("query-plans").iter().any(|n| n == "test-partition"));
    let test = job("test");
    assert_eq!(text(&test, "if"), "always()");
    let verdict = test
        .get("steps")
        .and_then(Value::as_sequence)
        .and_then(|s| s.last())
        .unwrap();
    let env = verdict.get("env").unwrap();
    assert_eq!(text(env, "BUILD"), "${{ needs.test-build.result }}");
    assert_eq!(
        text(env, "PARTITIONS"),
        "${{ needs.test-partition.result }}"
    );
    assert_eq!(text(env, "PLANS"), "${{ needs.query-plans.result }}");
    let run = text(verdict, "run");
    for check in [
        r#"[ "$BUILD" = success ]"#,
        r#"ok "$PARTITIONS" ||"#,
        r#"ok "$PLANS" ||"#,
    ] {
        assert!(run.contains(check), "{check} in {run}");
    }
}
