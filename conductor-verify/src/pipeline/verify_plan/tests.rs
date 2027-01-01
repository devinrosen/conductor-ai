//! The decisions test-verify.sh and test-smoke-workflows.sh covered with scratch git repos
//! before #3706, over plain path lists.

use super::*;
use crate::pipeline::verify_config::{CommandSettings, KeyList, PathTests, TestWhen};

fn paths(list: &[&str]) -> Vec<String> {
    list.iter().map(|s| s.to_string()).collect()
}

fn crates() -> Vec<CrateDir> {
    vec![
        CrateDir::new("conductor-core", "conductor-core"),
        CrateDir::new("conductor-cli", "conductor-cli"),
        CrateDir::new("conductor-server", "conductor-server"),
    ]
}

fn cfg() -> VerifyConfig {
    VerifyConfig {
        config_file: ".conductor/verify.toml".to_string(),
        ..VerifyConfig::default()
    }
}

fn cfg_templates(dir: &str) -> VerifyConfig {
    VerifyConfig {
        templates: dir.to_string(),
        ..cfg()
    }
}

fn cmd_cfg() -> VerifyConfig {
    VerifyConfig {
        commands: Some(CommandSettings {
            build: "make".to_string(),
            test: vec!["make test".to_string()],
            ..CommandSettings::default()
        }),
        ..cfg()
    }
}

fn wf_file(stem: &str, name: &str, callees: &[&str]) -> WorkflowFile {
    WorkflowFile {
        stem: stem.to_string(),
        name: name.to_string(),
        callees: paths(callees),
    }
}

/// child (called by parent), parent (called by grand), grand, child-x (called by other),
/// other.
fn index() -> WorkflowIndex {
    WorkflowIndex {
        files: vec![
            wf_file("child", "child", &[]),
            wf_file("child-x", "child-x", &[]),
            wf_file("grand", "grand", &["parent"]),
            wf_file("other", "other", &["child-x"]),
            wf_file("parent", "parent", &["child"]),
        ],
    }
}

fn plan(changed: &[&str], cfg: &VerifyConfig) -> VerifyPlan {
    decide(Some(&paths(changed)), cfg, &crates(), &index())
}

/// `name reason` lines, as `SMOKE_DETECT_ONLY` prints them.
fn lines(targets: &[SmokeTarget]) -> Vec<String> {
    targets
        .iter()
        .map(|t| format!("{} {}", t.workflow, t.reason))
        .collect()
}

// --- decide ------------------------------------------------------------------------------

#[test]
fn empty_diff_skips_every_check() {
    let p = plan(&[], &cfg());
    assert_eq!(p.skip.as_deref(), Some(SKIP_CARGO));
    assert!(!p.build && !p.validate && !p.smoke && !p.script_tests);
    assert!(p.crates.is_empty());
    assert!(!p.unknown_diff);
    // Blank lines are not paths.
    assert_eq!(plan(&["", ""], &cfg()).skip.as_deref(), Some(SKIP_CARGO));
    // Command mode has its own message.
    assert_eq!(plan(&[], &cmd_cfg()).skip.as_deref(), Some(SKIP_COMMANDS));
}

#[test]
fn untracked_files_count_like_changed_ones() {
    // decide sees the diff and the untracked files as one list.
    let p = plan(&["README.md", "conductor-cli/src/new_file.rs"], &cfg());
    assert_eq!(p.skip, None);
    assert_eq!(p.crates, paths(&["conductor-cli"]));
    assert_eq!(
        p.changed,
        paths(&["README.md", "conductor-cli/src/new_file.rs"])
    );
}

#[test]
fn changed_paths_lists_the_diff_and_untracked_files() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(root)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
    };
    git(&["init", "-q", "-b", "main"]);
    git(&["config", "user.email", "t@example.com"]);
    git(&["config", "user.name", "t"]);
    std::fs::write(root.join("a.txt"), "a").unwrap();
    git(&["add", "a.txt"]);
    git(&["commit", "-q", "-m", "init"]);
    git(&["checkout", "-q", "-b", "feature"]);
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(root.join("src/lib.rs"), "x").unwrap();
    git(&["add", "src/lib.rs"]);
    git(&["commit", "-q", "-m", "lib"]);
    std::fs::write(root.join("new.md"), "u").unwrap();

    let (mb, changed) = changed_paths(root, "main").unwrap();
    assert_eq!(mb.len(), 40, "{mb}");
    assert_eq!(changed, paths(&["src/lib.rs", "new.md"]));

    // A base that doesn't exist: the warning verify printed, and the caller plans everything.
    let e = changed_paths(root, "no-such-branch").unwrap_err();
    assert!(
        e.starts_with("could not find the merge base with no-such-branch: "),
        "{e}"
    );
    assert!(e.ends_with("; checking every crate"), "{e}");
    // Both merge-base attempts are reported, with the repo path.
    assert!(e.contains("origin/no-such-branch"), "{e}");
    assert!(e.contains(&root.display().to_string()), "{e}");
}

#[test]
fn markdown_only_skips_in_both_modes() {
    assert_eq!(
        plan(&["README.md", "docs/x.md"], &cfg()).skip.as_deref(),
        Some(SKIP_CARGO)
    );
    assert_eq!(
        plan(&["README.md", "docs/x.md"], &cmd_cfg())
            .skip
            .as_deref(),
        Some(SKIP_COMMANDS)
    );
    // Frontend files are not Rust either.
    assert_eq!(
        plan(&["conductor-server/frontend/src/App.tsx"], &cfg())
            .skip
            .as_deref(),
        Some(SKIP_CARGO)
    );
}

