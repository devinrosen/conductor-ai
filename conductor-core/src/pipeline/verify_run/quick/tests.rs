//! What the quick check decides without running cargo. The checks it runs, with a stub cargo, are
//! in `.conductor/tests/test-quick-check.sh`; which tests are near a file is in `near`.

use super::super::store::Store;
use super::super::tests::Scratch;
use super::*;

const CI: &str = "jobs:\n  a:\n    steps:\n      - name: \"ran: cargo fmt\"\n        run: echo\n";

/// A scratch repo in cargo mode with the setting on, and its reviewed commit.
fn scratch() -> (Scratch, String) {
    let sc = Scratch::new();
    sc.write(
        ".conductor/verify.toml",
        "after_review = \"quick\"\ncrates = [\"core\"]\n",
    );
    sc.write(".github/workflows/ci.yml", CI);
    sc.write("core/src/a.rs", "// a\n");
    let reviewed = sc.commit("cargo mode");
    (sc, reviewed)
}

fn run(sc: &Scratch, since: &str) -> QuickOutcome {
    let opts = VerifyOptions {
        repo: sc.repo.clone(),
        config: sc.repo.join(".conductor/verify.toml"),
        config_display: ".conductor/verify.toml".to_string(),
        base: "main".to_string(),
        stage: None,
        summary: false,
        defer: false,
        early: false,
        device_on_base: false,
        compute_places: Some(2),
        passed_suites: None,
        run_id: None,
    };
    run_quick_with(&opts, since, Reporter::silent())
}

fn result(sc: &Scratch, since: &str) -> QuickResult {
    match run(sc, since) {
        QuickOutcome::Result(r) => *r,
        other => panic!("quick-check ended {other:?}"),
    }
}

#[test]
fn a_fix_of_documents_passes_without_a_check_and_keeps_no_result() {
    let (sc, reviewed) = scratch();
    sc.write("README.md", "# changed\n");
    let head = sc.commit("docs");
    let r = result(&sc, &reviewed);
    assert_eq!((r.mode.as_str(), r.passed), ("quick", true), "{r:?}");
    assert_eq!(r.head, head);
    assert!(r.checks.is_empty());
    let store = Store::open(&sc.repo).unwrap();
    for stage in Stage::ALL {
        assert!(store.read(&head, stage).is_none(), "{stage} has a record");
    }
    let json = serde_json::to_value(&r).unwrap();
    assert!(json.get("tested_sha").is_none(), "{json}");
}

#[test]
fn an_uncommitted_change_is_placed_and_names_no_commit() {
    let (sc, reviewed) = scratch();
    sc.write("README.md", "# not committed\n");
    let r = result(&sc, &reviewed);
    assert_eq!((r.passed, r.head.as_str()), (true, ""), "{r:?}");
    sc.write("new.sh", "echo\n");
    assert_eq!(result(&sc, &reviewed).mode, "full");
}

#[test]
fn what_it_cant_place_or_compare_asks_for_the_full_verify() {
    let (sc, reviewed) = scratch();
    sc.write("Cargo.toml", "[workspace]\n");
    sc.commit("manifest");
    let r = result(&sc, &reviewed);
    assert_eq!((r.mode.as_str(), r.passed), ("full", false));
    assert!(r.reason.starts_with("Cargo.toml: "), "{}", r.reason);
    sc.git(&["checkout", "-q", "main"]);
    sc.write("src/x.c", "int y;\n");
    let other = sc.commit("another branch");
    sc.git(&["checkout", "-q", "feat"]);
    for since in ["", "--output=x", "0123456789abcdef", other.as_str()] {
        assert_eq!(result(&sc, since).mode, "full", "{since}");
    }
}

#[test]
fn commands_ask_for_the_full_verify() {
    let sc = Scratch::new();
    let r = result(&sc, &sc.head());
    assert_eq!(r.mode, "full");
    assert!(r.reason.contains("[commands]"), "{}", r.reason);
}

#[test]
fn a_repo_whose_ci_cant_stand_in_is_refused() {
    let (sc, reviewed) = scratch();
    sc.write(".conductor/pipeline.toml", "[ci]\npr_checks = false\n");
    match run(&sc, &reviewed) {
        QuickOutcome::Error(e) => assert!(e.contains("runs_on_prs = false"), "{e}"),
        other => panic!("{other:?}"),
    }
}
