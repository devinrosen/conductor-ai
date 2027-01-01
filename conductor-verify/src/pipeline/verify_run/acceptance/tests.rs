//! The acceptance checks against scratch repos in command mode, with evidence files. Cargo mode
//! (the comparison of the tests) and the script around the command are in
//! `.conductor/tests/test-acceptance-checks.sh`.

use serde_json::{json, Value};

use super::super::tests::{Scratch, HOST};
use super::*;

const LINT: &str = "lint: echo lint >> LOG";

struct Case {
    sc: Scratch,
    lint: String,
    test: String,
    device: String,
}

impl Case {
    fn new() -> Case {
        let sc = Scratch::new();
        let r = |part| result(&sc, part, None, None, true);
        let checks = r(Part::Checks);
        let device = r(Part::Device);
        assert_eq!(checks.left.len(), 2, "{:?}", checks.left);
        assert!(checks.left[0].starts_with(&LINT[..14]), "{:?}", checks.left);
        Case {
            lint: checks.left[0].clone(),
            test: checks.left[1].clone(),
            device: device.left[0].clone(),
            sc,
        }
    }

    fn evidence(&self, verified: Value, ci: Value) -> Value {
        json!({"head": self.sc.head(), "verified": verified, "ci": ci})
    }

    fn run(&self, part: Part, evidence: Option<Value>) -> AcceptanceResult {
        result(&self.sc, part, None, evidence, false)
    }

    fn list(&self, part: Part, evidence: Option<Value>) -> AcceptanceResult {
        result(&self.sc, part, None, evidence, true)
    }

    fn ran(&self) -> (usize, usize, usize) {
        (
            self.sc.ran("lint"),
            self.sc.ran("test"),
            self.sc.ran("device"),
        )
    }
}

/// Part `part` of `sc`'s checks, outside a workflow step and without evidence.
fn options(sc: &Scratch, part: Part) -> AcceptanceOptions {
    AcceptanceOptions {
        repo: sc.repo.clone(),
        config: sc.repo.join(".conductor/verify.toml"),
        config_display: ".conductor/verify.toml".to_string(),
        base: "main".to_string(),
        part,
        since: None,
        evidence: None,
        proof_tests: None,
        list: false,
        compute_places: ComputePlaces::of(2),
        step: None,
        run_id: None,
    }
}

fn outcome(
    sc: &Scratch,
    part: Part,
    since: Option<String>,
    evidence: Option<Value>,
    list: bool,
) -> AcceptanceOutcome {
    let opts = AcceptanceOptions {
        since,
        list,
        ..options(sc, part)
    };
    outcome_of(opts, evidence)
}

fn outcome_of(opts: AcceptanceOptions, evidence: Option<Value>) -> AcceptanceOutcome {
    let dir = tempfile::tempdir().unwrap();
    let file = evidence.map(|e| {
        let p = dir.path().join("evidence.json");
        std::fs::write(&p, e.to_string()).unwrap();
        p
    });
    let opts = AcceptanceOptions {
        evidence: file,
        ..opts
    };
    run_acceptance_with(&HOST, &opts, Reporter::silent())
}

fn result(
    sc: &Scratch,
    part: Part,
    since: Option<String>,
    evidence: Option<Value>,
    list: bool,
) -> AcceptanceResult {
    match outcome(sc, part, since, evidence, list) {
        AcceptanceOutcome::Result(r) => *r,
        other => panic!("acceptance-checks ended {other:?}"),
    }
}

fn check<'a>(r: &'a AcceptanceResult, name: &str) -> &'a AcceptanceCheck {
    r.checks
        .iter()
        .find(|c| c.name == name)
        .unwrap_or_else(|| panic!("no {name} in {:?}", r.checks))
}