#[test]
fn conductor_only_validates_and_builds_without_crates() {
    let p = plan(&[".conductor/prompts/x.md"], &cfg());
    assert_eq!(p.skip, None);
    assert!(p.build && p.validate);
    assert!(!p.script_tests && !p.smoke);
    assert!(p.crates.is_empty());

    // verify.toml and pipeline.toml are pipeline files too (#3578).
    assert!(plan(&[".conductor/verify.toml"], &cfg()).validate);
    assert!(plan(&[".conductor/pipeline.toml"], &cfg()).validate);

    // The script tests: .conductor/scripts/ and .conductor/tests/ only.
    assert!(plan(&[".conductor/scripts/verify.sh"], &cfg()).script_tests);
    assert!(plan(&[".conductor/tests/test-x.sh"], &cfg()).script_tests);
    assert!(!plan(&[".conductor/agents/x.md"], &cfg()).script_tests);
    assert!(!plan(&["x/.conductor/scripts/y.sh"], &cfg()).script_tests);
}

#[test]
fn a_changed_workflow_smokes_it_and_its_callers() {
    let p = plan(&[".conductor/workflows/child.wf"], &cfg());
    assert!(p.validate && p.smoke);
    assert_eq!(
        lines(&p.smokes),
        [
            "child changed",
            "parent calls child",
            "grand calls parent, which calls child"
        ]
    );
    assert!(p.smoke_skips.is_empty());
}

#[test]
fn a_changed_template_smokes_its_workflow_and_callers() {
    let templates_cfg = cfg_templates("conductor-core/templates");
    let p = plan(&["conductor-core/templates/child.wft"], &templates_cfg);
    assert!(p.validate && p.smoke);
    assert_eq!(
        lines(&p.smokes),
        [
            "child changed",
            "parent calls child",
            "grand calls parent, which calls child"
        ]
    );
    // A template with no workflow of its name is skipped by name.
    let p = plan(&["conductor-core/templates/orphan.wft"], &templates_cfg);
    assert!(p.smoke && p.smokes.is_empty());
    assert_eq!(
        p.smoke_skips,
        [SmokeSkip {
            workflow: "template orphan".to_string(),
            detail:
                "template orphan has no workflow in this repo (covered by validate --templates)"
                    .to_string(),
        }]
    );
    // Without a templates directory a .wft is no pipeline file.
    let p = plan(&["conductor-core/templates/child.wft"], &cfg());
    assert_eq!(p.skip.as_deref(), Some(SKIP_CARGO));
}

#[test]
fn nested_and_deleted_workflows_do_not_smoke() {
    let p = plan(
        &[
            ".conductor/workflows/sub/child.wf",
            ".conductor/workflows/child.wf.bak",
        ],
        &cfg(),
    );
    assert!(p.validate);
    assert!(!p.smoke);
    // A deleted workflow (not in the index) triggers the smokes but has no target.
    let p = plan(&[".conductor/workflows/gone.wf"], &cfg());
    assert!(p.smoke);
    assert!(p.smokes.is_empty());
    // A nested template does not trigger either.
    let p = plan(&["tpl/sub/child.wft"], &cfg_templates("tpl"));
    assert!(p.validate && !p.smoke);
}

#[test]
fn a_templates_directory_with_regex_metacharacters_matches_literally() {
    let dir = "a+b.(x)[1]";
    let cfg = cfg_templates(dir);
    let p = plan(&["a+b.(x)[1]/child.wft"], &cfg);
    assert!(p.validate && p.smoke);
    assert_eq!(lines(&p.smokes)[0], "child changed");
    // What the unescaped regex would have matched.
    for other in [
        "aab.(x)[1]/child.wft",
        "abb.x1/child.wft",
        "a+bX(x)[1]/child.wft",
    ] {
        let p = plan(&[other], &cfg);
        assert_eq!(p.skip.as_deref(), Some(SKIP_CARGO), "{other}");
    }
    // A sibling whose name starts with the directory's.
    assert_eq!(
        plan(&["a+b.(x)[1]x/child.wft"], &cfg).skip.as_deref(),
        Some(SKIP_CARGO)
    );
}

#[test]
fn path_crates_select_their_crates() {
    let cfg = VerifyConfig {
        path_crates: vec![
            KeyList {
                key: ".conductor".to_string(),
                values: paths(&["conductor-cli"]),
            },
            KeyList {
                key: "pipeline/base.toml".to_string(),
                values: paths(&["conductor-core"]),
            },
        ],
        ..cfg()
    };
    // A prefix key.
    let p = plan(&[".conductor/scripts/x.sh"], &cfg);
    assert_eq!(p.crates, paths(&["conductor-cli"]));
    // An exact key, on a path no other rule picks up.
    let p = plan(&["pipeline/base.toml"], &cfg);
    assert_eq!(p.skip, None);
    assert_eq!(p.crates, paths(&["conductor-core"]));
    // Not a prefix of `.conductorx/` or `pipeline/base.toml.bak`.
    assert_eq!(
        plan(&["pipeline/base.toml.bak", ".conductorx/a"], &cfg)
            .skip
            .as_deref(),
        Some(SKIP_CARGO)
    );
    // Combined with a Rust change: config order, each once.
    let p = plan(
        &["pipeline/base.toml", "conductor-server/src/main.rs"],
        &cfg,
    );
    assert_eq!(p.crates, paths(&["conductor-core", "conductor-server"]));
}

