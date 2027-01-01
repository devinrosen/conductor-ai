use std::path::{Path, PathBuf};

use super::*;
use crate::pipeline::verify_run::result::{StageStatus, VerifyResult};
use crate::pipeline::verify_run::schema::{check_result, ScriptSource};
use crate::pipeline::verify_run::{
    run_verify, ComputePlaces, VerifyOptions, VerifyOutcome, ON_BASE_LINE,
};

/// The device stage covers `ios/`; `src/` is code with no device commands, so it isn't covered.
const CONFIG: &str = r#"[commands]
lint = ["true"]
test = ["true"]

[[test_when]]
paths = ["ios/"]
run = "true"
stage = "device"
"#;

const SETTING: &str =
    "[queue.branch_suites]\nmerges_between_runs = 3\nbase_branch = \"release/*\"\n";

/// The suites run only at the release (#4594).
const AT_RELEASE: &str =
    "[queue.branch_suites]\nruns_only_at_release = true\nbase_branch = \"release/*\"\n";

/// Device commands that cover only `ios/App/` (#4594); `src/` and the rest of `ios/` are code the
/// `test` commands run.
const DEVICE_PATHS: &str = r#"[commands]
lint = ["true"]
test = ["true"]
device = ["true"]
device_paths = ["ios/App/**"]
"#;

/// [`DEVICE_PATHS`] without the setting: the device commands cover all code, as before it.
const DEVICE_ALL_CODE: &str = r#"[commands]
lint = ["true"]
test = ["true"]
device = ["true"]
"#;

const BASE: &str = "release/x";

fn git(dir: &Path, args: &[&str]) -> String {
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
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// Merge `origin/release/x` into the worktree and expect a conflict that leaves `MERGE_HEAD`, so
/// the commit that resolves it has two parents. Same identity flags as [`git`]: a CI runner has
/// none of its own.
fn merge_conflicts(dir: &Path) {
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
            "merge",
            "--no-ff",
            "--no-edit",
            &format!("origin/{BASE}"),
        ])
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(
        !out.status.success(),
        "the merge conflicts: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    let head = git(dir, &["rev-parse", "--git-path", "MERGE_HEAD"]);
    assert!(
        dir.join(head).exists(),
        "the merge left no MERGE_HEAD: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn write(dir: &Path, rel: &str, text: &str) {
    let p = dir.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, text).unwrap();
}

fn commit(dir: &Path, msg: &str) -> String {
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", msg]);
    git(dir, &["rev-parse", "HEAD"])
}

/// A registered checkout `main` on branch main, the base branch release/x checked out in the
/// worktree `base`, and the PR's worktree `wt` on feat, made from release/x, with one commit of
/// its own in `ios/`. `origin/release/x` follows release/x ([`Repos::publish_base`]).
struct Repos {
    _dir: tempfile::TempDir,
    /// Where the logging config's commands write their names (`LOG` in the config).
    log: PathBuf,
    main: PathBuf,
    base: PathBuf,
    wt: PathBuf,
}