#[test]
fn what_verify_passed_on_this_commit_doesnt_run_again() {
    let c = Case::new();
    let all = json!([c.lint, c.test, c.device]);
    let r = c.list(Part::Checks, Some(c.evidence(all.clone(), Value::Null)));
    assert_eq!((r.left.len(), r.device_left.len()), (0, 0));
    let r = c.run(Part::Checks, Some(c.evidence(all, Value::Null)));
    assert!(r.passed);
    assert_eq!(c.ran(), (0, 0, 0));
    for name in [&c.lint, &c.test, &c.device] {
        let k = check(&r, name);
        assert_eq!((k.status.as_str(), k.source.as_str()), ("pass", "verify"));
        assert_eq!(k.commit, c.sc.head());
    }
}

#[test]
fn a_new_commit_after_verify_runs_every_check() {
    let c = Case::new();
    let old = c.evidence(json!([c.lint, c.test, c.device]), Value::Null);
    c.sc.write("ios/a.swift", "let a = 3\n");
    c.sc.commit("fix");
    let r = c.run(Part::Checks, Some(old));
    assert_eq!(c.ran(), (1, 1, 0));
    assert_eq!(r.device_left, vec![c.device.clone()]);
    assert_eq!(
        check(&r, &c.lint).reason,
        "the evidence is for another commit"
    );
    assert_eq!(check(&r, &c.lint).source, "ran");
}

#[test]
fn a_pass_on_unchanged_files_of_another_commit_doesnt_count() {
    let c = Case::new();
    c.sc.run(Stage::Device);
    c.sc.write("src/x.c", "int x = 1;\n");
    c.sc.commit("src only");
    // verify would skip the device stage here (#4116).
    c.run(Part::Device, None);
    assert_eq!(c.sc.ran("device"), 2);
}

#[test]
fn only_what_is_left_runs_and_the_device_part_is_named_apart() {
    let c = Case::new();
    let e = c.evidence(json!([c.lint, c.test]), Value::Null);
    let r = c.run(Part::Checks, Some(e.clone()));
    assert_eq!(c.ran(), (0, 0, 0));
    assert_eq!(r.device_left, vec![c.device.clone()]);
    assert!(r.checks.iter().all(|k| k.stage != "device"));
    let r = c.run(Part::Device, Some(e));
    assert!(r.passed);
    assert_eq!(c.ran(), (0, 0, 1));
    assert!(r.device_left.is_empty());
}

#[test]
fn cis_result_counts_as_run() {
    let c = Case::new();
    let step = |r: &str| json!({"result": r, "job": "Checks", "url": "https://ci/1"});
    let e = c.evidence(
        Value::Null,
        json!({"base": "abc", "checks": {(c.lint.as_str()): step("pass"), (c.test.as_str()): step("not_run")}}),
    );
    let r = c.run(Part::Checks, Some(e));
    assert_eq!(c.ran(), (0, 1, 0));
    assert_eq!(r.ci_base, "abc");
    let k = check(&r, &c.lint);
    assert_eq!((k.source.as_str(), k.url.as_str()), ("ci", "https://ci/1"));
    assert!(check(&r, &c.test).reason.contains("CI skipped it"));
}

#[test]
fn a_failure_in_ci_fails_without_a_run_and_lists_the_rest() {
    let c = Case::new();
    let e = c.evidence(
        Value::Null,
        json!({"checks": {(c.lint.as_str()): {"result": "fail", "job": "Lint", "url": "https://ci/2"}}}),
    );
    let r = c.run(Part::Checks, Some(e));
    assert!(!r.passed);
    assert_eq!(c.ran(), (0, 0, 0));
    assert!(check(&r, &c.lint).detail.contains("https://ci/2"));
    let k = check(&r, &c.test);
    assert_eq!((k.status.as_str(), k.commit.as_str()), ("not_run", ""));
}

#[test]
fn a_failure_in_ci_fails_a_check_verify_passed_here() {
    let c = Case::new();
    let all = json!([c.lint, c.test, c.device]);
    let fail = json!({"result": "fail", "job": "Lint", "url": "https://ci/2"});
    let e = c.evidence(all, json!({"checks": {(c.lint.as_str()): fail}}));
    let r = c.run(Part::Checks, Some(e));
    assert!(!r.passed);
    assert_eq!(c.ran(), (0, 0, 0));
    let k = check(&r, &c.lint);
    assert_eq!((k.status.as_str(), k.source.as_str()), ("fail", "ci"));
    assert_eq!((k.job.as_str(), k.url.as_str()), ("Lint", "https://ci/2"));
    assert_eq!(k.summary, "CI job `Lint` failed it on this commit");
}

