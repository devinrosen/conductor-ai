//! The JSON Schema of `.conductor/verify.toml` (#4425), as types used only for their schema.
//!
//! The file is read by the hand-written parser in [`super`], not through serde, so there is no
//! type to derive the schema from. These types mirror its tables and keys: a key the parser
//! refuses, the schema refuses, and a key it accepts, the schema accepts. A new key goes here
//! too, and in an all-keys fixture of `settings_schema`, whose test fails until it does.
//!
//! The rules that go across keys stay in the parser, and the descriptions say where they
//! apply: cargo mode against `[commands]`, the allow and deny lists of `[review]`, a complete
//! `[prebuild]`, the crates of `[path_crates]` and `[path_tests]` in `crates`, the ranges of a
//! duration, and the regex of `[[test_pattern]]`.

#![allow(dead_code)] // never built: only their schemas are used

use std::collections::BTreeMap;

use schemars::{json_schema, JsonSchema, Schema, SchemaGenerator};

use conductor_base::text_util::DURATION_PATTERN;

/// A time limit: a duration from `"1s"` to `"24h"`, or a bare whole number of seconds. The one
/// schema of every `timeout` key of the file.
struct Timeout;

impl JsonSchema for Timeout {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "Timeout".into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "description": "How long the command may run before it is ended: a duration from \
                \"1s\" to \"24h\", a whole number and s, m or h such as \"30m\", or a whole \
                number of seconds from 1 to 86400.",
            "anyOf": [
                { "type": "string", "pattern": DURATION_PATTERN },
                { "type": "integer", "minimum": 1, "maximum": super::MAX_SECONDS },
            ],
        })
    }
}

/// A duration string only.
fn duration_schema(_: &mut SchemaGenerator) -> Schema {
    json_schema!({ "type": "string", "pattern": DURATION_PATTERN })
}

/// `.conductor/verify.toml`: the per-repo settings of the pipeline's verify, lint, smoke and
/// detect scripts. Every key is optional; without the file the scripts check the cargo
/// workspace members with the installed `conductor` and no templates.
///
/// Two modes: cargo (the default) and command mode, chosen by a `[commands]` table. `crates`,
/// `clippy_args`, `[prebuild]`, `[features]`, `[path_crates]` and `[path_tests]` are cargo-only,
/// and combining one with `[commands]` is an error `conductor` reports when it reads the file;
/// the other keys apply in both modes. See "Repo configuration: `.conductor/verify.toml`" in
/// `pipeline/README.md`.
#[derive(JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "VerifyToml")]
pub struct VerifyToml {
    /// The conductor command the scripts run, word-split with no shell, such as
    /// `"cargo run -q --bin conductor --"`. Default `conductor`. Not empty.
    #[schemars(extend("default" = "conductor"))]
    conductor: Option<String>,
    /// Cargo mode: the crates verify checks. Default: every member from `cargo metadata
    /// --no-deps`.
    crates: Option<Vec<String>>,
    /// Cargo mode: extra cargo args for every clippy run in verify and analyze-lint, inserted
    /// before the `--`. An element `--` is an error. Default: none.
    clippy_args: Option<Vec<String>>,
    /// A directory of workflow templates: adds `--templates` to the validation, and a change under
    /// it triggers validate and the smokes. Default: none.
    templates: Option<String>,
    /// What verifies a review fix and the head a base merge made: `"full"` (the default), the
    /// full verify, or `"quick"`, a quick check here and the full tests in CI. conductor 0.49.0+.
    #[schemars(extend("default" = "full"))]
    checks_after_review: Option<ChecksAfterReview>,
    /// Old name of `checks_after_review`; still read. Don't set both.
    #[schemars(extend("deprecated" = true))]
    after_review: Option<ChecksAfterReview>,
    /// Which pipeline script tests `ticket-to-pr`'s first verify, its fix rounds included, runs
    /// before the PR opens: `"affected"` (the default), every file the change can affect, or
    /// `"near"`, only the files nearest to the change, and CI runs the rest. `"near"` needs
    /// `checks_after_review = "quick"`. conductor 0.53.2+.
    #[schemars(extend("default" = "affected"))]
    script_tests_before_pr: Option<ScriptTestsBeforePr>,
    /// Cargo mode, analyze-lint only: run `command` (bash -c) when `creates` is missing.
    /// `command` and `creates` go together, a rule the reader checks.
    prebuild: Option<Prebuild>,
    /// Cargo mode: extra cargo features per crate for nextest and its reruns, crate → features.
    features: Option<BTreeMap<String, Vec<String>>>,
    /// Extra `--input k=v` per workflow for the dry-run smokes, workflow → inputs.
    smoke_inputs: Option<BTreeMap<String, Vec<String>>>,
    /// Cargo mode: a change under a path runs these crates' tests too, repo-relative path →
    /// crates. Each crate must be in `crates` when that is set, and a path can't also be a key of
    /// `[path_tests]`: rules the reader checks.
    path_crates: Option<BTreeMap<String, Vec<String>>>,
    /// Cargo mode: a change under a path runs only this nextest filter for each crate, and no
    /// clippy, repo-relative path → { crate = "filter" }. conductor 0.39.0+.
    path_tests: Option<BTreeMap<String, BTreeMap<String, String>>>,
    /// Which files `detect-file-types.sh` counts as code.
    review: Option<Review>,
    /// Present (even empty), the repo is in command mode: no cargo anywhere, and these commands
    /// run with `bash -c` from the repo root.
    commands: Option<Commands>,
    /// The fix-verify agent, in either mode. conductor 0.34.0+.
    fix: Option<Fix>,
    /// verify-acceptance's probes, in either mode. conductor 0.37.3+.
    acceptance: Option<Acceptance>,
    /// verify's stages. conductor 0.38.0+.
    stages: Option<Stages>,
    /// The rerun of the tests a change adds or edits (cargo mode).
    flaky: Option<Flaky>,
    /// The size of verify's result.
    output: Option<Output>,
    /// `[[test_when]]`: a slow suite that runs only when the PR changes one of its paths, in
    /// either mode.
    test_when: Option<Vec<TestWhen>>,
    /// `[[test_pattern]]`: more test declarations for review-pr's removed-tests check, in either
    /// mode. conductor 0.34.0+.
    test_pattern: Option<Vec<TestPattern>>,
}