impl Repos {
    fn new(config: &str, setting: Option<&str>) -> Repos {
        let dir = tempfile::tempdir().unwrap();
        let main = dir.path().join("main");
        let base = dir.path().join("base");
        let wt = dir.path().join("wt");
        let log = dir.path().join("checks.log");
        std::fs::create_dir_all(&main).unwrap();
        git(&main, &["init", "-q", "-b", "main"]);
        write(
            &main,
            ".conductor/verify.toml",
            &config.replace("LOG", &log.display().to_string()),
        );
        write(&main, "src/x.c", "int x;\n");
        write(&main, "ios/a.swift", "let a = 1\n");
        write(&main, "README.md", "# r\n");
        commit(&main, "base");
        git(&main, &["branch", BASE]);
        if let Some(s) = setting {
            // In the registered checkout's working tree only: never in the PR's.
            write(&main, ".conductor/pipeline.toml", s);
        }
        git(
            &main,
            &["worktree", "add", "-q", base.to_str().unwrap(), BASE],
        );
        git(
            &main,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "feat",
                wt.to_str().unwrap(),
                BASE,
            ],
        );
        let r = Repos {
            _dir: dir,
            log,
            main,
            base,
            wt,
        };
        r.publish_base();
        write(&r.wt, "ios/a.swift", "let a = 2\n");
        commit(&r.wt, "ios change");
        r
    }

    fn publish_base(&self) {
        let tip = git(&self.base, &["rev-parse", "HEAD"]);
        git(
            &self.main,
            &["update-ref", &format!("refs/remotes/origin/{BASE}"), &tip],
        );
    }

    /// A commit on the base branch, published to `origin/release/x`.
    fn base_commit(&self, rel: &str, text: &str) -> String {
        write(&self.base, rel, text);
        let sha = commit(&self.base, &format!("base: {rel}"));
        self.publish_base();
        sha
    }

    /// Merge `origin/release/x` into the PR, cleanly.
    fn merge_base(&self) -> String {
        git(
            &self.wt,
            &["merge", "-q", "--no-edit", &format!("origin/{BASE}")],
        );
        self.head()
    }

    fn head(&self) -> String {
        git(&self.wt, &["rev-parse", "HEAD"])
    }

    fn opts(&self, stage: Option<Stage>, early: bool, device_on_base: bool) -> VerifyOptions {
        VerifyOptions {
            repo: self.wt.clone(),
            config: self.wt.join(".conductor/verify.toml"),
            config_display: ".conductor/verify.toml".to_string(),
            base: BASE.to_string(),
            stage,
            summary: false,
            defer: false,
            early,
            device_on_base,
            before_pr: false,
            compute_places: ComputePlaces::of(2),
            passed_suites: None,
            run_id: None,
        }
    }

    /// A full device run on HEAD, which passes and is remembered: P.
    fn pass_device(&self) -> String {
        let r = match run_verify(&self.opts(Some(Stage::Device), false, false)) {
            VerifyOutcome::Result(r) => *r,
            other => panic!("verify ended {other:?}"),
        };
        assert!(r.passed, "{}", r.context);
        let p = self.head();
        let store = Store::open(&self.wt).unwrap();
        assert_eq!(
            memo::last_pass(&store, Stage::Device).as_deref(),
            Some(p.as_str())
        );
        p
    }

    /// prepare-merge's question, with the PR's proof files.
    fn decide(&self, proof_files: &[&str]) -> Decision {
        let files: Vec<String> = proof_files.iter().map(|f| f.to_string()).collect();
        decide(
            &self.wt,
            &self.wt.join(".conductor/verify.toml"),
            BASE,
            Question::PrepareMerge {
                proof_files: &files,
            },
        )
    }

    /// merge-prepared's question (#4594).
    fn decide_merge_prepared(&self) -> Decision {
        decide(
            &self.wt,
            &self.wt.join(".conductor/verify.toml"),
            BASE,
            Question::MergePrepared,
        )
    }
}

#[test]
fn only_clean_base_merges_since_the_device_pass_leave_the_suites_to_the_base() {
    let r = Repos::new(CONFIG, Some(SETTING));
    let p = r.pass_device();
    // The base brings in a covered change of its own: that is the base branch's run's to test.
    r.base_commit("ios/base.swift", "let b = 1\n");
    r.merge_base();
    r.base_commit("src/y.c", "int y;\n");
    r.merge_base();
    let d = r.decide(&[]);
    assert!(d.on_base, "{}", d.reason);
    assert_eq!(d.passed_on.as_deref(), Some(p.as_str()));
    assert_eq!(d.merges_between_runs, Some(3));
    assert_eq!(d.base_pattern.as_deref(), Some("release/*"));
    assert!(d.note.contains("every 3 merges"), "{}", d.note);
    assert!(d.note.contains(&p[..12]), "{}", d.note);
    assert!(d.note.contains("release/x"), "{}", d.note);
    assert!(d.note.contains("didn't run on this head"), "{}", d.note);
}

#[test]
fn without_the_setting_the_suites_run() {
    let r = Repos::new(CONFIG, None);
    r.pass_device();
    r.base_commit("src/y.c", "int y;\n");
    r.merge_base();
    let d = r.decide(&[]);
    assert!(!d.on_base);
    assert!(
        d.reason.contains("no [queue.branch_suites]"),
        "{}",
        d.reason
    );
    assert!(d.note.is_empty());
}

