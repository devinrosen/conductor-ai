//! The acceptance checks against scratch repos in command mode, with evidence files. Cargo mode
//! (the comparison of the tests) and the script around the command are in
//! `.conductor/tests/test-acceptance-checks.sh`.

use serde_json::{json, Value};

use super::super::tests::Scratch;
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

fn outcome(
    sc: &Scratch,
    part: Part,
    since: Option<String>,
    evidence: Option<Value>,
    list: bool,
) -> AcceptanceOutcome {
    let dir = tempfile::tempdir().unwrap();
    let file = evidence.map(|e| {
        let p = dir.path().join("evidence.json");
        std::fs::write(&p, e.to_string()).unwrap();
        p
    });
    run_acceptance_with(
        &AcceptanceOptions {
            repo: sc.repo.clone(),
            config: sc.repo.join(".conductor/verify.toml"),
            config_display: ".conductor/verify.toml".to_string(),
            base: "main".to_string(),
            part,
            since,
            evidence: file,
            proof_tests: None,
            list,
            compute_places: Some(2),
        },
        Reporter::silent(),
    )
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
        repo: sc.repo.clone(),
        config: sc.repo.join(".conductor/verify.toml"),
        config_display: ".conductor/verify.toml".to_string(),
        base: "main".to_string(),
        part,
        since: None,
        evidence: None,
        proof_tests: Some(file.clone()),
        list,
        compute_places: Some(2),
    };
    let run = |list| match run_acceptance_with(&opts(list), Reporter::silent()) {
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
        repo: sc.repo.clone(),
        config: sc.repo.join(".conductor/verify.toml"),
        config_display: ".conductor/verify.toml".to_string(),
        base: "main".to_string(),
        part: Part::Checks,
        since: None,
        evidence: None,
        proof_tests: Some(sc.repo.join("absent.json")),
        list: false,
        compute_places: Some(2),
    };
    match run_acceptance_with(&opts, Reporter::silent()) {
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
    let opts = AcceptanceOptions {
        repo: sc.repo.clone(),
        config: sc.repo.join(".conductor/verify.toml"),
        config_display: ".conductor/verify.toml".to_string(),
        base: "main".to_string(),
        part: Part::Checks,
        since: None,
        evidence: None,
        proof_tests: None,
        list: false,
        compute_places: Some(2),
    };
    match run_acceptance_with(&opts, Reporter::silent()) {
        AcceptanceOutcome::DiskFull { command } => assert!(command.contains("exit 1"), "{command}"),
        other => panic!("acceptance-checks ended {other:?}"),
    }
}