/// `checks_after_review`.
#[derive(JsonSchema)]
#[serde(rename_all = "lowercase")]
enum ChecksAfterReview {
    /// The full verify, as after any change.
    Full,
    /// A quick check, and the full tests in CI.
    Quick,
}

/// `script_tests_before_pr`.
#[derive(JsonSchema)]
#[serde(rename_all = "lowercase")]
enum ScriptTestsBeforePr {
    /// Every pipeline script test file the change can affect.
    Affected,
    /// Only the files nearest to the change; CI runs the rest.
    Near,
}

/// `[prebuild]`.
#[derive(JsonSchema)]
#[serde(deny_unknown_fields)]
struct Prebuild {
    /// The command, run with `bash -c`, such as `"cd web && npm run build"`.
    command: Option<String>,
    /// The path the command creates; the crates below are skipped (or `--exclude`d) while it is
    /// missing.
    creates: Option<String>,
    /// Skip the pre-build when this tool is not on `PATH`.
    requires_tool: Option<String>,
    /// The crates that need the pre-build.
    crates: Option<Vec<String>>,
}

/// `[review]`. Two modes: the allow list (`files_are_code = "if-listed"`, the default) with
/// `code_extensions` and `code_names`, or the deny list (`files_are_code = "unless-listed"`) with
/// `not_code_extensions` and `not_code_globs`. Keys of the other mode are an error the reader
/// reports.
#[derive(JsonSchema)]
#[serde(deny_unknown_fields)]
struct Review {
    /// Allow list: the extensions, without the dot, that count as code. Replaces the default
    /// (rs ts tsx js css).
    code_extensions: Option<Vec<String>>,
    /// Allow list: exact file names, in any directory, that count as code. Default: the root
    /// Cargo.toml and Cargo.lock.
    code_names: Option<Vec<String>>,
    /// Which diff picks the reviewers: `"review-scope"` (the default) or `"full-diff"`, the PR's
    /// full diff on every review.
    #[schemars(extend("default" = "review-scope"))]
    pick_reviewers_from: Option<PickReviewersFrom>,
    /// Old name of `pick_reviewers_from`, with the old values `"scope"` and `"full"`; still read.
    /// Don't set both.
    #[schemars(extend("deprecated" = true))]
    detect_diff: Option<DetectDiff>,
    /// `"if-listed"` (the default): only the listed extensions and names are code;
    /// `"unless-listed"`: every file is code unless `not_code_extensions` or `not_code_globs`
    /// exclude it.
    #[schemars(extend("default" = "if-listed"))]
    files_are_code: Option<FilesAreCode>,
    /// Old name of `files_are_code`, with the old values `"listed"` and `"all-except"`; still
    /// read. Don't set both.
    #[schemars(extend("deprecated" = true))]
    code: Option<Code>,
    /// Deny list (`files_are_code = "unless-listed"`): extensions, without the dot, that are not
    /// code.
    not_code_extensions: Option<Vec<String>>,
    /// Deny list (`files_are_code = "unless-listed"`): globs on the repo-relative path that are
    /// not code.
    not_code_globs: Option<Vec<String>>,
    /// Classify `.conductor/` files like any others, in either mode. Default `false`.
    #[schemars(extend("default" = false))]
    include_conductor: Option<bool>,
}

