//! conductor-ai's own CI says what it ran (#4364): a step named `ran: <check>` in
//! `.github/workflows/ci.yml` makes the merge workflow skip that check of `conductor pipeline
//! verify`. A wrong one would skip a check nothing ran, so these tests hold each of them to its
//! job: the name is one verify uses, the step right before it runs that check's command, both
//! run under the same condition, and neither may fail without failing the job.
//!
//! A suite run in parts (#4772) has the parts form instead: the `ran:` step is in the job that
//! decides for a matrix job of parts, whose every part runs its share of the check's command, and
//! it has the parts' condition; the step before it fails unless every job it waits for passed or
//! was skipped.
//!
//! [`RELEASE_ONLY`] names are read by conductor-ai's release alone (`release-ci-checks.sh`,
//! #4368). verify must not know them, or the merge workflow would skip a check on their word.

use std::collections::{BTreeMap, BTreeSet};

use serde_yml::Value;

use super::verify_config::{load_verify_config, VerifyConfig};
use super::verify_plan::{decide, stage_of, WorkflowIndex};

const ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/..");
const RAN: &str = "ran: ";
const RELEASE_ONLY: [&str; 2] = ["cargo build --workspace", BASE_TESTS];
const BASE_TESTS: &str = "pipeline base tests";

fn workflow(name: &str) -> String {
    std::fs::read_to_string(format!("{ROOT}/.github/workflows/{name}")).unwrap()
}

fn ci_yml() -> String {
    workflow("ci.yml")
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

/// The command each part of a check run in N parts runs, and the `PIPELINE_BASE_PART` it sets, for
/// the two checks that may run in parts.
fn part_command(check: &str, n: u64) -> Option<(String, Option<String>)> {
    let part = format!("${{{{ matrix.part }}}}/{n}");
    match check {
        "pipeline script tests" => Some((format!(".conductor/tests/run.sh --part {part}"), None)),
        BASE_TESTS => Some((
            ".conductor/tests/run.sh test-pipeline-base.sh".to_string(),
            Some(part),
        )),
        _ => None,
    }
}

/// The ids of the jobs `job` needs: `needs` is one id or a list.
fn needs_of(job: &Value) -> Vec<String> {
    match job.get("needs") {
        Some(Value::String(n)) => vec![n.clone()],
        Some(Value::Sequence(ns)) => ns
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect(),
        _ => Vec::new(),
    }
}

/// The job `job` needs that is a matrix of parts (`strategy.matrix.part`), with its id.
fn parts_job<'a>(ci: &'a Value, job: &Value) -> Option<(String, &'a Value)> {
    needs_of(job).into_iter().find_map(|n| {
        let p = ci.get("jobs")?.get(n.as_str())?;
        p.get("strategy")?.get("matrix")?.get("part")?;
        Some((n, p))
    })
}

const OK_FN: &str = r#"ok() { [ "$1" = success ] || [ "$1" = skipped ]; }"#;