// --- [path_tests] (#4204) -----------------------------------------------------------------

fn pt(key: &str, filters: &[(&str, &str)]) -> PathTests {
    PathTests {
        key: key.to_string(),
        filters: filters
            .iter()
            .map(|(c, f)| (c.to_string(), f.to_string()))
            .collect(),
    }
}

/// `.conductor` and `pipeline` mapped to filters for core and cli; `docs` to the whole server
/// suite.
fn pt_cfg() -> VerifyConfig {
    VerifyConfig {
        path_tests: vec![
            pt(
                ".conductor",
                &[
                    ("conductor-core", "test(replaceable_verify)"),
                    ("conductor-cli", "binary(cli_tests)"),
                ],
            ),
            pt("pipeline", &[("conductor-cli", "binary(base_tests)")]),
        ],
        path_crates: vec![KeyList {
            key: "docs".to_string(),
            values: paths(&["conductor-server"]),
        }],
        ..cfg()
    }
}

fn filters(p: &VerifyPlan) -> Vec<(String, String)> {
    p.filters
        .iter()
        .map(|f| (f.krate.clone(), f.filter.clone()))
        .collect()
}

#[test]
fn path_tests_a_pipeline_only_change_runs_filtered_crates_without_clippy() {
    let p = plan(&[".conductor/scripts/x.sh", "README.md"], &pt_cfg());
    assert_eq!(p.skip, None);
    assert!(p.build);
    assert_eq!(p.crates, paths(&["conductor-core", "conductor-cli"]));
    assert_eq!(
        filters(&p),
        vec![
            (
                "conductor-core".to_string(),
                "test(replaceable_verify)".to_string()
            ),
            ("conductor-cli".to_string(), "binary(cli_tests)".to_string()),
        ]
    );
    assert_eq!(p.filter_for("conductor-cli"), Some("binary(cli_tests)"));
    assert!(p.clippy_crates().is_empty());
}

#[test]
fn path_tests_alone_keep_the_plan_from_skipping() {
    // `pipeline/` is not a pipeline file for validate, so only the [path_tests] hit runs it.
    let p = plan(&["pipeline/README.md"], &pt_cfg());
    assert_eq!(p.skip, None);
    assert!(!p.validate);
    assert_eq!(p.crates, paths(&["conductor-cli"]));
    assert_eq!(p.filter_for("conductor-cli"), Some("binary(base_tests)"));
    // Not a prefix of `pipelinex/`.
    assert_eq!(
        plan(&["pipelinex/a.md"], &pt_cfg()).skip.as_deref(),
        Some(SKIP_CARGO)
    );
}

#[test]
fn path_tests_a_rust_file_in_the_crate_runs_its_whole_suite_and_clippy() {
    let p = plan(
        &[".conductor/scripts/x.sh", "conductor-core/src/lib.rs"],
        &pt_cfg(),
    );
    assert_eq!(p.crates, paths(&["conductor-core", "conductor-cli"]));
    assert_eq!(p.filter_for("conductor-core"), None);
    assert_eq!(p.filter_for("conductor-cli"), Some("binary(cli_tests)"));
    assert_eq!(p.clippy_crates(), paths(&["conductor-core"]));
}

#[test]
fn path_tests_a_path_crates_match_runs_the_whole_suite() {
    let mut c = pt_cfg();
    c.path_tests
        .push(pt("docs/api", &[("conductor-server", "test(api)")]));
    let p = plan(&["docs/api/x.md"], &c);
    assert_eq!(p.crates, paths(&["conductor-server"]));
    assert!(p.filters.is_empty());
    assert_eq!(p.clippy_crates(), paths(&["conductor-server"]));
}

#[test]
fn path_tests_cargo_files_run_every_crate_whole() {
    let p = plan(&[".conductor/scripts/x.sh", "Cargo.lock"], &pt_cfg());
    assert_eq!(
        p.crates,
        paths(&["conductor-core", "conductor-cli", "conductor-server"])
    );
    assert!(p.filters.is_empty());
}

#[test]
fn path_tests_two_keys_join_their_filters() {
    let p = plan(
        &[".conductor/a.sh", "pipeline/base.toml", ".conductor/b.sh"],
        &pt_cfg(),
    );
    assert_eq!(
        p.filter_for("conductor-cli"),
        Some("(binary(cli_tests)) | (binary(base_tests))")
    );
    // The same filter from two keys is used once.
    let mut c = pt_cfg();
    c.path_tests[1].filters[0].1 = "binary(cli_tests)".to_string();
    let p = plan(&[".conductor/a.sh", "pipeline/base.toml"], &c);
    assert_eq!(p.filter_for("conductor-cli"), Some("binary(cli_tests)"));
}

#[test]
fn path_tests_an_unknown_diff_runs_every_crate_whole() {
    let p = decide(None, &pt_cfg(), &crates(), &index());
    assert!(p.unknown_diff);
    assert_eq!(p.crates.len(), 3);
    assert!(p.filters.is_empty());
}