#[test]
fn a_base_the_setting_doesnt_match_runs_the_suites() {
    let setting = "[queue.branch_suites]\nmerges_between_runs = 3\nbase_branch = \"main\"\n";
    let r = Repos::new(CONFIG, Some(setting));
    r.pass_device();
    r.base_commit("src/y.c", "int y;\n");
    r.merge_base();
    let d = r.decide(&[]);
    assert!(!d.on_base);
    assert!(d.reason.contains("doesn't match"), "{}", d.reason);
    assert_eq!(d.merges_between_runs, Some(3));
}

#[test]
fn the_setting_is_read_from_the_registered_checkout_not_the_prs_tree() {
    let r = Repos::new(CONFIG, None);
    // The PR itself turns the setting on: it doesn't count.
    write(&r.wt, ".conductor/pipeline.toml", SETTING);
    commit(&r.wt, "turn on branch suites");
    r.pass_device();
    r.base_commit("src/y.c", "int y;\n");
    r.merge_base();
    assert_eq!(
        registered_checkout(&r.wt).canonicalize().unwrap(),
        r.main.canonicalize().unwrap()
    );
    let d = r.decide(&[]);
    assert!(!d.on_base);
    assert!(
        d.reason.contains("no [queue.branch_suites]"),
        "{}",
        d.reason
    );
}

#[test]
fn a_review_fix_in_a_covered_path_runs_the_suites() {
    let r = Repos::new(CONFIG, Some(SETTING));
    r.pass_device();
    r.base_commit("src/y.c", "int y;\n");
    r.merge_base();
    write(&r.wt, "ios/a.swift", "let a = 5\n");
    commit(&r.wt, "review fix");
    let d = r.decide(&[]);
    assert!(!d.on_base);
    assert!(d.reason.contains("ios/a.swift"), "{}", d.reason);
    assert!(d.note.is_empty());
}

#[test]
fn a_review_fix_only_in_uncovered_paths_leaves_the_suites_to_the_base() {
    let r = Repos::new(CONFIG, Some(SETTING));
    r.pass_device();
    write(&r.wt, "README.md", "# fixed\n");
    write(&r.wt, "src/x.c", "int x = 1;\n");
    commit(&r.wt, "review fix");
    r.base_commit("src/y.c", "int y;\n");
    r.merge_base();
    let d = r.decide(&[]);
    assert!(d.on_base, "{}", d.reason);
}

#[test]
fn a_conflict_resolved_by_hand_in_a_covered_path_runs_the_suites() {
    let r = Repos::new(CONFIG, Some(SETTING));
    r.pass_device();
    r.base_commit("ios/a.swift", "let a = 3\n");
    merge_conflicts(&r.wt);
    write(&r.wt, "ios/a.swift", "let a = 4\n");
    commit(&r.wt, "merge the base, resolved by hand");
    let d = r.decide(&[]);
    assert!(!d.on_base);
    assert!(d.reason.contains("by hand in ios/a.swift"), "{}", d.reason);
}

#[test]
fn a_conflict_resolved_by_hand_in_an_uncovered_path_leaves_the_suites_to_the_base() {
    let r = Repos::new(CONFIG, Some(SETTING));
    write(&r.wt, "src/x.c", "int x = 2;\n");
    commit(&r.wt, "src change");
    r.pass_device();
    r.base_commit("src/x.c", "int x = 3;\n");
    merge_conflicts(&r.wt);
    write(&r.wt, "src/x.c", "int x = 4;\n");
    commit(&r.wt, "merge the base, resolved by hand");
    let d = r.decide(&[]);
    assert!(d.on_base, "{}", d.reason);
}

#[test]
fn an_early_check_alone_is_no_device_pass() {
    let config = format!("{CONFIG}run_early = \"true\"\n");
    let r = Repos::new(&config, Some(SETTING));
    let out = match run_verify(&r.opts(Some(Stage::Device), true, false)) {
        VerifyOutcome::Result(out) => *out,
        other => panic!("verify ended {other:?}"),
    };
    assert!(out.passed, "{}", out.context);
    r.base_commit("src/y.c", "int y;\n");
    r.merge_base();
    let d = r.decide(&[]);
    assert!(!d.on_base);
    assert!(
        d.reason.contains("early check doesn't count"),
        "{}",
        d.reason
    );
}