/// What is wrong with the `ran:` step `steps[i]` of `check`, in job `job`, that decides for the
/// parts job `pid`.
fn parts_problems(
    check: &str,
    (job, steps, i): (&Value, &[Value], usize),
    (pid, parts): (&str, &Value),
) -> Vec<String> {
    let mut problems = Vec::new();
    let step = &steps[i];
    // Not `skipped` in a cancelled run (#4775): a skipped check reads as passed.
    let job_if = text(job, "if");
    if !["${{ !cancelled() }}", "always()"].contains(&job_if) {
        problems.push(format!(
            "its job has the `if` `{job_if}`, not `${{{{ !cancelled() }}}}`"
        ));
    }
    let needs = needs_of(job);
    let waits_for: Vec<String> = std::iter::once(pid.to_string())
        .chain(needs_of(parts))
        .collect();
    for n in &waits_for {
        if !needs.contains(n) {
            problems.push(format!("its job doesn't wait for {n}"));
        }
    }
    let matrix: Vec<Option<u64>> = parts
        .get("strategy")
        .and_then(|s| s.get("matrix"))
        .and_then(|m| m.get("part"))
        .and_then(Value::as_sequence)
        .map(|ps| ps.iter().map(Value::as_u64).collect())
        .unwrap_or_default();
    let n = matrix.len() as u64;
    if n < 2 || matrix != (1..=n).map(Some).collect::<Vec<_>>() {
        problems.push(format!(
            "the parts of {pid} are {matrix:?}, not 1 to N for an N of 2 or more"
        ));
    }
    let name = format!("{} (${{{{ matrix.part }}}}/{n})", text(job, "name"));
    if text(parts, "name") != name {
        problems.push(format!("{pid} isn't named `{name}`"));
    }
    let (want, want_part) = part_command(check, n).unwrap();
    let parts_steps = parts
        .get("steps")
        .and_then(Value::as_sequence)
        .cloned()
        .unwrap_or_default();
    let command = parts_steps
        .iter()
        .find(|s| s.get("if").is_none() && text(s, "run").trim() == want);
    match command {
        None => problems.push(format!(
            "{pid} doesn't run `{want}` in a step without an `if`"
        )),
        Some(command) => {
            let env = |key: &str| command.get("env").map(|e| text(e, key).to_string());
            if check == BASE_TESTS && env("PIPELINE_BASE_FULL").as_deref() != Some("1") {
                problems.push(format!("{pid} doesn't set PIPELINE_BASE_FULL to \"1\""));
            }
            if let Some(part) = want_part {
                if env("PIPELINE_BASE_PART").as_deref() != Some(part.as_str()) {
                    problems.push(format!("{pid} doesn't set PIPELINE_BASE_PART to `{part}`"));
                }
            }
        }
    }
    if text(parts, "if") != text(step, "if") {
        problems.push(format!("it has another `if` than its parts job {pid}"));
    }
    let Some(verdict) = steps[..i]
        .iter()
        .rev()
        .find(|s| !text(s, "name").starts_with(RAN))
    else {
        problems.push("no step decides before it".to_string());
        return problems;
    };
    if verdict.get("if").is_some() {
        problems.push("the step before it has an `if`".to_string());
    }
    let run = text(verdict, "run");
    for n in &waits_for {
        let result = format!("${{{{ needs.{n}.result }}}}");
        let var = verdict
            .get("env")
            .and_then(Value::as_mapping)
            .and_then(|e| {
                e.iter()
                    .find(|(_, v)| v.as_str() == Some(result.as_str()))
                    .and_then(|(k, _)| k.as_str())
            });
        let Some(var) = var else {
            problems.push(format!("the step before it doesn't read the result of {n}"));
            continue;
        };
        // Detect Changes must have succeeded; the others may also have been skipped.
        let success = format!(r#"[ "${var}" = success ] ||"#);
        let ok = format!(r#"ok "${var}" ||"#);
        let checked = if n == "changes" {
            run.contains(&success)
        } else {
            run.contains(&success) || (run.contains(OK_FN) && run.contains(&ok))
        };
        if !checked {
            problems.push(format!("the step before it doesn't check ${var}"));
        }
    }
    if [job, parts, verdict, step]
        .into_iter()
        .chain(command)
        .any(|v| v.get("continue-on-error").is_some())
    {
        problems.push("continue-on-error hides a failure".to_string());
    }
    problems
}

/// The `ran:` names of the workflow `yaml`, and what is wrong with them.
fn ran_steps(yaml: &str, cfg: &VerifyConfig) -> (Vec<String>, Vec<String>) {
    ran_steps_of(&serde_yml::from_str(yaml).unwrap(), cfg)
}

/// [`ran_steps`] of a parsed workflow.
fn ran_steps_of(ci: &Value, cfg: &VerifyConfig) -> (Vec<String>, Vec<String>) {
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
            if let Some((pid, parts)) =
                parts_job(ci, job).filter(|_| part_command(check, 2).is_some())
            {
                let at = (job, steps.as_slice(), i);
                for what in parts_problems(check, at, (pid.as_str(), parts)) {
                    problem(what);
                }
                continue;
            }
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
            "      - name: \"ran: cargo build --workspace\"\n",
            "      - name: \"ran: cargo build --workspace\"\n        if: needs.changes.outputs.rust == 'true'\n",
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

/// `ci` with the value at `path` of job `id` set to the YAML `value`, or removed when it is `None`.
/// A key `run~<text>` picks, from a list of steps, the one whose `run` contains `<text>`.
fn with_job(ci: &Value, id: &str, path: &[&str], value: Option<&str>) -> Value {
    let mut ci = ci.clone();
    let mut at = ci.get_mut("jobs").and_then(|j| j.get_mut(id)).unwrap();
    let (last, path) = path.split_last().unwrap();
    for key in path {
        at = match key.strip_prefix("run~") {
            Some(run) => at
                .as_sequence_mut()
                .unwrap()
                .iter_mut()
                .find(|s| text(s, "run").contains(run))
                .unwrap(),
            None => at.get_mut(*key).unwrap(),
        };
    }
    let map = at.as_mapping_mut().unwrap();
    match value {
        Some(v) => {
            map.insert(Value::from(*last), serde_yml::from_str(v).unwrap());
        }
        None => {
            assert!(map.remove(*last).is_some(), "{id}: {last}");
        }
    }
    ci
}

/// Pipeline Scripts and Pipeline Base run in parts (#4772): each part runs its share of the
/// suite, under the same `if` as the `ran:` step, and the job that carries the `ran:` step fails
/// unless the build and every part passed or were skipped. A part that is missing, or that runs
/// something else, is found.
#[test]
fn the_pipeline_parts_cover_their_suite_and_their_job_waits_for_them() {
    let cfg = config();
    let ci: Value = serde_yml::from_str(&ci_yml()).unwrap();
    assert_eq!(ran_steps_of(&ci, &cfg).1, Vec::<String>::new());
    let scripts_run = "run~.conductor/tests/run.sh --part";
    let base_run = "run~.conductor/tests/run.sh test-pipeline-base.sh";
    let scripts_verdict_run = "run~ok \"$PARTS\" ||";
    let cases: [(&str, &[&str], Option<&str>, &str); 12] = [
        // A part missing from the matrix, and one more than the command says.
        (
            "pipeline-scripts-part",
            &["strategy", "matrix", "part"],
            Some("[1]"),
            "not 1 to N",
        ),
        (
            "pipeline-base-part",
            &["strategy", "matrix", "part"],
            Some("[1, 2, 3]"),
            "doesn't set PIPELINE_BASE_PART to `${{ matrix.part }}/3`",
        ),
        (
            "pipeline-scripts-part",
            &["name"],
            Some("Pipeline Scripts (${{ matrix.part }}/3)"),
            "isn't named `Pipeline Scripts (${{ matrix.part }}/2)`",
        ),
        // A part that runs the whole suite, or the whole nested one.
        (
            "pipeline-scripts-part",
            &["steps", scripts_run, "run"],
            Some(".conductor/tests/run.sh"),
            "doesn't run `.conductor/tests/run.sh --part ${{ matrix.part }}/2`",
        ),
        (
            "pipeline-base-part",
            &["steps", base_run, "env", "PIPELINE_BASE_PART"],
            None,
            "doesn't set PIPELINE_BASE_PART",
        ),
        // The job doesn't wait for its parts: it is held to the plain form.
        (
            "pipeline-scripts",
            &["needs"],
            Some("[changes, pipeline-build]"),
            "the step before it doesn't run `.conductor/tests/run.sh`",
        ),
        (
            "pipeline-base",
            &["needs"],
            Some("[changes, pipeline-base-part]"),
            "doesn't wait for pipeline-build",
        ),
        // The verdict doesn't read or check a part's result.
        (
            "pipeline-scripts",
            &["steps", scripts_verdict_run, "env", "PARTS"],
            None,
            "doesn't read the result of pipeline-scripts-part",
        ),
        (
            "pipeline-scripts",
            &["steps", scripts_verdict_run, "run"],
            Some("\"echo\""),
            "doesn't check $PARTS",
        ),
        // Skipped, so passed, in a run a newer push cancelled.
        ("pipeline-base", &["if"], None, "not `${{ !cancelled() }}`"),
        // The parts run when the `ran:` step doesn't.
        (
            "pipeline-scripts-part",
            &["if"],
            Some("needs.changes.outputs.pipeline_base == 'true'"),
            "another `if` than its parts job pipeline-scripts-part",
        ),
        (
            "pipeline-base-part",
            &["continue-on-error"],
            Some("true"),
            "continue-on-error",
        ),
    ];
    for (job, path, value, want) in cases {
        let got = ran_steps_of(&with_job(&ci, job, path, value), &cfg).1;
        assert!(
            got.iter().any(|p| p.contains(want)),
            "{job} {path:?} = {value:?}: {got:?}"
        );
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
    // Not `skipped` in a cancelled run (#4775): a skipped required check reads as passed.
    let test_if = text(&test, "if");
    assert!(
        ["${{ !cancelled() }}", "always()"].contains(&test_if),
        "{test_if}"
    );
    let verdict = test
        .get("steps")
        .and_then(Value::as_sequence)
        .and_then(|s| s.last())
        .unwrap();
    let env = verdict.get("env").unwrap();
    assert_eq!(text(env, "CHANGES"), "${{ needs.changes.result }}");
    assert_eq!(text(env, "BUILD"), "${{ needs.test-build.result }}");
    assert_eq!(
        text(env, "PARTITIONS"),
        "${{ needs.test-partition.result }}"
    );
    assert_eq!(text(env, "PLANS"), "${{ needs.query-plans.result }}");
    let run = text(verdict, "run");
    for check in [
        r#"[ "$CHANGES" = success ]"#,
        r#"[ "$BUILD" = success ]"#,
        r#"ok "$PARTITIONS" ||"#,
        r#"ok "$PLANS" ||"#,
    ] {
        assert!(run.contains(check), "{check} in {run}");
    }
}

/// Each workspace crate with every workspace crate it depends on, directly or through another,
/// from the `Cargo.toml` files. A crate's folder has its name.
pub(super) fn workspace_dependencies() -> BTreeMap<String, BTreeSet<String>> {
    let manifest = |dir: &str| -> toml::Table {
        let path = format!("{ROOT}/{dir}/Cargo.toml");
        std::fs::read_to_string(path).unwrap().parse().unwrap()
    };
    let members: Vec<String> = manifest(".")["workspace"]["members"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m.as_str().unwrap().to_string())
        .collect();
    let direct = |krate: &String| -> BTreeSet<String> {
        let manifest = manifest(krate);
        ["dependencies", "dev-dependencies", "build-dependencies"]
            .iter()
            .filter_map(|table| manifest.get(*table)?.as_table())
            .flat_map(|table| table.keys())
            .filter(|name| members.contains(name) && *name != krate)
            .cloned()
            .collect()
    };
    let mut all: BTreeMap<String, BTreeSet<String>> =
        members.iter().map(|m| (m.clone(), direct(m))).collect();
    // As many rounds as crates reach the end of every chain.
    for _ in &members {
        let before = all.clone();
        for dependencies in all.values_mut() {
            for name in dependencies.clone() {
                dependencies.extend(before[&name].iter().cloned());
            }
        }
    }
    all
}

/// A crate's tests run in CI when its own files change and when those of a workspace crate it
/// depends on do (#4709): its paths filter and `rust`, which the setup steps wait for, have the
/// folders of all of them. And the job that builds the tests knows every crate.
#[test]
fn a_change_in_a_crate_runs_the_tests_of_the_crates_that_depend_on_it() {
    let ci: Value = serde_yml::from_str(&ci_yml()).unwrap();
    let job = |name: &str| ci.get("jobs").and_then(|j| j.get(name)).unwrap().clone();
    let step = |name: &str, id: &str| {
        let job = job(name);
        let steps = job.get("steps").and_then(Value::as_sequence).unwrap();
        steps.iter().find(|s| text(s, "id") == id).unwrap().clone()
    };
    let filter_step = step("changes", "filter");
    let filters: Value =
        serde_yml::from_str(text(filter_step.get("with").unwrap(), "filters")).unwrap();
    let has = |filter: &str, krate: &str| {
        let paths = filters.get(filter).and_then(Value::as_sequence);
        let want = format!("{krate}/**");
        paths.is_some_and(|paths| paths.iter().any(|p| p.as_str() == Some(want.as_str())))
    };
    let select = step("test-build", "select");
    let run = text(&select, "run");
    let outputs = job("changes").get("outputs").unwrap().clone();

    let crates = workspace_dependencies();
    assert!(crates["conductor-cli"].contains("conductor-base"));
    for (krate, dependencies) in &crates {
        let filter = krate.strip_prefix("conductor-").unwrap();
        for changed in dependencies.iter().chain([krate]) {
            assert!(has(filter, changed), "`{filter}` lacks {changed}/**");
            assert!(has("rust", changed), "`rust` lacks {changed}/**");
        }
        assert_eq!(
            text(&outputs, filter),
            format!("${{{{ steps.filter.outputs.{filter} }}}}")
        );
        let variable = filter.to_uppercase();
        assert_eq!(
            text(select.get("env").unwrap(), &variable),
            format!("${{{{ needs.changes.outputs.{filter} }}}}")
        );
        let adds = format!("if [ \"${variable}\" = true ]; then pkgs+=(-p {krate}); fi");
        assert!(run.contains(&adds), "{adds} in {run}");
    }
    // `-p <crate>` is two words.
    let full = format!("if [ ${{#pkgs[@]}} -eq {} ]", 2 * crates.len());
    assert!(run.contains(&full), "{full} in {run}");
}

/// `yaml` with its one `from` replaced.
fn replaced(yaml: &str, from: &str, to: &str) -> String {
    assert_eq!(yaml.matches(from).count(), 1, "{from}");
    yaml.replace(from, to)
}

/// A value that is `false`, as a bool or as the string GitHub passes to an action.
fn is_false(value: Option<&Value>) -> bool {
    matches!(value, Some(Value::Bool(false))) || value.and_then(Value::as_str) == Some("false")
}

fn is_true(value: Option<&Value>) -> bool {
    matches!(value, Some(Value::Bool(true))) || value.and_then(Value::as_str) == Some("true")
}

fn jobs(workflow: &Value) -> Vec<(String, Value)> {
    workflow
        .get("jobs")
        .and_then(Value::as_mapping)
        .unwrap()
        .iter()
        .map(|(id, job)| (id.as_str().unwrap_or_default().to_string(), job.clone()))
        .collect()
}

fn steps_of(job: &Value) -> Vec<Value> {
    job.get("steps")
        .and_then(Value::as_sequence)
        .cloned()
        .unwrap_or_default()
}

/// What is wrong with the concurrency of the workflows (#4775): ci.yml has one run per PR, and
/// neither `release` nor `close` is ever cancelled, at the top or in a job.
fn concurrency_problems(ci: &str, release: &str, close: &str) -> Vec<String> {
    let mut problems = Vec::new();
    let ci: Value = serde_yml::from_str(ci).unwrap();
    let group = ci.get("concurrency").map(|c| text(c, "group"));
    if group != Some("ci-${{ github.event.pull_request.number }}") {
        problems.push(format!("ci.yml: concurrency group is {group:?}"));
    }
    let cancel = ci
        .get("concurrency")
        .and_then(|c| c.get("cancel-in-progress"));
    if !is_true(cancel) {
        problems.push(format!("ci.yml: cancel-in-progress is {cancel:?}"));
    }
    for (name, yaml) in [("release.yml", release), ("close-linked-issues.yml", close)] {
        let workflow: Value = serde_yml::from_str(yaml).unwrap();
        let mut places = vec![("the workflow".to_string(), workflow.clone())];
        places.extend(
            jobs(&workflow)
                .into_iter()
                .map(|(id, j)| (format!("job {id}"), j)),
        );
        for (place, v) in places {
            let cancel = v
                .get("concurrency")
                .and_then(|c| c.get("cancel-in-progress"));
            if cancel.is_some() && !is_false(cancel) {
                problems.push(format!("{name}: {place} may be cancelled"));
            }
        }
    }
    problems
}

#[test]
fn a_pr_has_one_run_and_a_release_is_never_cancelled() {
    let (ci, release, close) = (
        ci_yml(),
        workflow("release.yml"),
        workflow("close-linked-issues.yml"),
    );
    assert_eq!(
        concurrency_problems(&ci, &release, &close),
        Vec::<String>::new()
    );

    let block = "concurrency:\n  group: ci-${{ github.event.pull_request.number }}\n  cancel-in-progress: true\n";
    let got = concurrency_problems(&replaced(&ci, block, ""), &release, &close);
    assert!(
        got.iter().any(|p| p.contains("concurrency group")),
        "{got:?}"
    );
    let got = concurrency_problems(
        &replaced(
            &ci,
            "  cancel-in-progress: true\n",
            "  cancel-in-progress: false\n",
        ),
        &release,
        &close,
    );
    assert!(
        got.iter().any(|p| p.contains("cancel-in-progress")),
        "{got:?}"
    );

    let cancel = "concurrency:\n  group: x\n  cancel-in-progress: true\n\npermissions:\n";
    let cancelled = |yaml: &str| replaced(yaml, "\npermissions:\n", &format!("\n{cancel}"));
    let got = concurrency_problems(&ci, &cancelled(&release), &close);
    assert!(got.iter().any(|p| p.starts_with("release.yml")), "{got:?}");
    let got = concurrency_problems(&ci, &release, &cancelled(&close));
    assert!(
        got.iter().any(|p| p.starts_with("close-linked-issues.yml")),
        "{got:?}"
    );
}

/// The `Swatinem/rust-cache` steps of `workflow`, each with its job id.
fn rust_cache_steps(workflow: &Value) -> Vec<(String, Value)> {
    jobs(workflow)
        .into_iter()
        .flat_map(|(id, job)| steps_of(&job).into_iter().map(move |s| (id.clone(), s)))
        .filter(|(_, s)| text(s, "uses").starts_with("Swatinem/rust-cache@"))
        .collect()
}

fn with_value<'a>(step: &'a Value, key: &str) -> Option<&'a Value> {
    step.get("with").and_then(|w| w.get(key))
}

fn shared_key(step: &Value) -> &str {
    with_value(step, "shared-key")
        .and_then(Value::as_str)
        .unwrap_or_default()
}

fn is_lookup(step: &Value) -> bool {
    is_true(with_value(step, "lookup-only"))
}

fn saves(step: &Value) -> bool {
    !is_lookup(step) && !is_false(with_value(step, "save-if"))
}

/// The variables rust-cache hashes into its key, from the workflow's top-level `env`.
fn cache_env(workflow: &Value) -> BTreeMap<String, String> {
    let Some(env) = workflow.get("env").and_then(Value::as_mapping) else {
        return BTreeMap::new();
    };
    env.iter()
        .filter_map(|(k, v)| Some((k.as_str()?, v)))
        .filter(|(k, _)| ["CARGO", "RUST", "CC"].iter().any(|p| k.starts_with(p)))
        .map(|(k, v)| (k.to_string(), format!("{v:?}")))
        .collect()
}

/// What is wrong with the build caches (#4775): every rust-cache step of `ci` only reads, under
/// a key that a saving step of `cache` saves with the same action, whose job looks the key up
/// first; and both hash the same variables into the key.
fn cache_problems(ci: &str, cache: &str) -> Vec<String> {
    let ci: Value = serde_yml::from_str(ci).unwrap();
    let cache: Value = serde_yml::from_str(cache).unwrap();
    let mut problems = Vec::new();
    let cache_steps = rust_cache_steps(&cache);
    let reading = rust_cache_steps(&ci);
    if reading.is_empty() {
        problems.push("ci.yml has no rust-cache step".to_string());
    }
    for (job, step) in &reading {
        if !is_false(with_value(step, "save-if")) {
            problems.push(format!("ci.yml, {job}: rust-cache may save"));
        }
        let key = shared_key(step);
        let saved = cache_steps.iter().any(|(_, s)| {
            saves(s) && shared_key(s) == key && text(s, "uses") == text(step, "uses")
        });
        if key.is_empty() || !saved {
            problems.push(format!(
                "ci.yml, {job}: build-cache.yml saves no cache `{key}` with the same action"
            ));
        }
    }
    for (job, step) in cache_steps.iter().filter(|(_, s)| saves(s)) {
        let key = shared_key(step);
        let looked_up = cache_steps.iter().any(|(j, s)| {
            j == job && is_lookup(s) && is_false(with_value(s, "save-if")) && shared_key(s) == key
        });
        if !looked_up {
            problems.push(format!(
                "build-cache.yml, {job}: `{key}` isn't looked up first"
            ));
        }
    }
    if cache_env(&ci) != cache_env(&cache) {
        problems.push(format!(
            "the env of the two files differs: {:?} and {:?}",
            cache_env(&ci),
            cache_env(&cache)
        ));
    }
    problems
}

#[test]
fn every_rust_cache_step_only_reads_a_cache_build_cache_saves() {
    let cache = workflow("build-cache.yml");
    assert_eq!(cache_problems(&ci_yml(), &cache), Vec::<String>::new());
    let cases = [
        // ci.yml saves.
        (
            "          shared-key: clippy\n          save-if: false\n",
            "          shared-key: clippy\n",
            "may save",
        ),
        // A key nothing saves.
        (
            "          shared-key: test\n          save-if: false\n",
            "          shared-key: tests\n          save-if: false\n",
            "saves no cache `tests`",
        ),
        // Another env than build-cache.yml's.
        (
            "  CARGO_TERM_COLOR: always\n",
            "  CARGO_TERM_COLOR: always\n  RUSTFLAGS: -Dwarnings\n",
            "env of the two files differs",
        ),
    ];
    for (from, to, want) in cases {
        let got = cache_problems(&broken(from, to), &cache);
        assert!(got.iter().any(|p| p.contains(want)), "{to}: {got:?}");
    }
    // build-cache.yml saves nothing under a key, or saves without looking it up.
    let got = cache_problems(
        &ci_yml(),
        &replaced(
            &cache,
            "          shared-key: build\n      # Each",
            "          shared-key: build\n          save-if: false\n      # Each",
        ),
    );
    assert!(
        got.iter().any(|p| p.contains("saves no cache `build`")),
        "{got:?}"
    );
    let got = cache_problems(
        &ci_yml(),
        &replaced(
            &cache,
            "          shared-key: clippy\n          lookup-only: true\n",
            "          shared-key: clippy-lookup\n          lookup-only: true\n",
        ),
    );
    assert!(
        got.iter().any(|p| p.contains("`clippy` isn't looked up")),
        "{got:?}"
    );
}

/// A `uses:` pinned to a full commit ID.
fn is_pinned(uses: &str) -> bool {
    uses.split_once('@').is_some_and(|(action, sha)| {
        !action.is_empty()
            && sha.len() == 40
            && sha
                .chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
    })
}

/// What is wrong with build-cache.yml (#4775): it only reads the repository, runs on a push to
/// main and the release branches, has a time limit on each job, pins its actions, reads no
/// secret, and names no job as ci.yml does, whose job names are required checks.
fn build_cache_problems(cache: &str, ci: &str) -> Vec<String> {
    let mut problems = Vec::new();
    if cache.contains("secrets.") {
        problems.push("it reads a secret".to_string());
    }
    let workflow: Value = serde_yml::from_str(cache).unwrap();
    let ci: Value = serde_yml::from_str(ci).unwrap();
    let read: Value = serde_yml::from_str("contents: read").unwrap();
    if workflow.get("permissions") != Some(&read) {
        problems.push(format!("permissions are {:?}", workflow.get("permissions")));
    }
    let on = workflow
        .get("on")
        .or_else(|| workflow.as_mapping().and_then(|m| m.get(Value::Bool(true))));
    let branches: Vec<&str> = on
        .and_then(|o| o.get("push"))
        .and_then(|p| p.get("branches"))
        .and_then(Value::as_sequence)
        .map(|b| b.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    for want in ["main", "release/**"] {
        if !branches.contains(&want) {
            problems.push(format!("it doesn't run on a push to {want}"));
        }
    }
    let ci_names: BTreeSet<String> = jobs(&ci)
        .iter()
        .map(|(_, j)| text(j, "name").to_string())
        .collect();
    for (id, job) in jobs(&workflow) {
        if job.get("timeout-minutes").and_then(Value::as_u64).is_none() {
            problems.push(format!("{id}: no time limit"));
        }
        if ci_names.contains(text(&job, "name")) {
            problems.push(format!("{id}: named as a job of ci.yml"));
        }
        for step in steps_of(&job) {
            let uses = text(&step, "uses");
            if !uses.is_empty() && !is_pinned(uses) {
                problems.push(format!("{id}: `{uses}` isn't pinned to a commit"));
            }
        }
    }
    problems
}

#[test]
fn build_cache_reads_only_and_pins_its_actions() {
    let (cache, ci) = (workflow("build-cache.yml"), ci_yml());
    assert_eq!(build_cache_problems(&cache, &ci), Vec::<String>::new());
    let cases = [
        (
            "permissions:\n  contents: read\n",
            "permissions:\n  contents: write\n",
            "permissions",
        ),
        (
            "branches: [main, \"release/**\"]",
            "branches: [main]",
            "release/**",
        ),
        (
            "    name: Build Cache (Clippy)\n    runs-on: ubuntu-latest\n    timeout-minutes: 30\n",
            "    name: Build Cache (Clippy)\n    runs-on: ubuntu-latest\n",
            "clippy: no time limit",
        ),
        ("name: Build Cache (Clippy)", "name: Clippy", "named as a job of ci.yml"),
        (
            "taiki-e/install-action@f3a5dec8ce3745cc672898b7480dc5425573cb87",
            "taiki-e/install-action@v2",
            "isn't pinned",
        ),
        (
            "          tool: nextest@0.9.152\n",
            "          tool: nextest@0.9.152\n        env:\n          GITHUB_TOKEN: ${{ secrets.GITHUB_TOKEN }}\n",
            "secret",
        ),
    ];
    for (from, to, want) in cases {
        let got = build_cache_problems(&replaced(&cache, from, to), &ci);
        assert!(got.iter().any(|p| p.contains(want)), "{to}: {got:?}");
    }
}