#[test]
fn root_cargo_files_select_every_crate() {
    for f in ["Cargo.toml", "Cargo.lock"] {
        let p = plan(&[f], &cfg());
        assert_eq!(
            p.crates,
            paths(&["conductor-core", "conductor-cli", "conductor-server"])
        );
    }
    // A crate's own Cargo.toml selects that crate; build.rs is Rust.
    assert_eq!(
        plan(&["conductor-server/Cargo.toml"], &cfg()).crates,
        paths(&["conductor-server"])
    );
    assert_eq!(
        plan(&["conductor-core/build.rs"], &cfg()).crates,
        paths(&["conductor-core"])
    );
    // A Rust file outside every crate: checked by build, no crate.
    let p = plan(&["tools/x.rs"], &cfg());
    assert_eq!(p.skip, None);
    assert!(p.build && p.crates.is_empty());
}

#[test]
fn the_longest_crate_dir_wins_and_a_root_package_matches_everything() {
    let crates = vec![
        CrateDir::new("root", "."),
        CrateDir::new("outer", "crates/outer"),
        CrateDir::new("inner", "crates/outer/inner"),
    ];
    assert_eq!(
        crate_of("crates/outer/inner/src/a.rs", &crates),
        Some("inner")
    );
    assert_eq!(crate_of("crates/outer/src/a.rs", &crates), Some("outer"));
    assert_eq!(crate_of("crates/outer-2/src/a.rs", &crates), Some("root"));
    assert_eq!(crate_of("src/main.rs", &crates), Some("root"));
    assert_eq!(crate_of("src/main.rs", &crates[1..]), None);

    let p = decide(
        Some(&paths(&["crates/outer/inner/src/a.rs", "src/main.rs"])),
        &cfg(),
        &crates,
        &index(),
    );
    assert_eq!(p.crates, paths(&["root", "inner"]));
}

#[test]
fn command_mode_runs_the_commands_for_code_changes() {
    let p = plan(&["Sources/App.swift", "README.md"], &cmd_cfg());
    assert!(p.command_mode && p.commands);
    assert!(!p.build && !p.validate);
    assert!(p.crates.is_empty());
    assert_eq!(p.skip, None);

    // A pipeline-only change validates without the commands.
    let p = plan(&[".conductor/workflows/child.wf"], &cmd_cfg());
    assert!(!p.commands && p.validate && p.smoke);
    assert_eq!(p.skip, None);

    // Rust files are just code here: no crates.
    let p = plan(&["src/main.rs"], &cmd_cfg());
    assert!(p.commands && p.crates.is_empty());
}

#[test]
fn a_failed_diff_checks_everything() {
    let p = decide(None, &cfg(), &crates(), &index());
    assert!(p.unknown_diff);
    assert_eq!(p.skip, None);
    assert!(p.build && p.validate && p.script_tests);
    assert!(!p.commands);
    assert!(!p.smoke && p.smokes.is_empty());
    assert_eq!(
        p.crates,
        paths(&["conductor-core", "conductor-cli", "conductor-server"])
    );

    let p = decide(None, &cmd_cfg(), &[], &index());
    assert!(p.unknown_diff && p.commands && p.validate && p.script_tests);
    assert!(!p.build);
}

// --- [[test_when]] (#3785) -------------------------------------------------------------

fn tw(paths_: &[&str], run: &str, repeat: u32) -> TestWhen {
    TestWhen {
        paths: paths(paths_),
        run: run.to_string(),
        repeat,
        stage: crate::pipeline::verify_config::Stage::Test,
        reader: None,
        timeout: None,
        run_early: None,
    }
}

fn with_tw(base: VerifyConfig, entries: Vec<TestWhen>) -> VerifyConfig {
    VerifyConfig {
        test_when: entries,
        ..base
    }
}

fn matched(p: &VerifyPlan) -> Vec<bool> {
    p.test_when.iter().map(|t| t.matched).collect()
}

#[test]
fn path_globs_match_by_segment() {
    let yes = |g: &str, p: &str| assert!(path_glob_matches(g, p), "{g} should match {p}");
    let no = |g: &str, p: &str| assert!(!path_glob_matches(g, p), "{g} should not match {p}");
    // `a/**` is everything under a/, at any depth, but not a/ itself or a sibling.
    yes("ui/**", "ui/x.swift");
    yes("ui/**", "ui/deep/er/x.swift");
    no("ui/**", "uiX/x.swift");
    no("ConductorUITests/**", "ConductorUITestsX/a.swift");
    no("ui/**", "other/ui/x.swift");
    // `**/x` at any depth, including the root.
    yes("**/*.swift", "a.swift");
    yes("**/*.swift", "a/b/c.swift");
    no("**/*.swift", "a/b/c.swiftx");
    // `a/**/b` matches a/b and deeper.
    yes("a/**/b", "a/b");
    yes("a/**/b", "a/x/y/b");
    no("a/**/b", "a/x/bb");
    // `*` stays within a segment.
    yes("src/*.rs", "src/lib.rs");
    no("src/*.rs", "src/a/lib.rs");
    yes("*", "README.md");
    no("*", "docs/README.md");
    // `?` is one character, never `/`.
    yes("a?.txt", "ab.txt");
    no("a?.txt", "a.txt");
    no("a?b", "a/b");
    // An exact path, and a trailing slash as `/**`.
    yes(
        ".conductor/scripts/ios-ui-test.sh",
        ".conductor/scripts/ios-ui-test.sh",
    );
    no(
        ".conductor/scripts/ios-ui-test.sh",
        ".conductor/scripts/ios-ui-test.shx",
    );
    yes("ui/", "ui/x/y.swift");
    no("ui/", "uix/y.swift");
    // Case-sensitive and literal otherwise.
    no("UI/**", "ui/x");
    yes("a.b/**", "a.b/c");
    no("a.b/**", "axb/c");
}