#[test]
fn a_proof_test_in_a_covered_file_runs_the_suites() {
    let r = Repos::new(CONFIG, Some(SETTING));
    r.pass_device();
    r.base_commit("src/y.c", "int y;\n");
    r.merge_base();
    let d = r.decide(&["ios/aTests.swift"]);
    assert!(!d.on_base);
    assert!(d.reason.contains("ios/aTests.swift"), "{}", d.reason);
    // A proof test the device stage doesn't cover changes nothing.
    assert!(r.decide(&["src/x_test.c"]).on_base);
}

#[test]
fn a_pass_off_the_first_parent_line_runs_the_suites() {
    let r = Repos::new(CONFIG, Some(SETTING));
    // A device pass on a side branch, merged in: P is a second parent.
    git(&r.wt, &["checkout", "-q", "-b", "side"]);
    write(&r.wt, "src/z.c", "int z;\n");
    commit(&r.wt, "side");
    r.pass_device();
    git(&r.wt, &["checkout", "-q", "feat"]);
    git(&r.wt, &["merge", "-q", "--no-ff", "--no-edit", "side"]);
    let d = r.decide(&[]);
    assert!(!d.on_base);
    assert!(d.reason.contains("first-parent line"), "{}", d.reason);
}

#[test]
fn a_tree_with_changes_or_a_pass_on_this_head_runs_the_suites() {
    let r = Repos::new(CONFIG, Some(SETTING));
    r.pass_device();
    let d = r.decide(&[]);
    assert!(!d.on_base);
    assert!(d.reason.contains("passed on this head"), "{}", d.reason);
    r.base_commit("src/y.c", "int y;\n");
    r.merge_base();
    write(&r.wt, "ios/a.swift", "let a = 9\n");
    let d = r.decide(&[]);
    assert!(!d.on_base);
    assert!(d.reason.contains("worktree has changes"), "{}", d.reason);
}

#[test]
fn the_note_names_the_base_n_and_the_commit() {
    let sha = "0123456789abcdef0123";
    let n = note("release/1.2", Cadence::EveryMerges(4), sha);
    assert!(n.contains("release/1.2 every 4 merges"), "{n}");
    assert!(n.contains("0123456789ab"), "{n}");
    assert!(!n.contains("0123456789abc"), "{n}");
    assert!(note("release/1.2", Cadence::EveryMerges(1), sha).contains("after every merge"));
}

// --- #4594: merge-prepared's question, `[commands] device_paths`, runs only at the release ----

#[test]
fn merge_prepared_leaves_out_the_proof_rule() {
    let r = Repos::new(CONFIG, Some(SETTING));
    let p = r.pass_device();
    r.base_commit("src/y.c", "int y;\n");
    r.merge_base();
    // ios/ is the device stage's: prepare-merge has this proof test pass on the PR's changes.
    let prepare = r.decide(&["ios/CardTests.swift"]);
    assert!(!prepare.on_base);
    assert!(
        prepare.reason.contains("proof test in ios/CardTests.swift"),
        "{}",
        prepare.reason
    );
    // merge-prepared's proof tests were checked at the prepared head.
    let merge = r.decide_merge_prepared();
    assert!(merge.on_base, "{}", merge.reason);
    assert_eq!(merge.passed_on.as_deref(), Some(p.as_str()));
    assert!(
        merge.note.contains("didn't run on this head"),
        "{}",
        merge.note
    );
}

#[test]
fn merge_prepared_keeps_the_other_rules() {
    let r = Repos::new(CONFIG, Some(SETTING));
    r.pass_device();
    r.base_commit("src/y.c", "int y;\n");
    r.merge_base();
    write(&r.wt, "ios/a.swift", "let a = 5\n");
    commit(&r.wt, "review fix");
    let d = r.decide_merge_prepared();
    assert!(!d.on_base);
    assert!(d.reason.contains("ios/a.swift"), "{}", d.reason);
}

#[test]
fn with_device_paths_only_a_proof_test_inside_them_runs_the_suites() {
    let r = Repos::new(DEVICE_PATHS, Some(SETTING));
    r.pass_device();
    r.base_commit("src/y.c", "int y;\n");
    r.merge_base();
    // Code the `test` commands run, outside the device paths.
    let d = r.decide(&["src/FooTests.swift"]);
    assert!(d.on_base, "{}", d.reason);
    let d = r.decide(&["ios/MacTests/FooTests.swift"]);
    assert!(d.on_base, "{}", d.reason);
    // Inside them: it has to pass on the PR's own changes.
    let d = r.decide(&["ios/App/CardTests.swift"]);
    assert!(!d.on_base);
    assert!(
        d.reason.contains("proof test in ios/App/CardTests.swift"),
        "{}",
        d.reason
    );
}

