//! The refusal that needs `pipeline.toml`, which this crate reads for conductor-verify. The rest of
//! the quick check is tested there.

use super::super::ComputePlaces;
use super::*;
use crate::test_helpers::write_fixture;

const CI: &str = "jobs:\n  a:\n    steps:\n      - name: \"ran: cargo fmt\"\n        run: echo\n";

#[test]
fn a_repo_whose_ci_cant_stand_in_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path();
    write_fixture(
        repo,
        ".conductor/verify.toml",
        "after_review = \"quick\"\ncrates = [\"core\"]\n",
    );
    write_fixture(repo, ".github/workflows/ci.yml", CI);
    write_fixture(
        repo,
        ".conductor/pipeline.toml",
        "[ci]\npr_checks = false\n",
    );
    let git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.com",
                "-c",
                "commit.gpgsign=false",
                "-c",
                "core.hooksPath=/dev/null",
            ])
            .args(args)
            .current_dir(repo)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    git(&["init", "-q", "-b", "main"]);
    git(&["add", "-A"]);
    git(&["commit", "-q", "-m", "cargo mode"]);
    let reviewed = git(&["rev-parse", "HEAD"]);
    let opts = VerifyOptions {
        repo: repo.to_path_buf(),
        config: repo.join(".conductor/verify.toml"),
        config_display: ".conductor/verify.toml".to_string(),
        base: "main".to_string(),
        stage: None,
        summary: false,
        defer: false,
        early: false,
        device_on_base: false,
        before_pr: false,
        compute_places: ComputePlaces::of(2),
        passed_suites: None,
        run_id: None,
    };
    match run_quick(&opts, &reviewed) {
        QuickOutcome::Error(e) => assert!(e.contains("runs_on_prs = false"), "{e}"),
        other => panic!("{other:?}"),
    }
}