#[test]
fn test_when_matches_in_command_mode() {
    let cfg = with_tw(
        cmd_cfg(),
        vec![
            tw(&["UITests/**"], "./ui-test.sh", 3),
            tw(&["Other/**"], "./other.sh", 1),
        ],
    );
    let p = plan(&["UITests/A.swift"], &cfg);
    assert_eq!(matched(&p), [true, false]);
    assert_eq!(p.test_when[0].name, "test_when: ./ui-test.sh");
    assert_eq!(p.test_when[0].repeat, 3);
    assert_eq!(p.test_when[0].paths, paths(&["UITests/**"]));
    assert_eq!(p.test_when[1].run, "./other.sh");
    assert_eq!(p.skip, None);
}

#[test]
fn test_when_matches_in_cargo_mode() {
    let cfg = with_tw(cfg(), vec![tw(&["conductor-core/**"], "make slow", 1)]);
    let p = plan(&["conductor-core/src/lib.rs"], &cfg);
    assert_eq!(matched(&p), [true]);
    assert_eq!(p.crates, paths(&["conductor-core"]));
}

#[test]
fn an_unmatched_test_when_is_listed_and_the_skip_stays() {
    let cfg_ = with_tw(cfg(), vec![tw(&["ui/**"], "make ui", 2)]);
    let p = plan(&["README.md"], &cfg_);
    assert_eq!(p.skip.as_deref(), Some(SKIP_CARGO));
    assert_eq!(matched(&p), [false]);
    assert_eq!(p.test_when[0].name, "test_when: make ui");

    let cfg_ = with_tw(cmd_cfg(), vec![tw(&["ui/**"], "make ui", 2)]);
    let p = plan(&["README.md"], &cfg_);
    assert_eq!(p.skip.as_deref(), Some(SKIP_COMMANDS));
    assert_eq!(matched(&p), [false]);

    // Without the setting the list is empty.
    assert!(plan(&["README.md"], &cfg()).test_when.is_empty());
}

#[test]
fn a_test_when_match_clears_the_skip_in_both_modes() {
    // Command mode: a .conductor/ script or a .md file the globs name still runs the suite.
    let c = with_tw(
        cmd_cfg(),
        vec![tw(&[".conductor/scripts/ui.sh", "docs/**"], "x", 1)],
    );
    let p = plan(&["docs/a.md"], &c);
    assert_eq!(p.skip, None);
    assert!(!p.commands && !p.validate);
    assert_eq!(matched(&p), [true]);

    // Cargo mode: no Rust change, so cargo builds and no crate is tested.
    let c = with_tw(cfg(), vec![tw(&["docs/**"], "x", 1)]);
    let p = plan(&["docs/a.md"], &c);
    assert_eq!(p.skip, None);
    assert!(p.build && !p.validate);
    assert!(p.crates.is_empty());
}

#[test]
fn an_unknown_diff_matches_every_test_when() {
    let c = with_tw(
        cmd_cfg(),
        vec![tw(&["a/**"], "x", 1), tw(&["b/**"], "y", 1)],
    );
    let p = decide(None, &c, &[], &index());
    assert!(p.unknown_diff);
    assert_eq!(matched(&p), [true, true]);
}

#[test]
fn test_when_names_are_cut_and_unique() {
    let long = "a".repeat(70);
    let c = with_tw(
        cfg(),
        vec![
            tw(&["x"], "make ui", 1),
            tw(&["y"], "make ui", 1),
            tw(&["z"], "make ui", 1),
            tw(&["x"], &long, 1),
            tw(&["x"], &"a".repeat(60), 1),
        ],
    );
    let p = plan(&[], &c);
    let names: Vec<&str> = p.test_when.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(names[0], "test_when: make ui");
    assert_eq!(names[1], "test_when: make ui (2)");
    assert_eq!(names[2], "test_when: make ui (3)");
    assert_eq!(names[3], format!("test_when: {}…", "a".repeat(59)));
    // Exactly 60 characters is not cut.
    assert_eq!(names[4], format!("test_when: {}", "a".repeat(60)));
    // The command itself is kept whole.
    assert_eq!(p.test_when[3].run, long);
}

#[test]
fn an_early_device_check_has_its_own_name_no_full_check_has() {
    let mut with_early = tw(&["x"], "ui.sh", 1);
    with_early.stage = crate::pipeline::verify_config::Stage::Device;
    with_early.run_early = Some("ui.sh --only-touched".to_string());
    let mut same = tw(&["y"], "ui.sh", 1);
    same.stage = crate::pipeline::verify_config::Stage::Device;
    same.run_early = Some("ui.sh --only-touched".to_string());
    let c = with_tw(cfg(), vec![with_early, same, tw(&["z"], "make ui", 1)]);
    let p = plan(&[], &c);
    assert_eq!(p.test_when[0].name, "test_when: ui.sh");
    assert_eq!(
        p.test_when[0].early_name.as_deref(),
        Some("test_when (early): ui.sh --only-touched")
    );
    assert_eq!(
        p.test_when[0].run_early.as_deref(),
        Some("ui.sh --only-touched")
    );
    assert_eq!(p.test_when[1].name, "test_when: ui.sh (2)");
    assert_eq!(
        p.test_when[1].early_name.as_deref(),
        Some("test_when (early): ui.sh --only-touched (2)")
    );
    assert_eq!(p.test_when[2].early_name, None);
}