#[test]
fn with_device_paths_a_commit_outside_them_leaves_the_suites_to_the_base() {
    let r = Repos::new(DEVICE_PATHS, Some(SETTING));
    r.pass_device();
    write(&r.wt, "src/y.swift", "let y = 1\n");
    commit(&r.wt, "review fix outside the device paths");
    let d = r.decide(&[]);
    assert!(d.on_base, "{}", d.reason);
    // A commit inside them runs the suites.
    write(&r.wt, "ios/App/Card.swift", "let c = 1\n");
    commit(&r.wt, "review fix inside the device paths");
    let d = r.decide(&[]);
    assert!(!d.on_base);
    assert!(d.reason.contains("ios/App/Card.swift"), "{}", d.reason);
}

#[test]
fn without_device_paths_a_code_commit_runs_the_suites_as_before() {
    let r = Repos::new(DEVICE_ALL_CODE, Some(SETTING));
    r.pass_device();
    write(&r.wt, "src/y.swift", "let y = 1\n");
    commit(&r.wt, "review fix");
    let d = r.decide(&[]);
    assert!(!d.on_base);
    assert!(d.reason.contains("src/y.swift"), "{}", d.reason);
}

#[test]
fn a_changed_device_paths_setting_ends_the_older_device_pass() {
    let r = Repos::new(DEVICE_PATHS, Some(SETTING));
    let p = r.pass_device();
    r.base_commit("src/y.c", "int y;\n");
    r.merge_base();
    assert!(r.decide(&[]).on_base, "the same setting: the pass counts");
    // The same verify.toml with other globs, read from outside the PR's tree so it stays clean.
    let changed = r.log.with_file_name("changed-verify.toml");
    std::fs::write(
        &changed,
        DEVICE_PATHS.replace("[\"ios/App/**\"]", "[\"ios/**\"]"),
    )
    .unwrap();
    let d = decide(
        &r.wt,
        &changed,
        BASE,
        Question::PrepareMerge { proof_files: &[] },
    );
    assert!(!d.on_base);
    assert!(
        d.reason.contains("[commands] device_paths changed"),
        "{}",
        d.reason
    );
    assert!(d.reason.contains(&p[..12]), "{}", d.reason);
    assert!(d.note.is_empty());
    // Leaving the setting out changes it too.
    std::fs::write(&changed, DEVICE_ALL_CODE).unwrap();
    let d = decide(&r.wt, &changed, BASE, Question::MergePrepared);
    assert!(!d.on_base);
    assert!(d.reason.contains("device_paths changed"), "{}", d.reason);
}

#[test]
fn at_the_release_the_suites_may_still_be_left_to_the_base() {
    let r = Repos::new(CONFIG, Some(AT_RELEASE));
    let p = r.pass_device();
    r.base_commit("ios/base.swift", "let b = 1\n");
    r.merge_base();
    let d = r.decide_merge_prepared();
    assert!(d.on_base, "{}", d.reason);
    assert!(d.runs_only_at_release);
    assert_eq!(d.merges_between_runs, None);
    assert_eq!(d.base_pattern.as_deref(), Some("release/*"));
    assert!(
        d.note.contains("release/x at the repo's release"),
        "{}",
        d.note
    );
    assert!(d.note.contains(&p[..12]), "{}", d.note);
    assert!(r.decide(&[]).on_base, "prepare-merge's answer too");
}

#[test]
fn the_note_at_the_release_names_the_release_and_no_number_of_merges() {
    let sha = "0123456789abcdef0123";
    let n = note("release/1.2", Cadence::AtRelease, sha);
    assert!(n.contains("release/1.2 at the repo's release"), "{n}");
    assert!(
        n.contains("([queue.branch_suites] runs_only_at_release)"),
        "{n}"
    );
    assert!(!n.contains("every"), "{n}");
    assert!(!n.contains("merge"), "{n}");
    assert!(n.contains("0123456789ab"), "{n}");
    // No number but the base's and the commit's.
    let rest = n.replace("release/1.2", "").replace("0123456789ab", "");
    assert!(!rest.chars().any(|c| c.is_ascii_digit()), "{n}");
}