/// `[review] pick_reviewers_from`.
#[derive(JsonSchema)]
#[serde(rename_all = "kebab-case")]
enum PickReviewersFrom {
    /// The changes since the last review.
    ReviewScope,
    /// The PR's full diff.
    FullDiff,
}

/// `[review] detect_diff`, the old name and values of `pick_reviewers_from`.
#[derive(JsonSchema)]
#[serde(rename_all = "lowercase")]
enum DetectDiff {
    /// Old value of `"review-scope"`.
    Scope,
    /// Old value of `"full-diff"`.
    Full,
}

/// `[review] files_are_code`.
#[derive(JsonSchema)]
#[serde(rename_all = "kebab-case")]
enum FilesAreCode {
    /// Only the listed extensions and names are code.
    IfListed,
    /// Every file is code unless the deny lists exclude it.
    UnlessListed,
}

/// `[review] code`, the old name and values of `files_are_code`.
#[derive(JsonSchema)]
#[serde(rename_all = "kebab-case")]
enum Code {
    /// Old value of `"if-listed"`.
    Listed,
    /// Old value of `"unless-listed"`.
    AllExcept,
}

/// `[commands]`: command mode. Every key is optional; a command must not be empty.
#[derive(JsonSchema)]
#[serde(deny_unknown_fields)]
struct Commands {
    /// The build, check `build`: one command.
    build: Option<Command>,
    /// The tests, each checked as `test: <command>`.
    test: Option<Vec<Command>>,
    /// The lints, each checked as `lint: <command>`, run by analyze-lint instead of clippy.
    lint: Option<Vec<Command>>,
    /// The commands fmt-fix runs in order; it commits the tracked files they change.
    fix: Option<Vec<String>>,
    /// Checks that need something scarce, such as a simulator, each checked as
    /// `device: <command>`.
    device: Option<Vec<Command>>,
    /// The globs, on the repo-relative path, of the code the `device` commands cover. Not empty,
    /// and only with a `device` command, a rule the reader checks. conductor 0.49.0+.
    #[schemars(length(min = 1))]
    device_paths: Option<Vec<String>>,
}

/// A `[commands]` command: a string, or an inline table `{ run, reader, timeout }`.
#[derive(JsonSchema)]
#[serde(untagged)]
enum Command {
    /// The command, run with `bash -c`.
    Run(String),
    /// The command, how its output is read and how long it may run.
    Table(CommandTable),
}

/// A `[commands]` command written as an inline table.
#[derive(JsonSchema)]
#[serde(deny_unknown_fields)]
struct CommandTable {
    /// The command, run with `bash -c`.
    run: String,
    /// How verify reads the output; `exit-code` for a configured command when unset.
    reader: Option<Reader>,
    /// The command's own time limit, in the form of [`Timeout`]. Wins over `[stages] timeout`.
    #[serde(default)]
    timeout: Option<Timeout>,
}

/// How verify reads a command's output.
#[derive(JsonSchema)]
#[serde(rename_all = "kebab-case")]
enum Reader {
    /// cargo-nextest's statuses, `Summary` line, LEAK lines and panics.
    Nextest,
    /// rustc and clippy `error:` headers with their locations.
    Cargo,
    /// The exit code, the error-like lines and the failing test names a runner printed.
    ExitCode,
}

/// `[fix]`.
#[derive(JsonSchema)]
#[serde(deny_unknown_fields)]
struct Fix {
    /// `false`: fix-verify runs no build, lint or test command. Default `true`.
    #[schemars(extend("default" = true))]
    run_checks: Option<bool>,
}

/// `[acceptance]`.
#[derive(JsonSchema)]
#[serde(deny_unknown_fields)]
struct Acceptance {
    /// Build output cloned into a probe worktree, such as `["target"]`: repo-relative paths, with
    /// no `..`, globs or `.git`. Default: none.
    probe_copy: Option<Vec<String>>,
}