// --- smoke targets -----------------------------------------------------------------------

#[test]
fn the_caller_walk_handles_loops_self_calls_and_the_shortest_chain() {
    // A loop: child calls grand, grand calls parent, parent calls child.
    let wf = WorkflowIndex {
        files: vec![
            wf_file("child", "child", &["grand", "child"]),
            wf_file("grand", "grand", &["parent"]),
            wf_file("parent", "parent", &["child"]),
        ],
    };
    let (t, _) = smoke_targets(&paths(&[".conductor/workflows/parent.wf"]), "", &wf);
    assert_eq!(
        lines(&t),
        [
            "parent changed",
            "grand calls parent",
            "child calls grand, which calls parent"
        ]
    );

    // Reached two ways: listed once, with the shortest chain.
    let mut wf = index();
    wf.files.push(wf_file("top", "top", &["child", "parent"]));
    let (t, _) = smoke_targets(&paths(&[".conductor/workflows/child.wf"]), "", &wf);
    assert_eq!(
        lines(&t),
        [
            "child changed",
            "parent calls child",
            "top calls child",
            "grand calls parent, which calls child"
        ]
    );

    // Two levels below two top-level workflows: the frontier is sorted.
    let mut wf = index();
    wf.files.push(wf_file("top-b", "top-b", &["grand"]));
    wf.files.push(wf_file("top-a", "top-a", &["grand"]));
    let (t, _) = smoke_targets(&paths(&[".conductor/workflows/parent.wf"]), "", &wf);
    assert_eq!(
        lines(&t),
        [
            "parent changed",
            "grand calls parent",
            "top-a calls grand, which calls parent",
            "top-b calls grand, which calls parent"
        ]
    );
}

#[test]
fn changed_workflows_are_listed_once_under_their_name() {
    let mut wf = index();
    wf.files.push(wf_file("stem", "real-name", &[]));
    let (t, _) = smoke_targets(
        &paths(&[
            ".conductor/workflows/parent.wf",
            ".conductor/workflows/child.wf",
            ".conductor/workflows/child.wf",
            ".conductor/workflows/stem.wf",
        ]),
        "",
        &wf,
    );
    assert_eq!(
        lines(&t),
        [
            "child changed",
            "parent changed",
            "real-name changed",
            "grand calls parent"
        ]
    );
}

#[test]
fn call_lines_match_whole_names_only() {
    assert_eq!(call_line_callee("    call workflow child"), Some("child"));
    assert_eq!(call_line_callee("call workflow child {"), Some("child"));
    assert_eq!(call_line_callee("\tcall\tworkflow  child{"), Some("child"));
    assert_eq!(
        call_line_callee("call workflow child { optional = true }"),
        Some("child")
    );
    assert_eq!(call_line_callee("call workflow child-x"), Some("child-x"));
    assert_eq!(call_line_callee("call workflow child,"), None);
    assert_eq!(call_line_callee("call workflowchild"), None);
    assert_eq!(call_line_callee("# call workflow child"), None);
    assert_eq!(call_line_callee("call agent child"), None);

    assert_eq!(
        workflow_line_name("workflow real-name {"),
        Some("real-name")
    );
    assert_eq!(workflow_line_name("  workflow a.b_c"), Some("a.b_c"));
    assert_eq!(workflow_line_name("workflows x"), None);

    let f = parse_workflow_file(
        "parent",
        "// header\nworkflow parent {\n  do {\n    call workflow child\n    call workflow child {\n    }\n    call workflow parent\n  }\n}\n",
    );
    assert_eq!(f.name, "parent");
    assert_eq!(f.callees, paths(&["child", "parent"]));
    // The self-call is no edge.
    let wf = WorkflowIndex { files: vec![f] };
    assert_eq!(
        call_edges(&wf),
        [("parent".to_string(), "child".to_string())]
    );
    // No workflow line: the stem.
    assert_eq!(parse_workflow_file("s", "do {}\n").name, "s");
}

#[test]
fn workflow_index_reads_top_level_workflow_files() {
    let dir = tempfile::tempdir().unwrap();
    let wf = dir.path().join(".conductor/workflows");
    std::fs::create_dir_all(wf.join("sub")).unwrap();
    std::fs::write(wf.join("a.wf"), "workflow alpha {\n call workflow b\n}\n").unwrap();
    std::fs::write(wf.join("b.wf"), "workflow b {}\n").unwrap();
    std::fs::write(wf.join("sub/c.wf"), "workflow c {}\n").unwrap();
    std::fs::write(wf.join("notes.md"), "x").unwrap();
    let (idx, warnings) = workflow_index(dir.path());
    assert!(warnings.is_empty(), "{warnings:?}");
    assert_eq!(
        idx.files,
        [wf_file("a", "alpha", &["b"]), wf_file("b", "b", &[]),]
    );
    // A missing directory is an empty index without a warning.
    assert_eq!(
        workflow_index(&dir.path().join("none")),
        (WorkflowIndex::default(), Vec::new())
    );
}