#[test]
fn an_unfinished_or_skipped_step_in_ci_leaves_verifys_pass() {
    let c = Case::new();
    let all = json!([c.lint, c.test, c.device]);
    let step = |r: &str| json!({"result": r, "job": "Checks", "url": "https://ci/1"});
    let e = c.evidence(
        all,
        json!({"checks": {(c.lint.as_str()): step("pending"), (c.test.as_str()): step("not_run")}}),
    );
    let r = c.run(Part::Checks, Some(e));
    assert!(r.passed);
    assert_eq!(c.ran(), (0, 0, 0));
    for name in [&c.lint, &c.test] {
        assert_eq!(check(&r, name).source, "verify");
    }
}

#[test]
fn a_failure_in_ci_of_a_name_verify_doesnt_have_is_a_failed_check() {
    let c = Case::new();
    let all = json!([c.lint, c.test, c.device]);
    let fail = json!({"result": "fail", "job": "Pipeline Base", "url": "https://ci/3"});
    let e = c.evidence(all, json!({"checks": {"pipeline base tests": fail}}));
    for list in [false, true] {
        let r = result(&c.sc, Part::Checks, None, Some(e.clone()), list);
        assert!(!r.passed, "list {list}");
        let k = check(&r, "pipeline base tests");
        assert_eq!(
            (k.status.as_str(), k.source.as_str(), k.stage.as_str()),
            ("fail", "ci", "ci")
        );
        assert_eq!(
            (k.job.as_str(), k.url.as_str()),
            ("Pipeline Base", "https://ci/3")
        );
        assert_eq!(k.commit, c.sc.head());
        assert!(k.detail.contains("https://ci/3"));
        assert!(r.left.is_empty(), "{:?}", r.left);
        assert_eq!(check(&r, &c.lint).source, "verify");
    }
    assert_eq!(c.ran(), (0, 0, 0));
    let r = c.run(Part::Device, Some(e));
    assert!(r.passed, "the device part doesn't add it again");
    assert!(r.checks.iter().all(|k| k.name != "pipeline base tests"));
}

#[test]
fn a_failing_check_gives_its_output() {
    let c = Case::new();
    std::fs::write(&c.sc.fail_flag, "").unwrap();
    let r = c.run(Part::Device, None);
    assert!(!r.passed);
    let k = check(&r, &c.device);
    assert_eq!((k.status.as_str(), k.source.as_str()), ("fail", "ran"));
    assert!(k.detail.contains("Command: "), "{}", k.detail);
}

#[test]
fn a_base_merge_adds_the_checks_of_the_files_it_brought_in() {
    let sc = Scratch::new();
    // A branch that doesn't touch ios/, so its own diff needs no device check.
    sc.git(&["checkout", "-q", "main"]);
    sc.git(&["checkout", "-q", "-b", "other"]);
    sc.write("src/x.c", "int x = 5;\n");
    let before = sc.commit("src change");
    sc.git(&["checkout", "-q", "main"]);
    sc.write("ios/a.swift", "let a = 9\n");
    sc.commit("base moved");
    sc.git(&["checkout", "-q", "other"]);
    sc.git(&["merge", "-q", "--no-edit", "main"]);
    let own = result(&sc, Part::Checks, None, None, true);
    assert!(own.device_left.is_empty(), "{:?}", own.device_left);
    let wide = result(&sc, Part::Checks, Some(before), None, true);
    assert_eq!(wide.device_left.len(), 1);
    // A commit git doesn't know: every check.
    let unknown = result(&sc, Part::Checks, Some("0".repeat(40)), None, true);
    assert_eq!(unknown.device_left.len(), 1);
}

