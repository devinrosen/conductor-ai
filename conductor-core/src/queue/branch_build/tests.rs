use super::*;

fn paths(list: &[&str]) -> Vec<String> {
    list.iter().map(|p| p.to_string()).collect()
}

#[test]
fn a_change_of_only_pipeline_docs_github_or_markdown_files_keeps_the_build() {
    assert!(keeps_build(&paths(&[
        ".conductor/scripts/x.sh",
        "docs/queue.md",
        "docs/api/routes.json",
        ".github/workflows/ci.yml",
        "README.md",
        "conductor-core/NOTES.md",
    ])));
    assert!(keeps_build(&[]));
    assert!(!keeps_build(&paths(&[
        "docs/a.md",
        "conductor-core/src/lib.rs"
    ])));
    assert!(!keeps_build(&paths(&["Cargo.lock"])));
    assert!(!keeps_build(&paths(&["pipeline/base.toml"])));
    // A folder only named like one.
    assert!(!keeps_build(&paths(&["src/docs/x.rs", "x.github/y"])));
}

#[test]
fn the_spec_is_read_from_a_cargo_run_conductor_key_only() {
    let spec = spec_of_verify_toml("conductor = \"cargo run -q --bin conductor --\"\n").unwrap();
    assert_eq!(spec.bin, "conductor");
    assert_eq!(
        spec.cargo_args(),
        [
            "build",
            "--bin",
            "conductor",
            "--message-format=json-render-diagnostics"
        ]
    );
    let spec = spec_of_verify_toml(
        "conductor = \"cargo run --release -p conductor-cli --bin conductor\"\n",
    )
    .unwrap();
    assert_eq!(
        spec.args,
        ["--release", "-p", "conductor-cli", "--bin", "conductor"]
    );
    // No key, the installed conductor, another command, or no --bin: no build.
    assert_eq!(spec_of_verify_toml("crates = [\"a\"]\n"), None);
    assert_eq!(spec_of_verify_toml("conductor = \"conductor\"\n"), None);
    assert_eq!(
        spec_of_verify_toml("conductor = \"./bin/conductor\"\n"),
        None
    );
    assert_eq!(
        spec_of_verify_toml("conductor = \"cargo run -q --\"\n"),
        None
    );
    assert_eq!(spec_of_verify_toml("not toml ["), None);
}

#[test]
fn the_texts_are_the_tickets() {
    assert_eq!(
        building_reason("release/0.53.3"),
        "building conductor from release/0.53.3"
    );
    assert_eq!(
        failed_reason("release/0.53.3", "conductor-ai#123"),
        "the build of release/0.53.3 failed; waiting for conductor-ai#123's retry"
    );
    let failure = BuildFailure {
        first_error: "error[E0425]: cannot find value `x`".into(),
        log: Some(PathBuf::from(
            "/h/branch-builds/conductor-ai/1a2b3c4d5e/build.log",
        )),
    };
    assert_eq!(
        park_reason("release/0.53.3", "1a2b3c4d5e6f", &failure),
        "branch build of release/0.53.3 at 1a2b3c4 failed: error[E0425]: cannot find value `x` \
         (log: /h/branch-builds/conductor-ai/1a2b3c4d5e/build.log)"
    );
    let no_log = BuildFailure {
        log: None,
        ..failure
    };
    assert_eq!(
        park_reason("release/0.53.3", "1a2b3c4d5e6f", &no_log),
        "branch build of release/0.53.3 at 1a2b3c4 failed: error[E0425]: cannot find value `x`"
    );
}

#[test]
fn a_failure_whose_log_cannot_be_written_names_the_error_and_no_log() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("b");
    let log = dir.join(LOG_FILE);
    let ok = record_failure(&dir, "release/1", &log, "error: boom\n");
    assert_eq!(ok.first_error, "error: boom");
    assert_eq!(ok.log, Some(log.clone()));
    assert_eq!(std::fs::read_to_string(&log).unwrap(), "error: boom\n\n");

    // A file where the directory should be: nothing can be written.
    let blocked = tmp.path().join("blocked");
    std::fs::write(&blocked, "").unwrap();
    let failure = record_failure(
        &blocked,
        "release/1",
        &blocked.join(LOG_FILE),
        "error: boom",
    );
    assert_eq!(failure.log, None);
    assert!(
        failure
            .first_error
            .starts_with("error: boom (log not written: "),
        "{}",
        failure.first_error
    );
}

#[test]
fn the_first_error_line_is_the_first_error_else_the_last_line() {
    let log = "   Compiling a v0.1.0\nwarning: unused\nerror[E0308]: mismatched types\n  --> src/a.rs:1:1\nerror: could not compile `a`\n";
    assert_eq!(first_error_line(log), "error[E0308]: mismatched types");
    assert_eq!(
        first_error_line("a\nkilled by signal 9\n\n"),
        "killed by signal 9"
    );
    assert_eq!(first_error_line(""), "the build failed without any output");
}

#[test]
fn the_binary_is_the_artifact_cargo_names() {
    let out = r#"{"reason":"compiler-artifact","target":{"name":"conductor_core","kind":["lib"]},"executable":null}
{"reason":"compiler-artifact","target":{"name":"conductor","kind":["bin"]},"executable":"/w/target/debug/conductor"}
{"reason":"build-finished","success":true}"#;
    assert_eq!(
        executable_of(out, "conductor"),
        Some(PathBuf::from("/w/target/debug/conductor"))
    );
    assert_eq!(executable_of(out, "other"), None);
}