#[cfg(unix)]
#[test]
fn workflow_index_warns_about_an_unreadable_workflow_file() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let wf = dir.path().join(".conductor/workflows");
    std::fs::create_dir_all(&wf).unwrap();
    std::fs::write(wf.join("a.wf"), "workflow a {}\n").unwrap();
    let bad = wf.join("b.wf");
    std::fs::write(&bad, "workflow b {}\n").unwrap();
    std::fs::set_permissions(&bad, std::fs::Permissions::from_mode(0o000)).unwrap();
    if std::fs::read(&bad).is_ok() {
        return; // running as root: permissions don't apply
    }
    let (idx, warnings) = workflow_index(dir.path());
    assert_eq!(idx.files, [wf_file("a", "a", &[])]);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].contains("b.wf"), "{warnings:?}");
    assert!(
        warnings[0].contains("callers may be missed"),
        "{warnings:?}"
    );
}

#[test]
fn git_errors_name_the_command_repo_and_stderr() {
    let dir = tempfile::tempdir().unwrap();
    let e = git(dir.path(), &["rev-parse", "--verify", "no-such-ref"]).unwrap_err();
    assert!(e.contains("git rev-parse --verify no-such-ref"), "{e}");
    assert!(e.contains(&dir.path().display().to_string()), "{e}");
}

// --- resolve_crates ----------------------------------------------------------------------

const META: &str = r#"{"workspace_root":"/r","packages":[
  {"name":"app","manifest_path":"/r/Cargo.toml"},
  {"name":"core","manifest_path":"/r/crates/core/Cargo.toml"}
]}"#;

#[test]
fn resolve_crates_uses_the_members_or_the_configured_list() {
    let (c, w) = resolve_crates(&cfg(), || Ok(META.to_string())).unwrap();
    assert_eq!(
        c,
        [
            CrateDir::new("app", "."),
            CrateDir::new("core", "crates/core")
        ]
    );
    assert!(w.is_empty());

    let configured = VerifyConfig {
        crates: Some(paths(&["core"])),
        ..cfg()
    };
    let (c, _) = resolve_crates(&configured, || Ok(META.to_string())).unwrap();
    assert_eq!(c, [CrateDir::new("core", "crates/core")]);

    // Command mode runs no cargo.
    let (c, _) = resolve_crates(&cmd_cfg(), || panic!("no cargo in command mode")).unwrap();
    assert!(c.is_empty());
}

#[test]
fn resolve_crates_errors_and_fallbacks() {
    let configured = VerifyConfig {
        crates: Some(paths(&["core", "nope"])),
        ..cfg()
    };
    let e = resolve_crates(&configured, || Ok(META.to_string())).unwrap_err();
    assert_eq!(
        e,
        ".conductor/verify.toml: crate `nope` is not a workspace member (cargo metadata lists: app core)"
    );

    // A failed cargo metadata with a list: each dir is the name, with a warning.
    let (c, w) = resolve_crates(&configured, || Err("boom\n".to_string())).unwrap();
    assert_eq!(
        c,
        [CrateDir::new("core", "core"), CrateDir::new("nope", "nope")]
    );
    assert_eq!(w.len(), 1);
    assert!(w[0].starts_with("cargo metadata failed; assuming"), "{w:?}");
    assert!(w[0].ends_with(": boom"), "{w:?}");

    // Without a list it fails closed.
    let e = resolve_crates(&cfg(), || Err("boom".to_string())).unwrap_err();
    assert!(
        e.starts_with("cargo metadata failed, so the workspace crates are unknown"),
        "{e}"
    );
    let e = resolve_crates(&cfg(), || Ok("not json".to_string())).unwrap_err();
    assert!(e.starts_with("cargo metadata failed"), "{e}");

    // A [path_crates] crate that is not a member.
    let pc = VerifyConfig {
        path_crates: vec![KeyList {
            key: ".conductor".to_string(),
            values: paths(&["ghost"]),
        }],
        ..cfg()
    };
    let e = resolve_crates(&pc, || Ok(META.to_string())).unwrap_err();
    assert_eq!(
        e,
        ".conductor/verify.toml: [path_crates] \".conductor\" lists `ghost`, which is not a checked crate (checked: app core)"
    );

    // A [path_tests] crate that is not a member (#4204).
    let ptc = VerifyConfig {
        path_tests: vec![pt(".conductor", &[("ghost", "test(a)")])],
        ..cfg()
    };
    let e = resolve_crates(&ptc, || Ok(META.to_string())).unwrap_err();
    assert_eq!(
        e,
        ".conductor/verify.toml: [path_tests] \".conductor\" lists `ghost`, which is not a checked crate (checked: app core)"
    );
}

// --- stage_of (#4114): each check verify records belongs to exactly one stage ------------