#[test]
fn a_config_error_is_an_error_not_a_result() {
    let sc = Scratch::new();
    sc.write(".conductor/verify.toml", "nonsense = [\n");
    assert!(matches!(
        outcome(&sc, Part::Checks, None, None, false),
        AcceptanceOutcome::Error(_)
    ));
}

/// Each of `tests` (`(file, name)`) as `<state>: <why>` after part `part` ran.
fn proof(sc: &Scratch, part: Part, tests: &[(&str, &str)]) -> Vec<String> {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("proof.json");
    let list: Vec<Value> = tests
        .iter()
        .map(|(f, n)| json!({"file": f, "name": n}))
        .collect();
    std::fs::write(&file, Value::from(list).to_string()).unwrap();
    let opts = |list| AcceptanceOptions {
        proof_tests: Some(file.clone()),
        list,
        ..options(sc, part)
    };
    let run = |list| match run_acceptance_with(&HOST, &opts(list), Reporter::silent()) {
        AcceptanceOutcome::Result(r) => serde_json::to_value(r.proof_tests).unwrap(),
        other => panic!("acceptance-checks ended {other:?}"),
    };
    assert_eq!(
        run(true),
        json!([]),
        "a listing says nothing about the tests"
    );
    let states = run(false);
    let states = states.as_array().unwrap();
    assert_eq!(states.len(), tests.len());
    states
        .iter()
        .map(|s| {
            format!(
                "{}: {}",
                s["state"].as_str().unwrap(),
                s["why"].as_str().unwrap()
            )
        })
        .collect()
}

fn assert_starts(got: &[String], want: &[&str]) {
    assert_eq!(got.len(), want.len(), "{got:?}");
    for (g, w) in got.iter().zip(want) {
        assert!(g.starts_with(w), "expected {w}, got {got:?}");
    }
}

#[test]
fn a_shell_case_passed_when_its_file_was_among_those_that_ran() {
    let sc = Scratch::new();
    sc.git(&["checkout", "-q", "main"]);
    // A change under .conductor/ also runs `conductor workflow validate`, and CI has no conductor.
    let config = sc.config_text("");
    sc.write(
        ".conductor/verify.toml",
        &format!("conductor = \"true\"\n{config}"),
    );
    sc.write(".conductor/tests/run.sh", "echo 'passed: 1, failed: 0'\n");
    sc.write(".conductor/tests/test-b.sh", "case_begin \"b holds\"\n");
    sc.commit("tests");
    sc.git(&["checkout", "-q", "feat"]);
    sc.git(&["merge", "-q", "--no-edit", "main"]);
    sc.write(".conductor/tests/test-a.sh", "case_begin \"a holds\"\n");
    sc.commit("a test");
    let tests = [
        (".conductor/tests/test-a.sh", "a holds"),
        (".conductor/tests/test-b.sh", "b holds"),
        (".conductor/tests/test-a.sh", "a never holds"),
        (".conductor/tests/test-c.sh", "c holds"),
    ];
    assert_starts(
        &proof(&sc, Part::Checks, &tests),
        &[
            "passed: `pipeline script tests` passed",
            "not_run: `pipeline script tests` left its file out",
            "missing: the file has no test of that name",
            "missing: the commit has no such file",
        ],
    );
    // The device part runs no script test.
    assert_starts(
        &proof(&sc, Part::Device, &tests[..1]),
        &["not_run: `pipeline script tests` didn't run"],
    );
}

#[test]
fn a_swift_test_is_never_said_to_have_passed() {
    let sc = Scratch::new();
    sc.write("ios/CardTests.swift", "func testHeight() {}\n");
    sc.commit("a test");
    let tests = [
        ("ios/CardTests.swift", "testHeight"),
        ("ios/CardTests.swift", "testDepth"),
    ];
    let got = proof(&sc, Part::Device, &tests);
    assert_starts(&got, &["unclear: `test_when: ", "missing: "]);
    std::fs::write(&sc.fail_flag, "").unwrap();
    let got = proof(&sc, Part::Device, &tests[..1]);
    assert_starts(&got, &["not_run: "]);
}