fn put_build(root: &Path, sha: &str, base: &str) -> PathBuf {
    let dir = build_dir(root, "alpha", sha);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(BRANCH_FILE), format!("{base}\n")).unwrap();
    std::fs::write(dir.join(BINARY), "bin").unwrap();
    dir.join(BINARY)
}

#[test]
fn the_newest_build_of_a_branch_is_found_and_the_others_are_pruned() {
    let root = tempfile::tempdir().unwrap();
    let old = put_build(root.path(), "aaa", "release/1.0");
    std::thread::sleep(Duration::from_millis(20));
    let new = put_build(root.path(), "bbb", "release/1.0");
    let other = put_build(root.path(), "ccc", "main");
    assert_eq!(
        find_build(root.path(), "alpha", "release/1.0"),
        Some(("bbb".to_string(), new.clone()))
    );
    assert_eq!(find_build(root.path(), "alpha", "release/2.0"), None);
    assert_eq!(find_build(root.path(), "beta", "release/1.0"), None);

    // A build a running item started with stays.
    let keep: HashSet<PathBuf> = [new.clone(), old.clone()].into_iter().collect();
    prune(root.path(), "alpha", "release/1.0", &keep);
    assert!(old.exists() && new.exists());
    let keep: HashSet<PathBuf> = [new.clone()].into_iter().collect();
    prune(root.path(), "alpha", "release/1.0", &keep);
    assert!(!old.exists() && new.exists() && other.exists());
    // The branch is gone: none of its builds is kept.
    prune(root.path(), "alpha", "release/1.0", &HashSet::new());
    assert!(!new.exists() && other.exists());
}

#[test]
fn the_build_worktree_has_a_prefix_that_keeps_its_name() {
    assert_eq!(
        worktree_name("release/0.53.3"),
        "chore-build-conductor-release-0.53.3"
    );
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        .args([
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

fn repo_at(path: &Path) -> Repo {
    Repo {
        id: "r1".into(),
        slug: "alpha".into(),
        local_path: path.display().to_string(),
        remote_url: String::new(),
        default_branch: "main".into(),
        workspace_dir: String::new(),
        created_at: String::new(),
        model: None,
        allow_agent_issue_creation: false,
        runtime_overrides: None,
    }
}

/// The key is read from `origin/<base>`, never from the PR: a PR branch that changes it, pushed
/// and checked out in the repo's checkout, changes neither what is built nor the commit.
#[test]
fn a_pr_that_changes_the_conductor_key_changes_neither_the_build_nor_its_commit() {
    let dir = tempfile::tempdir().unwrap();
    let origin = dir.path().join("origin.git");
    let work = dir.path().join("work");
    std::fs::create_dir_all(&origin).unwrap();
    git(&origin, &["init", "-q", "--bare", "-b", "main"]);
    git(
        dir.path(),
        &["clone", "-q", origin.to_str().unwrap(), "work"],
    );
    std::fs::create_dir_all(work.join(".conductor")).unwrap();
    std::fs::write(
        work.join(VERIFY_TOML),
        "conductor = \"cargo run -q --bin conductor --\"\n",
    )
    .unwrap();
    git(&work, &["add", "-A"]);
    git(&work, &["commit", "-q", "-m", "base"]);
    git(&work, &["push", "-q", "origin", "main"]);
    let base_sha = git(&work, &["rev-parse", "HEAD"]);
    // The PR: another binary, with other flags.
    git(&work, &["checkout", "-q", "-b", "feat"]);
    std::fs::write(
        work.join(VERIFY_TOML),
        "conductor = \"cargo run --release --bin evil --\"\n",
    )
    .unwrap();
    git(&work, &["commit", "-q", "-am", "pr"]);
    git(&work, &["push", "-q", "origin", "feat"]);

    let head = read_head(&repo_at(&work), "main").unwrap().unwrap();
    assert_eq!(head.sha, base_sha);
    let spec = head.spec.unwrap();
    assert_eq!(spec.bin, "conductor");
    assert_eq!(spec.args, ["--bin", "conductor"]);
    // The PR's branch, read as a base, is the PR's own: only a base is ever read.
    assert_eq!(
        read_head(&repo_at(&work), "feat")
            .unwrap()
            .unwrap()
            .spec
            .unwrap()
            .bin,
        "evil"
    );
    assert_eq!(read_head(&repo_at(&work), "gone").unwrap(), None);
}

#[test]
fn the_files_between_two_commits_are_listed() {
    let dir = tempfile::tempdir().unwrap();
    git(dir.path(), &["init", "-q", "-b", "main"]);
    std::fs::write(dir.path().join("a.rs"), "a").unwrap();
    git(dir.path(), &["add", "-A"]);
    git(dir.path(), &["commit", "-q", "-m", "a"]);
    let from = git(dir.path(), &["rev-parse", "HEAD"]);
    std::fs::create_dir_all(dir.path().join("docs")).unwrap();
    std::fs::write(dir.path().join("docs/b.md"), "b").unwrap();
    git(dir.path(), &["add", "-A"]);
    git(dir.path(), &["commit", "-q", "-m", "b"]);
    let to = git(dir.path(), &["rev-parse", "HEAD"]);
    assert_eq!(
        changed_files(&repo_at(dir.path()), &from, &to).unwrap(),
        ["docs/b.md"]
    );
}