#[test]
fn every_check_belongs_to_exactly_one_stage() {
    use crate::pipeline::verify_config::Stage;
    let mut device = tw(&["ios/**"], "xcodebuild test", 1);
    device.stage = Stage::Device;
    let c = with_tw(cfg(), vec![tw(&["web/**"], "bun test", 1), device]);
    let p = decide(None, &c, &crates(), &index());
    assert_eq!(p.test_when.len(), 2);
    let cases: Vec<(String, Stage)> = vec![
        ("cargo fmt".into(), Stage::Lint),
        ("cargo clippy -p conductor-core".into(), Stage::Lint),
        ("lint: swiftlint lint".into(), Stage::Lint),
        ("pipeline command order".into(), Stage::Lint),
        ("cargo build".into(), Stage::Build),
        ("build".into(), Stage::Build),
        ("test targets compile".into(), Stage::Build),
        ("pending snapshots".into(), Stage::Build),
        ("conductor workflow validate".into(), Stage::Build),
        ("cargo nextest -p conductor-core".into(), Stage::Test),
        ("test: make test".into(), Stage::Test),
        ("flaky tests".into(), Stage::Test),
        ("pipeline script tests".into(), Stage::Test),
        ("pipeline script tests (near)".into(), Stage::Test),
        ("workflow smokes".into(), Stage::Test),
        (p.test_when[0].name.clone(), Stage::Test),
        ("device: xcodebuild test".into(), Stage::Device),
        (p.test_when[1].name.clone(), Stage::Device),
    ];
    for (check, stage) in &cases {
        assert_eq!(stage_of(check, &p), Some(*stage), "stage of {check}");
    }
    // Every stage has at least one check.
    for st in Stage::ALL {
        assert!(cases.iter().any(|(_, s)| *s == st), "no check in {st}");
    }
}

#[test]
fn the_cross_stage_checks_and_unknown_names_have_no_stage() {
    let p = decide(None, &cfg(), &crates(), &index());
    for check in CROSS_STAGE_CHECKS {
        assert_eq!(stage_of(check, &p), None, "{check}");
    }
    assert_eq!(stage_of("something else", &p), None);
    // A test_when name with no matching entry in the plan is not guessed at.
    assert_eq!(stage_of("test_when: bun test", &p), None);
}

// --- branch suites (#4491): a commit as the base ----------------------------------------

/// The branch-suites workflow passes the last good commit as `FEATURE_BASE_BRANCH`: the diff
/// is taken from that commit, and only the device-stage entries whose paths changed since it
/// match.
#[test]
fn a_commit_as_the_base_matches_only_the_device_entries_changed_since_it() {
    use crate::pipeline::verify_config::Stage;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let git = |args: &[&str]| -> String {
        let out = Command::new("git")
            .args(args)
            .current_dir(root)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    git(&["init", "-q", "-b", "main"]);
    git(&["config", "user.email", "t@example.com"]);
    git(&["config", "user.name", "t"]);
    std::fs::create_dir_all(root.join("ios")).unwrap();
    std::fs::create_dir_all(root.join("android")).unwrap();
    std::fs::write(root.join("ios/App.swift"), "a").unwrap();
    std::fs::write(root.join("android/App.kt"), "a").unwrap();
    git(&["add", "."]);
    git(&["commit", "-q", "-m", "init"]);
    // A change to android before the good commit: not in the diff.
    std::fs::write(root.join("android/App.kt"), "b").unwrap();
    git(&["commit", "-q", "-am", "android"]);
    let good = git(&["rev-parse", "HEAD"]);
    // Merged since the good commit: an iOS change only.
    std::fs::write(root.join("ios/App.swift"), "b").unwrap();
    git(&["commit", "-q", "-am", "ios"]);

    let (mb, changed) = changed_paths(root, &good).unwrap();
    assert_eq!(mb, good);
    assert_eq!(changed, paths(&["ios/App.swift"]));

    let device = |p: &[&str], run: &str| {
        let mut t = tw(p, run, 1);
        t.stage = Stage::Device;
        t
    };
    let c = with_tw(
        cfg(),
        vec![
            device(&["ios/**"], "xcodebuild test"),
            device(&["android/**"], "gradle connectedCheck"),
            tw(&["ios/**"], "swift test", 1),
        ],
    );
    let p = decide(Some(&changed), &c, &crates(), &index());
    let device_matched: Vec<&str> = p
        .test_when
        .iter()
        .filter(|t| t.stage == Stage::Device && t.matched)
        .map(|t| t.run.as_str())
        .collect();
    assert_eq!(device_matched, vec!["xcodebuild test"]);
}

/// With conductor-ai's own verify.toml, a change in conductor-base or conductor-verify runs the
/// whole suites of the crate and of every crate that depends on it (#4709, #4710).
#[test]
fn a_change_in_conductor_base_tests_every_crate_that_depends_on_it() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let config = root.join(".conductor/verify.toml");
    let cfg = crate::pipeline::verify_config::load_verify_config(&config, "verify.toml").unwrap();
    let dependencies = crate::pipeline::ci_steps::workspace_dependencies();
    let crates: Vec<CrateDir> = dependencies
        .keys()
        .map(|name| CrateDir::new(name, name))
        .collect();
    for (lower, file) in [
        ("conductor-base", "src/config.rs"),
        ("conductor-verify", "src/pipeline/verify_config.rs"),
    ] {
        let changed = vec![format!("{lower}/{file}")];
        let plan = decide(Some(&changed), &cfg, &crates, &WorkflowIndex::default());
        for (krate, uses) in &dependencies {
            let tested = krate == lower || uses.contains(lower);
            assert_eq!(
                plan.crates.contains(krate),
                tested,
                "{lower}, {krate}: {:?}",
                plan.crates
            );
            assert_eq!(plan.filter_for(krate), None, "{lower}, {krate}");
        }
        assert!(plan.crates.len() > 1, "{:?}", plan.crates);
    }
}