#[test]
fn an_unreadable_list_of_proof_tests_doesnt_fail_the_checks() {
    let sc = Scratch::new();
    let opts = AcceptanceOptions {
        proof_tests: Some(sc.repo.join("absent.json")),
        ..options(&sc, Part::Checks)
    };
    match run_acceptance_with(&HOST, &opts, Reporter::silent()) {
        AcceptanceOutcome::Result(r) => assert!(r.passed && r.proof_tests.is_empty()),
        other => panic!("acceptance-checks ended {other:?}"),
    }
}

/// A check that fails on a full disk stops the checks with no result (#4449), so no fix agent
/// starts for it.
#[test]
fn a_check_that_fails_on_a_full_disk_is_named_as_that() {
    let sc = Scratch::new();
    sc.write(
        ".conductor/verify.toml",
        "conductor = \"true\"\n[commands]\nlint = [\"echo 'write failed: No space left on device' >&2; exit 1\"]\n\
         test = [\"true\"]\n",
    );
    sc.commit("a full disk");
    match outcome(&sc, Part::Checks, None, None, false) {
        AcceptanceOutcome::DiskFull { command } => assert!(command.contains("exit 1"), "{command}"),
        other => panic!("acceptance-checks ended {other:?}"),
    }
}

// --- what an earlier step passed on the same commit (#4706) ---------------------------------

/// `opts` as the workflow step `step` of the run `run of <step>`.
fn in_step(opts: AcceptanceOptions, step: &str) -> AcceptanceOptions {
    AcceptanceOptions {
        step: Some(step.to_string()),
        run_id: Some(format!("run of {step}")),
        ..opts
    }
}

fn done(opts: AcceptanceOptions, evidence: Option<Value>) -> AcceptanceResult {
    match outcome_of(opts, evidence) {
        AcceptanceOutcome::Result(r) => *r,
        other => panic!("acceptance-checks ended {other:?}"),
    }
}

/// Part `part` in the step `step`, without evidence.
fn step(c: &Case, part: Part, step: &str) -> AcceptanceResult {
    done(in_step(options(&c.sc, part), step), None)
}

/// The names in the record of HEAD.
fn kept(sc: &Scratch) -> Vec<String> {
    let store = Store::open(&sc.repo).unwrap();
    store.read_checks(&sc.head()).checks.into_keys().collect()
}

#[test]
fn a_pass_of_an_earlier_step_on_this_commit_is_reused() {
    let c = Case::new();
    let first = step(&c, Part::Checks, "approval-checks");
    let k = check(&first, &c.lint);
    assert_eq!(
        (k.source.as_str(), k.step.as_str(), k.run_id.as_str()),
        ("ran", "", "")
    );
    step(&c, Part::Device, "approval-checks");
    assert_eq!(c.ran(), (1, 1, 1));

    let listed = c.list(Part::Checks, None);
    assert!(listed.left.is_empty(), "{:?}", listed.left);
    assert!(listed.device_left.is_empty(), "{:?}", listed.device_left);
    let r = step(&c, Part::Checks, "acceptance-checks");
    assert!(r.passed);
    assert_eq!(c.ran(), (1, 1, 1), "nothing ran again");
    for name in [&c.lint, &c.test, &c.device] {
        let k = check(&r, name);
        assert_eq!(
            (k.status.as_str(), k.source.as_str()),
            ("pass", "earlier_step")
        );
        assert_eq!(k.step, "approval-checks");
        assert_eq!(k.run_id, "run of approval-checks");
        assert_eq!(k.commit, c.sc.head());
        let want = format!("passed in approval-checks on {}: ok", &c.sc.head()[..7]);
        assert_eq!((k.summary.as_str(), k.seconds), (want.as_str(), 0));
    }
    // A reused pass isn't written again: a third step still names the first.
    let r = step(&c, Part::Checks, "fixed-checks");
    assert_eq!(check(&r, &c.lint).step, "approval-checks");
}