// --- `pipeline verify --device-on-base` --------------------------------------------------------

/// Every stage's commands write their names to `LOG`; the device stage is the `ios/` suite.
const LOGGING: &str = r#"[commands]
build = "echo build >> LOG"
lint = ["echo lint >> LOG"]
test = ["echo test >> LOG"]

[[test_when]]
paths = ["ios/"]
run = "echo device >> LOG"
stage = "device"
"#;

impl Repos {
    fn ran(&self) -> Vec<String> {
        std::fs::read_to_string(&self.log)
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    fn forget_log(&self) {
        let _ = std::fs::remove_file(&self.log);
    }

    /// Every stage, with `--device-on-base`.
    fn verify_on_base(&self) -> VerifyResult {
        match run_verify(&self.opts(None, false, true)) {
            VerifyOutcome::Result(r) => *r,
            other => panic!("verify ended {other:?}"),
        }
    }
}

fn device_status(r: &VerifyResult) -> &StageStatus {
    r.stages
        .iter()
        .find(|s| s.stage == Stage::Device)
        .expect("a device stage")
}

#[test]
fn verify_on_base_runs_build_lint_and_test_but_not_the_device_suites_and_keeps_no_device_record() {
    let r = Repos::new(LOGGING, Some(SETTING));
    let p = r.pass_device();
    // A covered change from the base: without the flag the device stage would run again.
    r.base_commit("ios/base.swift", "let b = 1\n");
    let head = r.merge_base();
    r.forget_log();
    let out = r.verify_on_base();
    assert!(out.passed, "{}", out.context);
    let ran = r.ran();
    for cmd in ["build", "lint", "test"] {
        assert!(ran.contains(&cmd.to_string()), "{cmd} didn't run: {ran:?}");
    }
    assert!(!ran.contains(&"device".to_string()), "{ran:?}");
    let device = device_status(&out);
    assert_eq!(device.status, "on_base");
    assert_eq!(device.passed_on.as_deref(), Some(p.as_str()));
    let note = device.note.clone().unwrap_or_default();
    assert!(
        note.contains("every 3 merges") && note.contains(&p[..12]),
        "{note}"
    );
    assert!(out.context.contains(ON_BASE_LINE), "{}", out.context);
    let store = Store::open(&r.wt).unwrap();
    assert!(
        store.read(&head, Stage::Device).is_none(),
        "no device record"
    );
    assert!(
        store.read(&head, Stage::Build).is_some(),
        "the build stage is kept"
    );
    // The last device pass is still P's: on_base is no pass of the stage.
    assert_eq!(
        memo::last_pass(&store, Stage::Device).as_deref(),
        Some(p.as_str())
    );
    let v = serde_json::to_value(&out).unwrap();
    let source = ScriptSource {
        shown: ".conductor/scripts/verify".to_string(),
        layer: "base".to_string(),
        path: None,
    };
    assert_eq!(check_result(&v, &source, "verify", None), Ok(()));
}

#[test]
fn verify_on_base_runs_the_device_suites_when_a_review_fix_touches_a_covered_path() {
    let r = Repos::new(LOGGING, Some(SETTING));
    r.pass_device();
    r.base_commit("ios/base.swift", "let b = 1\n");
    r.merge_base();
    write(&r.wt, "ios/a.swift", "let a = 7\n");
    commit(&r.wt, "review fix");
    r.forget_log();
    let out = r.verify_on_base();
    assert!(out.passed, "{}", out.context);
    assert!(r.ran().contains(&"device".to_string()), "{:?}", r.ran());
    assert_eq!(device_status(&out).status, "pass");
}

#[test]
fn verify_on_base_without_the_setting_runs_the_same_commands_as_without_the_flag() {
    let r = Repos::new(LOGGING, None);
    r.pass_device();
    r.base_commit("ios/base.swift", "let b = 1\n");
    r.merge_base();
    r.forget_log();
    let out = r.verify_on_base();
    assert!(out.passed, "{}", out.context);
    let mut with_flag = r.ran();
    with_flag.sort();
    assert_eq!(with_flag, ["build", "device", "lint", "test"]);
    assert_eq!(device_status(&out).status, "pass");
}