/// `[stages]`.
#[derive(JsonSchema)]
#[serde(deny_unknown_fields)]
struct Stages {
    /// The order a run of every stage takes: each of the four stages once. Default
    /// `["build", "lint", "test", "device"]`.
    #[schemars(
        length(min = 4, max = 4),
        extend("uniqueItems" = true, "default" = ["build", "lint", "test", "device"])
    )]
    order: Option<Vec<StageName>>,
    /// The time limit of every command, in the form of [`Timeout`]. Default: none.
    #[serde(default)]
    timeout: Option<Timeout>,
}

/// A stage of verify.
#[derive(JsonSchema)]
#[serde(rename_all = "lowercase")]
enum StageName {
    /// fmt and clippy, or the `lint` commands.
    Lint,
    /// The build, the test targets' compile, pending snapshots and workflow validation.
    Build,
    /// The tests, the flaky rerun, the script tests, the smokes and `[[test_when]]` suites.
    Test,
    /// The `device` commands and `[[test_when]]` entries with `stage = "device"`.
    Device,
}

/// `[flaky]`.
#[derive(JsonSchema)]
#[serde(deny_unknown_fields)]
struct Flaky {
    /// Whether the rerun runs. Default `true`.
    #[schemars(extend("default" = true))]
    enabled: Option<bool>,
    /// How many times each changed test reruns, 1 to 100. Default 5. `VERIFY_RERUNS` wins.
    #[schemars(range(min = 1, max = 100), extend("default" = 5))]
    reruns: Option<u32>,
    /// More changed tests than this skips the rerun, 0 to 100000. Default 50.
    /// `VERIFY_RERUN_MAX_TESTS` wins.
    #[schemars(range(min = 0, max = 100_000), extend("default" = 50))]
    max_tests: Option<u32>,
    /// No new rerun starts after this: a duration from `"0s"` to `"24h"`. Default `"120s"`.
    /// `VERIFY_RERUN_BUDGET` (seconds) wins. conductor 0.49.0+.
    #[schemars(schema_with = "duration_schema", default = "default_budget")]
    budget: Option<String>,
    /// Old name of `budget`, a whole number of seconds from 0 to 86400; still read. Don't set
    /// both.
    #[schemars(range(min = 0, max = 86_400), extend("deprecated" = true))]
    budget_secs: Option<u32>,
}

/// The default of `[flaky] budget`, as the schema shows it.
fn default_budget() -> &'static str {
    "120s"
}

/// `[output]`.
#[derive(JsonSchema)]
#[serde(deny_unknown_fields)]
struct Output {
    /// The FAIL part of the context is cut to this many characters, 1 to 1000000. Default 6000.
    #[schemars(range(min = 1, max = 1_000_000), extend("default" = 6000))]
    context_chars: Option<u32>,
    /// `failures` keeps this many, 1 to 1000000; `failure_count` counts them all. Default 200.
    #[schemars(range(min = 1, max = 1_000_000), extend("default" = 200))]
    max_failures: Option<u32>,
}

/// A `[[test_when]]` entry.
#[derive(JsonSchema)]
#[serde(deny_unknown_fields)]
struct TestWhen {
    /// Globs on the repo-relative path; a change to a match runs the suite. Not empty.
    #[schemars(length(min = 1))]
    paths: Vec<String>,
    /// The command, run with `bash -c` from the repo root. Not blank.
    run: String,
    /// The smaller command `ticket-to-pr`'s first verify runs in place of `run`. Only with
    /// `stage = "device"`, a rule the reader checks.
    run_early: Option<String>,
    /// How many times the command runs, 1 to 100. Default 1.
    #[schemars(range(min = 1, max = 100), extend("default" = 1))]
    repeat: Option<u32>,
    /// The stage the suite runs in, `"test"` (the default) or `"device"`.
    #[schemars(extend("default" = "test"))]
    stage: Option<TestWhenStage>,
    /// How verify reads the output.
    reader: Option<Reader>,
    /// The command's own time limit, in the form of [`Timeout`]. Wins over `[stages] timeout`.
    #[serde(default)]
    timeout: Option<Timeout>,
}

/// The stage of a `[[test_when]]` entry.
#[derive(JsonSchema)]
#[serde(rename_all = "lowercase")]
enum TestWhenStage {
    /// The test stage.
    Test,
    /// The device stage, for a check that needs something scarce.
    Device,
}

/// A `[[test_pattern]]` entry.
#[derive(JsonSchema)]
#[serde(deny_unknown_fields)]
struct TestPattern {
    /// Globs on the repo-relative path: the files the pattern applies to. Not empty.
    #[schemars(length(min = 1))]
    paths: Vec<String>,
    /// A one-line regex whose first capture group is the test name. The reader checks that it
    /// compiles and has a capture group.
    pattern: String,
}