#[test]
fn a_new_commit_runs_every_check_again() {
    let c = Case::new();
    step(&c, Part::Checks, "approval-checks");
    c.sc.write("README.md", "# changed\n");
    c.sc.commit("only a document");
    let r = step(&c, Part::Checks, "acceptance-checks");
    assert_eq!(c.ran(), (2, 2, 0));
    assert_eq!(check(&r, &c.lint).source, "ran");
}

#[test]
fn a_dirty_tree_neither_uses_nor_keeps_a_pass() {
    // A changed tracked file, then an untracked one.
    for path in ["src/x.c", "stray.txt"] {
        let c = Case::new();
        c.sc.write(path, "int x = 7;\n");
        step(&c, Part::Checks, "approval-checks");
        assert!(kept(&c.sc).is_empty(), "{path}: a dirty run kept a pass");
        let clean = || {
            c.sc.git(&["checkout", "-q", "--", "."]);
            c.sc.git(&["clean", "-qfd"]);
        };
        clean();
        step(&c, Part::Checks, "approval-checks");
        assert_eq!(c.ran(), (2, 2, 0), "{path}");
        c.sc.write(path, "int x = 7;\n");
        step(&c, Part::Checks, "acceptance-checks");
        assert_eq!(c.ran(), (3, 3, 0), "{path}: a dirty tree used a pass");
        clean();
        step(&c, Part::Checks, "acceptance-checks");
        assert_eq!(c.ran(), (3, 3, 0), "{path}: the clean tree's pass holds");
    }
}

#[test]
fn a_check_that_leaves_a_file_behind_is_not_kept() {
    let sc = Scratch::new();
    let config = sc
        .config_text("")
        .replace("lint = [\"", "lint = [\"echo x > left-behind.txt; ");
    sc.write(
        ".conductor/verify.toml",
        &format!("conductor = \"true\"\n{config}"),
    );
    sc.commit("a lint that writes");
    done(in_step(options(&sc, Part::Checks), "approval-checks"), None);
    // The build stage, before it, may have kept its own.
    let kept = kept(&sc);
    assert!(!kept.iter().any(|n| n.starts_with("lint: ")), "{kept:?}");
}

#[test]
fn changed_deciders_run_the_check_and_a_failure_forgets_its_pass() {
    let c = Case::new();
    // Outside the repo, so the commit and the tree stay the same.
    let config = c.sc.repo.parent().unwrap().join("verify.toml");
    let text = c.sc.config_text("");
    let device = |name: &str| {
        let opts = AcceptanceOptions {
            config: config.clone(),
            ..options(&c.sc, Part::Device)
        };
        done(in_step(opts, name), None)
    };
    std::fs::write(&config, &text).unwrap();
    device("one");
    device("two");
    assert_eq!(c.sc.ran("device"), 1);

    std::fs::write(&config, format!("{text}# a comment\n")).unwrap();
    assert!(device("three").passed);
    assert_eq!(c.sc.ran("device"), 2, "changed deciders");
    let r = device("four");
    assert_eq!(check(&r, &c.device).step, "three", "the entry is replaced");

    std::fs::write(&config, &text).unwrap();
    std::fs::write(&c.sc.fail_flag, "").unwrap();
    assert!(!device("five").passed);
    assert_eq!(c.sc.ran("device"), 3);
    assert!(kept(&c.sc).is_empty(), "the failure removed the entry");
    std::fs::remove_file(&c.sc.fail_flag).unwrap();
    assert!(device("six").passed);
    assert_eq!(c.sc.ran("device"), 4, "a failure is never reused");
}

#[test]
fn verifys_record_goes_before_an_earlier_step_and_that_before_ci() {
    let c = Case::new();
    step(&c, Part::Checks, "approval-checks");
    let ci = json!({"result": "pass", "job": "Checks", "url": "https://ci/1"});
    let e = c.evidence(
        json!([c.lint]),
        json!({"checks": {(c.lint.as_str()): ci, (c.test.as_str()): ci}}),
    );
    let r = done(
        in_step(options(&c.sc, Part::Checks), "acceptance-checks"),
        Some(e),
    );
    assert_eq!(check(&r, &c.lint).source, "verify");
    assert_eq!(check(&r, &c.test).source, "earlier_step");
    assert_eq!(c.ran(), (1, 1, 0));
}

#[test]
fn a_failure_in_ci_goes_before_an_earlier_steps_pass() {
    let c = Case::new();
    step(&c, Part::Checks, "approval-checks");
    let fail = json!({"result": "fail", "job": "Checks", "url": "https://ci/1"});
    let e = c.evidence(Value::Null, json!({"checks": {(c.lint.as_str()): fail}}));
    let r = done(
        in_step(options(&c.sc, Part::Checks), "acceptance-checks"),
        Some(e),
    );
    assert!(!r.passed);
    let k = check(&r, &c.lint);
    assert_eq!((k.status.as_str(), k.source.as_str()), ("fail", "ci"));
    assert_eq!(c.ran(), (1, 1, 0), "nothing ran again");
}

#[test]
fn a_result_of_verify_or_ci_and_a_run_by_hand_are_not_kept() {
    let c = Case::new();
    c.run(Part::Checks, None);
    assert!(kept(&c.sc).is_empty(), "a run by hand");
    let ci = json!({"result": "pass", "job": "Checks", "url": "https://ci/1"});
    let e = c.evidence(json!([c.lint]), json!({"checks": {(c.test.as_str()): ci}}));
    let opts = in_step(options(&c.sc, Part::Checks), "approval-checks");
    assert!(done(opts, Some(e)).passed);
    assert_eq!(c.ran(), (1, 1, 0));
    assert!(kept(&c.sc).is_empty(), "{:?}", kept(&c.sc));
}

#[test]
fn a_record_of_another_version_or_an_unreadable_one_counts_as_none() {
    let c = Case::new();
    step(&c, Part::Checks, "approval-checks");
    let git_dir = c.sc.git(&["rev-parse", "--absolute-git-dir"]);
    let file = std::path::Path::new(&git_dir)
        .join("conductor-verify")
        .join(c.sc.head())
        .join("checks.json");
    let text = std::fs::read_to_string(&file).unwrap();
    let mut record: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(record["version"], 1);
    record["version"] = json!(2);
    for (i, bad) in [record.to_string(), "not json".to_string()]
        .iter()
        .enumerate()
    {
        std::fs::write(&file, bad).unwrap();
        step(&c, Part::Checks, "acceptance-checks");
        assert_eq!(c.ran(), (2 + i, 2 + i, 0));
        assert_eq!(kept(&c.sc).len(), 2, "a new record replaced it");
    }
}

#[test]
fn a_pass_in_another_worktree_isnt_found() {
    let c = Case::new();
    step(&c, Part::Checks, "approval-checks");
    let other = c.sc.repo.parent().unwrap().join("other");
    c.sc.git(&["worktree", "add", "-q", "--detach", other.to_str().unwrap()]);
    let opts = AcceptanceOptions {
        repo: other.clone(),
        config: other.join(".conductor/verify.toml"),
        ..options(&c.sc, Part::Checks)
    };
    let r = done(in_step(opts, "acceptance-checks"), None);
    assert_eq!(r.head, c.sc.head());
    assert_eq!(c.ran(), (2, 2, 0));
}

#[test]
fn a_full_disk_keeps_what_passed_before_it() {
    let sc = Scratch::new();
    let config = sc.config_text("").replace(
        "test = [\"echo test",
        "test = [\"echo 'No space left on device' >&2; exit 1; echo test",
    );
    sc.write(
        ".conductor/verify.toml",
        &format!("conductor = \"true\"\n{config}"),
    );
    sc.commit("a full disk in the tests");
    for _ in 0..2 {
        let opts = in_step(options(&sc, Part::Checks), "acceptance-checks");
        assert!(matches!(
            outcome_of(opts, None),
            AcceptanceOutcome::DiskFull { .. }
        ));
    }
    assert_eq!(sc.ran("lint"), 1);
    assert!(!kept(&sc).iter().any(|n| n.starts_with("test: ")));
}
