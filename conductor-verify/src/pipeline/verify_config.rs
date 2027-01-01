//! `.conductor/verify.toml`, the per-repo settings of the pipeline's verify, lint, smoke and
//! detect scripts (#3569), parsed and validated (#3705).
//!
//! `conductor pipeline verify-config --format sh` prints the result as the `VC_*` shell
//! assignments `vc_load` in `.conductor/scripts/lib-verify-config.sh` evals, which replaced
//! that library's awk parser. The file is real TOML read with the `toml` crate: the document
//! is deserialized through serde into an ordered tree with the span of every key and array
//! element ([`Raw`]), so `[features]`, `[smoke_inputs]`, `[path_crates]` and `[path_tests]`
//! keep their document order and every error names the file and line. The keys, their types and the
//! rules between them are checked here, with the messages the bash parser gave:
//!
//! - an unknown key or table, a value of the wrong type, an array element that is not a
//!   string, and a value holding a tab, newline or other control character (they would
//!   corrupt the newline and tab separated shell lists);
//! - the entry rules of `clippy_args` (no `--`), `[smoke_inputs]` (`k=v`), `[path_crates]`
//!   (crate names, relative paths), `[features]` (feature names), `[review]` (extensions,
//!   file names, globs, `files_are_code` and `pick_reviewers_from` values), `[commands]` (no
//!   empty command)
//!   and `[[test_when]]` (#3785: non-empty `paths` of relative globs, a non-blank `run`,
//!   `repeat` a whole number from 1 to 100, no other key), `[fix]` (#3990: `run_checks`,
//!   true or false, the only key; mode-neutral) and `[[test_pattern]]` (#3986: non-empty
//!   `paths` of relative globs, a `pattern` regex that compiles and has a capture group, no
//!   other key) and `[acceptance]` (#4194: `probe_copy`, repo-relative paths without `..`,
//!   globs or `.git`, the only key; mode-neutral) and `[path_tests]` (#4204: relative path
//!   keys, each an inline table or sub-table of crate name to a non-empty nextest filter
//!   expression; cargo-only);
//! - the whole-file rules: an empty `conductor`, `[commands]` with a cargo-only key or
//!   table, the `[review]` deny-list keys without `files_are_code = "unless-listed"` and the
//!   allow-list keys with it, an incomplete `[prebuild]`, a `[path_crates]` or `[path_tests]` crate
//!   missing from `crates` when `crates` is set (without `crates`, membership needs `cargo
//!   metadata`, so `verify_plan::resolve_crates` checks it), and a path that is a key of both
//!   `[path_crates]` and `[path_tests]` (#4204: it would mean both the whole suite and a
//!   filtered run).
//!
//! The stage runner's keys (#4114), all mode-neutral and all defaulting to the behaviour before
//! them: `[stages]` (`order`, a permutation of the four [`Stage`] names, and `timeout`, the
//! default time limit of every command), `[flaky]` (the changed-test rerun:
//! `enabled`, `reruns`, `max_tests`, `budget`, once `budget_secs`), `[output]` (`context_chars`,
//! `max_failures`), `[commands] device` (commands for checks that need something scarce, such as
//! a simulator), a `[commands]` command written as an inline table `{ run, reader, timeout }`,
//! and `stage`, `reader` and `timeout` on a `[[test_when]]` entry. An unknown stage or reader
//! name is an error at its line.
//!
//! A duration (#4606) is one string form, a whole number and `s`, `m` or `h` (`"30m"`), read by
//! the parser `[queue] give_back_slot_after` uses. `timeout`, in `[stages]`, on a `[commands]`
//! command and on a `[[test_when]]` entry, takes one from `"1s"` to `"24h"`, or a bare whole
//! number of seconds, which is no old name. `[flaky] budget` takes one from `"0s"` to `"24h"`;
//! its old name `budget_secs` takes a whole number of seconds.
//!
//! `[commands] device_paths` (#4594): the relative globs of the code the `device` commands
//! cover, so the device stage covers no other code ([`super::verify_run::memo::covers`]).
//! Non-empty, relative, no blank entry; without a `device` command it is a whole-file error.
//!
//! `run_early` on a `[[test_when]]` entry (#4470), mode-neutral: the smaller command
//! `ticket-to-pr`'s first verify runs in place of `run`. Only with `stage = "device"`; blank, on
//! another stage or in a `[commands]` command it is an error at its line.
//!
//! `checks_after_review` (#4367), mode-neutral: `"full"` (the default) or `"quick"`, what
//! verifies a review fix and the head a base merge made ([`AfterReview`]). Whether the repo's CI
//! can stand in for the full tests needs other files, so `conductor_core::pipeline::after_review` checks that.
//!
//! `script_tests_before_pr` (#4773), mode-neutral: `"affected"` (the default) or `"near"`, which
//! pipeline script tests `ticket-to-pr`'s first verify runs before the PR opens
//! ([`ScriptTestsBeforePr`]). `"near"` needs `checks_after_review = "quick"`, a rule
//! `conductor_core::pipeline::after_review` checks.
//!
//! Renamed settings (#4605): `after_review` is the old name of `checks_after_review`, `[review]
//! code = "all-except"` / `"listed"` of `files_are_code = "unless-listed"` / `"if-listed"`, and
//! `[review] detect_diff = "full"` / `"scope"` of `pick_reviewers_from = "full-diff"` /
//! `"review-scope"`. The parser matches only the new names: each key goes through
//! [`super::setting_names`] first. An old key takes only the old values and a new key only the
//! new ones, a setting under both names is an error at the second, and the values are stored, and
//! printed by `--format sh` and `--format json`, as the old ones, so that an older pipeline base
//! reads them as before.
//!
//! The file's JSON Schema (#4425, `conductor pipeline schema verify`) comes from the types in
//! [`schema_model`], not from this parser. A new key goes in `schema_model.rs` too, and in the
//! all-keys fixture of `settings_schema`.
//!
//! TOML syntax errors (an unclosed array, a duplicate key or table, an unquoted value) carry
//! the `toml` crate's message and the line it reports, which for an unclosed array is where
//! the parser noticed rather than where the array opened.

use std::fmt;
use std::path::Path;

use serde::de::{Deserialize, Deserializer, MapAccess, SeqAccess, Visitor};
use serde::Serialize;
use toml::Spanned;

use super::setting_names::{self, Rename, SettingsFile};
use conductor_base::text_util::parse_duration;

pub mod schema_model;

/// The config file, relative to the repo or worktree root.
pub const VERIFY_CONFIG_PATH: &str = ".conductor/verify.toml";

/// A config error: `file:line: message`, or `file: message` for a whole-file rule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifyConfigError {
    pub file: String,
    pub line: Option<usize>,
    pub message: String,
}

impl fmt::Display for VerifyConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.line {
            Some(line) => write!(f, "{}:{}: {}", self.file, line, self.message),
            None => write!(f, "{}: {}", self.file, self.message),
        }
    }
}

impl std::error::Error for VerifyConfigError {}

/// A table key with its array of strings, in document order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct KeyList {
    pub key: String,
    pub values: Vec<String>,
}

/// `[prebuild]`; empty strings and no crates when absent.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct PrebuildSettings {
    pub command: String,
    pub creates: String,
    pub requires_tool: String,
    pub crates: Vec<String>,
}

/// `[review]`, with the defaults applied.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ReviewSettings {
    /// `None` when the key is absent (the script's default list), `Some(vec![])` for an
    /// empty array (no extensions count as code).
    pub code_extensions: Option<Vec<String>>,
    pub code_names: Option<Vec<String>>,
    /// `[review] pick_reviewers_from`, stored as its old value (#4605): `full` (`full-diff`) or
    /// `scope` (`review-scope`).
    pub detect_diff: String,
    /// `[review] files_are_code`, stored as its old value (#4605): `listed` (`if-listed`) or
    /// `all-except` (`unless-listed`).
    pub code: String,
    pub not_code_extensions: Vec<String>,
    pub not_code_globs: Vec<String>,
    pub include_conductor: bool,
}

impl Default for ReviewSettings {
    fn default() -> Self {
        Self {
            code_extensions: None,
            code_names: None,
            detect_diff: "scope".to_string(),
            code: "listed".to_string(),
            not_code_extensions: Vec::new(),
            not_code_globs: Vec::new(),
            include_conductor: false,
        }
    }
}

/// A stage of verify (#4114): the checks that run together and keep one result. Each of
/// verify's checks belongs to exactly one (`verify_plan::stage_of`).
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, serde::Deserialize,
)]
#[serde(rename_all = "lowercase")]
pub enum Stage {
    /// fmt and clippy, or the `lint` commands.
    Lint,
    /// The build, the test targets' compile, pending snapshots and workflow validation.
    Build,
    /// The tests, the flaky rerun, the script tests, the smokes and `[[test_when]]` suites.
    Test,
    /// The `device` commands and `[[test_when]]` entries with `stage = "device"`: checks that
    /// need something scarce, such as a simulator.
    Device,
}

impl Stage {
    /// Every stage, in declaration order.
    pub const ALL: [Stage; 4] = [Stage::Lint, Stage::Build, Stage::Test, Stage::Device];

    pub fn as_str(self) -> &'static str {
        match self {
            Stage::Lint => "lint",
            Stage::Build => "build",
            Stage::Test => "test",
            Stage::Device => "device",
        }
    }

    pub fn parse(s: &str) -> Option<Stage> {
        Stage::ALL.into_iter().find(|st| st.as_str() == s)
    }
}

impl fmt::Display for Stage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The default `[stages] order`, chosen by measurement (#4114, docs/design/verify-stages.md):
/// clippy after the build was the faster total, cold and warm together.
pub const DEFAULT_STAGE_ORDER: [Stage; 4] = [Stage::Build, Stage::Lint, Stage::Test, Stage::Device];

/// How verify reads a command's output (#4114).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ReaderKind {
    /// cargo-nextest's statuses, `Summary` line, LEAK lines and panics.
    Nextest,
    /// rustc and clippy `error:` headers with their locations.
    Cargo,
    /// The exit code, the error-like lines and the failing test names a runner printed.
    ExitCode,
}

impl ReaderKind {
    pub fn as_str(self) -> &'static str {
        match self {
            ReaderKind::Nextest => "nextest",
            ReaderKind::Cargo => "cargo",
            ReaderKind::ExitCode => "exit-code",
        }
    }

    pub fn parse(s: &str) -> Option<ReaderKind> {
        [ReaderKind::Nextest, ReaderKind::Cargo, ReaderKind::ExitCode]
            .into_iter()
            .find(|r| r.as_str() == s)
    }
}

/// The `reader` and `timeout` of one `[commands]` command written as an inline table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CommandOption {
    /// `build`, `test`, `lint` or `device`.
    pub kind: String,
    /// The command's index in its list (0 for `build`).
    pub index: usize,
    pub reader: Option<ReaderKind>,
    /// Seconds.
    pub timeout: Option<u64>,
}

/// `[commands]` (#3625); its presence, even empty, is command mode.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct CommandSettings {
    pub build: String,
    pub test: Vec<String>,
    pub lint: Vec<String>,
    pub fix: Vec<String>,
    /// Commands of the `device` stage (#4114), like `test`.
    pub device: Vec<String>,
    /// `device_paths` (#4594): globs of the code the `device` commands cover. Empty: all code.
    pub device_paths: Vec<String>,
    /// The `reader` and `timeout` of the commands written as inline tables; a command written
    /// as a string has none.
    pub options: Vec<CommandOption>,
}

impl CommandSettings {
    /// `device` has a non-empty command: the one test of "this repo runs device suites".
    pub fn has_device(&self) -> bool {
        self.device.iter().any(|d| !d.is_empty())
    }

    /// The reader and timeout set on command `index` of `kind`.
    pub fn option(&self, kind: &str, index: usize) -> (Option<ReaderKind>, Option<u64>) {
        self.options
            .iter()
            .find(|o| o.kind == kind && o.index == index)
            .map_or((None, None), |o| (o.reader, o.timeout))
    }
}

/// `[stages]` (#4114).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StageSettings {
    /// The order a run without `--stage` takes, and `--summary` merges in.
    pub order: Vec<Stage>,
    /// The default time limit of every command, in seconds; `None`: no limit.
    pub timeout: Option<u64>,
}

impl Default for StageSettings {
    fn default() -> Self {
        Self {
            order: DEFAULT_STAGE_ORDER.to_vec(),
            timeout: None,
        }
    }
}

/// `[flaky]` (#4114): the rerun of the tests a change adds or changes (#3485).
/// `VERIFY_RERUNS`, `VERIFY_RERUN_MAX_TESTS` and `VERIFY_RERUN_BUDGET` win over these.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FlakySettings {
    pub enabled: bool,
    pub reruns: u32,
    pub max_tests: u32,
    /// `budget` (`budget_secs` under its old name), in seconds: no new rerun starts after it.
    pub budget_secs: u64,
}

impl Default for FlakySettings {
    fn default() -> Self {
        Self {
            enabled: true,
            reruns: 5,
            max_tests: 50,
            budget_secs: 120,
        }
    }
}

/// `[output]` (#4114): the size of verify's result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OutputSettings {
    /// The FAIL part of the context is cut to this many characters.
    pub context_chars: usize,
    /// `failures` lists at most this many entries (`failure_count` has them all).
    pub max_failures: usize,
}

impl Default for OutputSettings {
    fn default() -> Self {
        Self {
            context_chars: 6000,
            max_failures: 200,
        }
    }
}

/// `[fix]` (#3990): what the fix-verify agent may run. Mode-neutral: it works with and
/// without `[commands]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FixSettings {
    /// Whether fix-verify runs the build, lint or single-test command that reproduces each
    /// failure it fixed. Default true.
    pub run_checks: bool,
}

impl Default for FixSettings {
    fn default() -> Self {
        Self { run_checks: true }
    }
}

/// `after_review` (#4367): what runs on the machine after a review fix and after a base merge.
/// Mode-neutral, but a repo with `[commands]` gets the full verify after a review fix anyway.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum AfterReview {
    /// The full verify, as after any change.
    #[default]
    Full,
    /// A quick check, and the full tests in CI. The machine runs what CI's report lacks before
    /// the review's approval and before the merge.
    Quick,
}

impl AfterReview {
    pub fn as_str(self) -> &'static str {
        match self {
            AfterReview::Full => "full",
            AfterReview::Quick => "quick",
        }
    }
}

/// `script_tests_before_pr` (#4773): which pipeline script tests `ticket-to-pr`'s first verify,
/// its fix rounds included, runs before the PR opens. Mode-neutral.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ScriptTestsBeforePr {
    /// Every file the change can affect, as any verify.
    #[default]
    Affected,
    /// Only the files nearest to the change; CI runs the rest.
    Near,
}

impl ScriptTestsBeforePr {
    pub fn as_str(self) -> &'static str {
        match self {
            ScriptTestsBeforePr::Affected => "affected",
            ScriptTestsBeforePr::Near => "near",
        }
    }
}

/// `[acceptance]` (#4194): settings of the verify-acceptance agent. Mode-neutral: it works
/// with and without `[commands]`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct AcceptanceSettings {
    /// Build-output paths, relative to the repo root and without a trailing slash, that the
    /// agent copies from this worktree into a probe worktree before the probe's first build.
    /// Empty when absent: a probe builds from nothing.
    pub probe_copy: Vec<String>,
}

/// One `[[test_when]]` entry (#3785): a command verify runs, up to `repeat` times, when the
/// PR changes a path matching one of `paths`. Mode-neutral: it works with and without
/// `[commands]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TestWhen {
    /// `**`-style globs on the repo-relative path.
    pub paths: Vec<String>,
    pub run: String,
    /// 1 to 100; default 1.
    pub repeat: u32,
    /// The stage it runs in (#4114): `test` (the default) or `device`.
    pub stage: Stage,
    /// How its output is read; `None`: by exit code.
    pub reader: Option<ReaderKind>,
    /// Its time limit in seconds; `None`: `[stages] timeout`.
    pub timeout: Option<u64>,
    /// The early device check (#4470): the command `ticket-to-pr`'s first verify runs in place
    /// of `run`. Only with `stage = "device"`; `None` when absent.
    pub run_early: Option<String>,
}

/// The largest `repeat` accepted, to catch typos such as `1000`.
pub const TEST_WHEN_MAX_REPEAT: i64 = 100;

/// The largest time limit accepted, in seconds (a day), to catch typos.
pub const MAX_SECONDS: i64 = 86_400;

/// A whole number of seconds as a duration in its largest exact unit: `"24h"`, `"30m"`, `"1s"`,
/// `"0s"`.
fn fmt_secs(secs: u64) -> String {
    match secs {
        0 => "0s".to_string(),
        s if s % 3600 == 0 => format!("{}h", s / 3600),
        s if s % 60 == 0 => format!("{}m", s / 60),
        s => format!("{s}s"),
    }
}

/// One `[[test_pattern]]` entry (#3986): a test declaration review-pr's detect-removed-tests
/// step recognises, in addition to the built-in Rust, Swift and JS/TS ones, in the files
/// matching one of `paths`. Mode-neutral. `conductor pipeline removed-tests` reads it from the
/// base branch's verify.toml, never the PR's.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TestPattern {
    /// `**`-style globs on the repo-relative path, as in `[[test_when]]`.
    pub paths: Vec<String>,
    /// A one-line regex (`regex_lite` syntax) whose first capture group is the test name.
    pub pattern: String,
}

/// A `[path_tests]` entry (#4204): a changed path under `key` runs only the tests each
/// crate's nextest filter expression selects, without clippy, when nothing else selects that
/// crate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PathTests {
    /// The path, without its trailing slash.
    pub key: String,
    /// `(crate, nextest filter expression)`, in document order.
    pub filters: Vec<(String, String)>,
}

/// A loaded `verify.toml` with the defaults applied.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct VerifyConfig {
    /// The file read, as given; empty when there is none.
    pub config_file: String,
    /// The conductor command, word-split. Default `["conductor"]`.
    pub conductor: Vec<String>,
    /// `crates`, `None` when absent (every workspace member).
    pub crates: Option<Vec<String>>,
    pub clippy_args: Vec<String>,
    /// The templates directory without a trailing slash, may be empty.
    pub templates: String,
    pub prebuild: PrebuildSettings,
    pub features: Vec<KeyList>,
    pub smoke_inputs: Vec<KeyList>,
    /// Keys without a trailing slash.
    pub path_crates: Vec<KeyList>,
    /// `[path_tests]` (#4204), in document order, keys without a trailing slash. Not in
    /// `to_shell`: only the Rust runner reads it.
    pub path_tests: Vec<PathTests>,
    pub review: ReviewSettings,
    pub commands: Option<CommandSettings>,
    /// `[[test_when]]`, in document order. verify.sh reads them from the plan
    /// (`verify_plan::TestWhenPlan`), not from `to_shell`.
    pub test_when: Vec<TestWhen>,
    pub fix: FixSettings,
    /// `[[test_pattern]]`, in document order.
    pub test_patterns: Vec<TestPattern>,
    pub acceptance: AcceptanceSettings,
    pub stages: StageSettings,
    pub flaky: FlakySettings,
    pub output: OutputSettings,
    pub after_review: AfterReview,
    pub script_tests_before_pr: ScriptTestsBeforePr,
}

impl Default for VerifyConfig {
    fn default() -> Self {
        Self {
            config_file: String::new(),
            conductor: vec!["conductor".to_string()],
            crates: None,
            clippy_args: Vec::new(),
            templates: String::new(),
            prebuild: PrebuildSettings::default(),
            features: Vec::new(),
            smoke_inputs: Vec::new(),
            path_crates: Vec::new(),
            path_tests: Vec::new(),
            review: ReviewSettings::default(),
            commands: None,
            test_when: Vec::new(),
            fix: FixSettings::default(),
            test_patterns: Vec::new(),
            acceptance: AcceptanceSettings::default(),
            stages: StageSettings::default(),
            flaky: FlakySettings::default(),
            output: OutputSettings::default(),
            after_review: AfterReview::default(),
            script_tests_before_pr: ScriptTestsBeforePr::default(),
        }
    }
}

/// Load `path`, naming it `display` in errors and in `config_file`. A missing file is the
/// defaults, with an empty `config_file`.
pub fn load_verify_config(
    path: &Path,
    display: &str,
) -> std::result::Result<VerifyConfig, VerifyConfigError> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(VerifyConfig::default()),
        Err(e) => {
            return Err(VerifyConfigError {
                file: display.to_string(),
                line: None,
                message: format!("could not read the file: {e}"),
            })
        }
    };
    parse_verify_config(&text, display)
}

/// Parse and validate the text of a `verify.toml` named `file`.
pub fn parse_verify_config(
    text: &str,
    file: &str,
) -> std::result::Result<VerifyConfig, VerifyConfigError> {
    let src = Src { text, file };
    let root: Raw = toml::from_str(text).map_err(|e| src.toml_err(&e))?;
    let Raw::Table(entries) = root else {
        return Err(src.err("the file must be a TOML table"));
    };
    let mut b = Builder {
        src: &src,
        cfg: VerifyConfig {
            config_file: file.to_string(),
            ..VerifyConfig::default()
        },
        conductor: None,
        cargo_only: None,
        have_prebuild: false,
        not_code_key: None,
        renamed: Vec::new(),
        path_crate_lines: Vec::new(),
        path_test_lines: Vec::new(),
    };
    for (key, value) in entries {
        b.top_entry(key, value)?;
    }
    b.finish()
}

impl VerifyConfig {
    /// Warnings about settings that parse but don't do everything they say, for
    /// `conductor pipeline verify-config` to print on stderr. Today one: a `[stages] order`
    /// other than the default, which the pipeline base's verify.wf can't follow (#4115).
    pub fn warnings(&self, file: &str) -> Vec<String> {
        let mut out = Vec::new();
        if self.stages.order != DEFAULT_STAGE_ORDER {
            let names = |order: &[Stage]| {
                order
                    .iter()
                    .map(|s| s.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            out.push(format!(
                "{file}: [stages] order is {}, but verify.wf's stage loop uses the default order \
                 ({}): a workflow can't take its step order from verify.toml. The order applies to \
                 a run of `conductor pipeline verify` without --stage, such as merge-prepared's \
                 verify",
                names(&self.stages.order),
                names(&DEFAULT_STAGE_ORDER),
            ));
        }
        out
    }

    /// The `VC_*` assignments `vc_load` sets, one per line, every value single-quoted.
    /// Newline lists are one quoted literal with real newlines; `VC_CONDUCTOR` and
    /// `VC_CLIPPY_ARGS` are arrays. `VC_CRATES` is empty (`vc_resolve_crates` sets it), and
    /// `_VC_CFG_CRATES` / `_VC_CFG_CRATES_SET` carry `crates` to it. `[[test_when]]` has no
    /// variable: verify.sh reads the entries, already matched, from `verify-plan`.
    /// `VC_TEST_PATTERNS` lists `[[test_pattern]]` as `path<TAB>pattern` lines, one per glob.
    /// `VC_ACCEPTANCE_PROBE_COPY` lists `[acceptance] probe_copy`, one path per line.
    /// `VC_AFTER_REVIEW` is `full` or `quick`, `VC_SCRIPT_TESTS_BEFORE_PR` `affected` or `near`.
    pub fn to_shell(&self) -> String {
        let flag = |b: bool| String::from(if b { "1" } else { "0" });
        let pairs = |lists: &[KeyList]| {
            lists
                .iter()
                .flat_map(|l| l.values.iter().map(move |v| format!("{}\t{}", l.key, v)))
                .collect::<Vec<_>>()
                .join("\n")
        };
        let empty = Vec::new();
        let commands = self.commands.as_ref();
        let cmd_list =
            |f: fn(&CommandSettings) -> &Vec<String>| commands.map(f).unwrap_or(&empty).join("\n");
        let scalars: Vec<(&str, String)> = vec![
            ("VC_CONFIG_FILE", self.config_file.clone()),
            ("VC_TEMPLATES", self.templates.clone()),
            ("VC_PREBUILD_COMMAND", self.prebuild.command.clone()),
            ("VC_PREBUILD_CREATES", self.prebuild.creates.clone()),
            ("VC_PREBUILD_TOOL", self.prebuild.requires_tool.clone()),
            ("VC_PREBUILD_CRATES", self.prebuild.crates.join("\n")),
            ("VC_FEATURES", pairs(&self.features)),
            ("VC_SMOKE_INPUTS", pairs(&self.smoke_inputs)),
            ("VC_PATH_CRATES", pairs(&self.path_crates)),
            (
                "VC_REVIEW_CODE_EXTENSIONS",
                self.review
                    .code_extensions
                    .as_deref()
                    .unwrap_or_default()
                    .join("\n"),
            ),
            (
                "VC_REVIEW_CODE_EXTENSIONS_SET",
                flag(self.review.code_extensions.is_some()),
            ),
            (
                "VC_REVIEW_CODE_NAMES",
                self.review
                    .code_names
                    .as_deref()
                    .unwrap_or_default()
                    .join("\n"),
            ),
            (
                "VC_REVIEW_CODE_NAMES_SET",
                flag(self.review.code_names.is_some()),
            ),
            ("VC_REVIEW_DETECT_DIFF", self.review.detect_diff.clone()),
            ("VC_REVIEW_CODE_MODE", self.review.code.clone()),
            (
                "VC_REVIEW_NOT_CODE_EXTENSIONS",
                self.review.not_code_extensions.join("\n"),
            ),
            (
                "VC_REVIEW_NOT_CODE_GLOBS",
                self.review.not_code_globs.join("\n"),
            ),
            (
                "VC_REVIEW_INCLUDE_CONDUCTOR",
                flag(self.review.include_conductor),
            ),
            ("VC_CRATES", String::new()),
            ("VC_COMMAND_MODE", flag(commands.is_some())),
            (
                "VC_CMD_BUILD",
                commands.map(|c| c.build.clone()).unwrap_or_default(),
            ),
            ("VC_CMD_TEST", cmd_list(|c| &c.test)),
            ("VC_CMD_LINT", cmd_list(|c| &c.lint)),
            ("VC_CMD_FIX", cmd_list(|c| &c.fix)),
            ("VC_FIX_RUN_CHECKS", flag(self.fix.run_checks)),
            (
                "VC_ACCEPTANCE_PROBE_COPY",
                self.acceptance.probe_copy.join("\n"),
            ),
            (
                "VC_TEST_PATTERNS",
                self.test_patterns
                    .iter()
                    .flat_map(|t| t.paths.iter().map(move |p| format!("{p}\t{}", t.pattern)))
                    .collect::<Vec<_>>()
                    .join("\n"),
            ),
            ("VC_AFTER_REVIEW", self.after_review.as_str().to_string()),
            (
                "VC_SCRIPT_TESTS_BEFORE_PR",
                self.script_tests_before_pr.as_str().to_string(),
            ),
            (
                "_VC_CFG_CRATES",
                self.crates.as_deref().unwrap_or_default().join("\n"),
            ),
            ("_VC_CFG_CRATES_SET", flag(self.crates.is_some())),
        ];
        let mut out = String::new();
        let array = |name: &str, values: &[String]| {
            let quoted: Vec<String> = values.iter().map(|v| shell_quote(v)).collect();
            format!("{name}=({})\n", quoted.join(" "))
        };
        out.push_str(&array("VC_CONDUCTOR", &self.conductor));
        out.push_str(&array("VC_CLIPPY_ARGS", &self.clippy_args));
        for (name, value) in scalars {
            out.push_str(&format!("{name}={}\n", shell_quote(&value)));
        }
        out
    }

    /// The Markdown list of the commands the fix-verify agent may run once after its edits
    /// (#3990), byte for byte what `vc_fix_checks` in lib-verify-config.sh prints, without the
    /// trailing newline: one bullet per kind of failure, the narrowest command that reproduces
    /// it. Empty when `[fix] run_checks = false`. fmt, `[[test_when]]` suites, the `device`
    /// commands, validation and smokes are never listed.
    pub fn fix_checks_markdown(&self) -> String {
        if !self.fix.run_checks {
            return String::new();
        }
        let mut lines: Vec<String> = Vec::new();
        if let Some(c) = &self.commands {
            if !c.build.is_empty() {
                lines.push(format!("- Compile error: `{}`", c.build));
            }
            for cmd in c.lint.iter().filter(|c| !c.is_empty()) {
                lines.push(format!(
                    "- Lint error: `{cmd}` (limit it to the changed files where the tool allows it)"
                ));
            }
            for cmd in c.test.iter().filter(|c| !c.is_empty()) {
                lines.push(format!(
                    "- Failing test: `{cmd}`, narrowed to that one test (skip it when the runner can't select one)"
                ));
            }
            return lines.join("\n");
        }
        let args: String = self
            .clippy_args
            .iter()
            .map(|a| format!(" {}", bash_printf_q(a)))
            .collect();
        lines.push("- Compile error: `cargo build`".to_string());
        lines.push(format!(
            "- Clippy error: `cargo clippy -p <crate> --all-targets{args} -- -D warnings`, for the crate the error is in"
        ));
        lines.push(
            "- Failing test: `cargo nextest run -p <crate> <features> <test name>`, with `<features>` the crate's line below (none when it has no line)"
                .to_string(),
        );
        let mut seen: Vec<&str> = Vec::new();
        for l in &self.features {
            if l.key.is_empty() || l.values.is_empty() || seen.contains(&l.key.as_str()) {
                continue;
            }
            seen.push(&l.key);
            lines.push(format!(
                "  - {}: `{}`",
                l.key,
                self.features_args(&l.key).join(" ")
            ));
        }
        lines.join("\n")
    }

    /// `["--features", "a,b"]` for `krate` (every `[features]` entry of it, in order), or
    /// nothing: the arguments `vc_features` gives cargo.
    pub fn features_args(&self, krate: &str) -> Vec<String> {
        let list: Vec<&str> = self
            .features
            .iter()
            .filter(|l| l.key == krate)
            .flat_map(|l| l.values.iter().map(String::as_str))
            .collect();
        if list.is_empty() {
            Vec::new()
        } else {
            vec!["--features".to_string(), list.join(",")]
        }
    }

    /// `["--features", "a/x,a/y,b/z"]`: every `[features]` entry, each feature written
    /// `<crate>/<feature>`, each once in document order, or nothing (#4205). The workspace-wide
    /// test calls (`test targets compile`, the snapshot run, nextest and the flaky reruns) all
    /// pass exactly this, so they resolve features alike and reuse one build. A feature named
    /// for one crate is then on while the other crates' tests build too (feature unification).
    pub fn workspace_features_args(&self) -> Vec<String> {
        let mut list: Vec<String> = Vec::new();
        for l in &self.features {
            if l.key.is_empty() {
                continue;
            }
            for f in &l.values {
                // A value already naming a package (`b/c`) stays as written.
                let item = if f.contains('/') {
                    f.clone()
                } else {
                    format!("{}/{f}", l.key)
                };
                if !list.contains(&item) {
                    list.push(item);
                }
            }
        }
        if list.is_empty() {
            Vec::new()
        } else {
            vec!["--features".to_string(), list.join(",")]
        }
    }
}

/// `s` quoted as bash's `printf %q` quotes it, for the plain words verify.toml allows (no
/// control characters): unchanged when every character is safe, else each unsafe one
/// backslash-escaped; `''` for an empty string.
pub fn bash_printf_q(s: &str) -> String {
    if s.is_empty() {
        return "''".to_string();
    }
    let mut out = String::new();
    for c in s.chars() {
        if !(c.is_ascii_alphanumeric() || "_./:=,+@%^-".contains(c) || !c.is_ascii()) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// `s` as one single-quoted shell word (`'` written as `'\''`).
pub fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

// --- the raw tree ------------------------------------------------------------------------

/// A TOML value as deserialized, with the span of every table key and array element.
#[derive(Debug)]
enum Raw {
    Str(String),
    Bool(bool),
    /// An integer (`repeat`).
    Int(i64),
    Array(Vec<Spanned<Raw>>),
    Table(Vec<(Spanned<String>, Raw)>),
    /// A float, an integer too large for i64 or a date-time: never valid here.
    Other,
}

impl<'de> Deserialize<'de> for Raw {
    fn deserialize<D: Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        d.deserialize_any(RawVisitor)
    }
}

struct RawVisitor;

impl<'de> Visitor<'de> for RawVisitor {
    type Value = Raw;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a TOML value")
    }

    fn visit_str<E>(self, v: &str) -> std::result::Result<Raw, E> {
        Ok(Raw::Str(v.to_owned()))
    }

    fn visit_string<E>(self, v: String) -> std::result::Result<Raw, E> {
        Ok(Raw::Str(v))
    }

    fn visit_bool<E>(self, v: bool) -> std::result::Result<Raw, E> {
        Ok(Raw::Bool(v))
    }

    fn visit_i64<E>(self, v: i64) -> std::result::Result<Raw, E> {
        Ok(Raw::Int(v))
    }

    fn visit_u64<E>(self, v: u64) -> std::result::Result<Raw, E> {
        Ok(i64::try_from(v).map_or(Raw::Other, Raw::Int))
    }

    fn visit_f64<E>(self, _: f64) -> std::result::Result<Raw, E> {
        Ok(Raw::Other)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> std::result::Result<Raw, A::Error> {
        let mut items = Vec::new();
        while let Some(item) = seq.next_element::<Spanned<Raw>>()? {
            items.push(item);
        }
        Ok(Raw::Array(items))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> std::result::Result<Raw, A::Error> {
        let mut entries = Vec::new();
        while let Some(entry) = map.next_entry::<Spanned<String>, Raw>()? {
            entries.push(entry);
        }
        Ok(Raw::Table(entries))
    }
}

// --- validation --------------------------------------------------------------------------

struct Src<'a> {
    text: &'a str,
    file: &'a str,
}

impl Src<'_> {
    /// The 1-based line of byte `offset`.
    fn line(&self, offset: usize) -> usize {
        let end = offset.min(self.text.len());
        self.text.as_bytes()[..end]
            .iter()
            .filter(|b| **b == b'\n')
            .count()
            + 1
    }

    fn err_at(&self, offset: usize, message: impl Into<String>) -> VerifyConfigError {
        VerifyConfigError {
            file: self.file.to_string(),
            line: Some(self.line(offset)),
            message: message.into(),
        }
    }

    fn err(&self, message: impl Into<String>) -> VerifyConfigError {
        VerifyConfigError {
            file: self.file.to_string(),
            line: None,
            message: message.into(),
        }
    }

    /// A `toml` error on one line: its message lines joined with `; `.
    fn toml_err(&self, e: &toml::de::Error) -> VerifyConfigError {
        let message = e
            .message()
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect::<Vec<_>>()
            .join("; ");
        VerifyConfigError {
            file: self.file.to_string(),
            line: e.span().map(|s| self.line(s.start)),
            message,
        }
    }
}

type R<T> = std::result::Result<T, VerifyConfigError>;

/// A string with the byte offset of its line.
type Located = (String, usize);

struct Builder<'a> {
    src: &'a Src<'a>,
    cfg: VerifyConfig,
    /// `conductor` as written, when present.
    conductor: Option<String>,
    /// The first cargo-only key or table in document order (`crates`, `[features]`, …).
    cargo_only: Option<String>,
    have_prebuild: bool,
    /// The first `[review]` deny-list key present.
    not_code_key: Option<String>,
    /// The renamed settings seen so far (#4605), and whether under the old name.
    renamed: Vec<(&'static Rename, bool)>,
    /// Every `[path_crates]` entry: (path without its trailing slash, crate, offset).
    path_crate_lines: Vec<(String, String, usize)>,
    /// Every `[path_tests]` crate: (path without its trailing slash, crate, offset).
    path_test_lines: Vec<(String, String, usize)>,
}

const TABLES: &[&str] = &[
    "prebuild",
    "features",
    "smoke_inputs",
    "path_crates",
    "path_tests",
    "review",
    "commands",
    "fix",
    "acceptance",
    "stages",
    "flaky",
    "output",
];

impl Builder<'_> {
    /// The rename (#4605) of the key `name` of `table`, the root when empty, and whether `name` is
    /// its old name. The second key of a setting written under both names is an error naming both.
    fn rename(
        &mut self,
        table: &[&str],
        name: &str,
        at: usize,
    ) -> R<Option<(&'static Rename, bool)>> {
        let Some((r, old)) = setting_names::find(SettingsFile::Verify, table, name) else {
            return Ok(None);
        };
        if self
            .renamed
            .iter()
            .any(|(seen, was_old)| *seen == r && *was_old != old)
        {
            return Err(self.src.err_at(at, r.both_names_message(None)));
        }
        self.renamed.push((r, old));
        Ok(Some((r, old)))
    }

    fn top_entry(&mut self, key: Spanned<String>, value: Raw) -> R<()> {
        let at = key.span().start;
        let name = key.into_inner();
        let renamed = self.rename(&[], &name, at)?;
        match renamed.map_or(name.as_str(), |(r, _)| r.new) {
            "conductor" => {
                self.conductor = Some(self.scalar("top", &name, value, at)?);
            }
            "templates" => {
                let s = self.scalar("top", &name, value, at)?;
                self.cfg.templates = s.strip_suffix('/').unwrap_or(&s).to_string();
            }
            "crates" | "clippy_args" => {
                let values = self.list("top", &name, value, at)?;
                self.cargo_only.get_or_insert_with(|| name.clone());
                if name == "crates" {
                    self.cfg.crates = Some(values);
                } else {
                    self.cfg.clippy_args = values;
                }
            }
            "checks_after_review" => {
                self.cfg.after_review = match self.scalar("top", &name, value, at)?.as_str() {
                    "full" => AfterReview::Full,
                    "quick" => AfterReview::Quick,
                    other => {
                        return Err(self.src.err_at(
                            at,
                            format!("{name} must be \"full\" or \"quick\", got `{other}`"),
                        ))
                    }
                };
            }
            "script_tests_before_pr" => {
                let value = self.scalar("top", &name, value, at)?;
                self.cfg.script_tests_before_pr = match value.as_str() {
                    "affected" => ScriptTestsBeforePr::Affected,
                    "near" => ScriptTestsBeforePr::Near,
                    other => {
                        return Err(self.src.err_at(
                            at,
                            format!("{name} must be \"affected\" or \"near\", got `{other}`"),
                        ))
                    }
                };
            }
            "test_when" => self.test_when(value, at)?,
            "test_pattern" => self.test_pattern(value, at)?,
            t if TABLES.contains(&t) => {
                let Raw::Table(entries) = value else {
                    return Err(self
                        .src
                        .err_at(at, format!("`{name}` must be a [{name}] table")));
                };
                if matches!(t, "prebuild" | "features" | "path_crates" | "path_tests") {
                    self.cargo_only.get_or_insert_with(|| format!("[{name}]"));
                }
                match t {
                    "prebuild" => self.prebuild(entries)?,
                    "review" => self.review(entries)?,
                    "commands" => self.commands(entries)?,
                    "fix" => self.fix(entries)?,
                    "acceptance" => self.acceptance(entries)?,
                    "stages" => self.stages(entries)?,
                    "flaky" => self.flaky(entries)?,
                    "output" => self.output(entries)?,
                    "path_tests" => self.path_tests(entries)?,
                    _ => self.key_lists(t, entries)?,
                }
            }
            _ => {
                let message = match value {
                    Raw::Table(_) => format!("unknown table [{name}]"),
                    _ => format!("unknown key `{name}`"),
                };
                return Err(self.src.err_at(at, message));
            }
        }
        Ok(())
    }

    fn prebuild(&mut self, entries: Vec<(Spanned<String>, Raw)>) -> R<()> {
        for (key, value) in entries {
            let at = key.span().start;
            let name = key.into_inner();
            self.have_prebuild = true;
            match name.as_str() {
                "command" => {
                    self.cfg.prebuild.command = self.scalar("prebuild", &name, value, at)?
                }
                "creates" => {
                    self.cfg.prebuild.creates = self.scalar("prebuild", &name, value, at)?
                }
                "requires_tool" => {
                    self.cfg.prebuild.requires_tool = self.scalar("prebuild", &name, value, at)?
                }
                "crates" => self.cfg.prebuild.crates = self.list("prebuild", &name, value, at)?,
                _ => return Err(self.unknown_key(at, &name, "prebuild")),
            }
        }
        Ok(())
    }

    fn review(&mut self, entries: Vec<(Spanned<String>, Raw)>) -> R<()> {
        for (key, value) in entries {
            let at = key.span().start;
            let name = key.into_inner();
            let renamed = self.rename(&["review"], &name, at)?;
            match renamed.map_or(name.as_str(), |(r, _)| r.new) {
                "pick_reviewers_from" => {
                    self.cfg.review.detect_diff = self.renamed_value(renamed, &name, value, at)?
                }
                "files_are_code" => {
                    self.cfg.review.code = self.renamed_value(renamed, &name, value, at)?
                }
                "code_extensions" => {
                    self.cfg.review.code_extensions = Some(self.list("review", &name, value, at)?)
                }
                "code_names" => {
                    self.cfg.review.code_names = Some(self.list("review", &name, value, at)?)
                }
                "not_code_extensions" | "not_code_globs" => {
                    let values = self.list("review", &name, value, at)?;
                    if name == "not_code_extensions" {
                        self.cfg.review.not_code_extensions = values;
                    } else {
                        self.cfg.review.not_code_globs = values;
                    }
                    self.not_code_key.get_or_insert_with(|| name.clone());
                }
                "include_conductor" => match value {
                    Raw::Bool(b) => self.cfg.review.include_conductor = b,
                    _ => {
                        return Err(self
                            .src
                            .err_at(at, format!("`{name}` must be true or false (unquoted)")))
                    }
                },
                _ => return Err(self.unknown_key(at, &name, "review")),
            }
        }
        Ok(())
    }

    fn commands(&mut self, entries: Vec<(Spanned<String>, Raw)>) -> R<()> {
        let mut c = CommandSettings::default();
        for (key, value) in entries {
            let at = key.span().start;
            let name = key.into_inner();
            match name.as_str() {
                "build" => {
                    if matches!(value, Raw::Array(_)) {
                        return Err(self.src.err_at(at, "`build` must be a string"));
                    }
                    let (run, option) = self.command_entry(&name, value, at)?;
                    c.build = run;
                    c.options.retain(|o| o.kind != "build");
                    if let Some((reader, timeout)) = option {
                        c.options.push(CommandOption {
                            kind: name.clone(),
                            index: 0,
                            reader,
                            timeout,
                        });
                    }
                }
                "test" | "lint" | "device" => {
                    let Raw::Array(items) = value else {
                        return Err(self.src.err_at(
                            at,
                            format!(
                                "`{name}` must be an array of commands, each a string or an inline table {{ run, reader, timeout }}"
                            ),
                        ));
                    };
                    let mut runs = Vec::new();
                    c.options.retain(|o| o.kind != name);
                    for (index, item) in items.into_iter().enumerate() {
                        let off = item.span().start;
                        let (run, option) = self.command_entry(&name, item.into_inner(), off)?;
                        runs.push(run);
                        if let Some((reader, timeout)) = option {
                            c.options.push(CommandOption {
                                kind: name.clone(),
                                index,
                                reader,
                                timeout,
                            });
                        }
                    }
                    match name.as_str() {
                        "test" => c.test = runs,
                        "lint" => c.lint = runs,
                        _ => c.device = runs,
                    }
                }
                "fix" => c.fix = self.list("commands", &name, value, at)?,
                "device_paths" => {
                    let paths = self.list("commands", &name, value, at)?;
                    if paths.is_empty() {
                        return Err(self.src.err_at(
                            at,
                            "`device_paths` must be a non-empty array of globs; leave it out when the `device` commands cover all code",
                        ));
                    }
                    c.device_paths = paths;
                }
                _ => return Err(self.unknown_key(at, &name, "commands")),
            }
        }
        self.cfg.commands = Some(c);
        Ok(())
    }

    /// One `[commands]` command (#4114): a string, or an inline table `{ run, reader, timeout }`
    /// whose reader and timeout come back as `Some`. `key` is the `[commands]` key, `at` the
    /// value's offset.
    #[allow(clippy::type_complexity)]
    fn command_entry(
        &self,
        key: &str,
        value: Raw,
        at: usize,
    ) -> R<(String, Option<(Option<ReaderKind>, Option<u64>)>)> {
        match value {
            Raw::Str(s) => {
                self.check("commands", key, &[(s.clone(), at)])?;
                Ok((s, None))
            }
            Raw::Table(entries) => {
                let mut run: Option<String> = None;
                let mut reader = None;
                let mut timeout = None;
                for (k, v) in entries {
                    let kat = k.span().start;
                    let kname = k.into_inner();
                    match kname.as_str() {
                        "run" => {
                            let (s, off) = self.string("run", v, kat)?;
                            self.check("commands", key, &[(s.clone(), off)])?;
                            run = Some(s);
                        }
                        "reader" => reader = Some(self.reader_value(v, kat)?),
                        "timeout" => timeout = Some(self.timeout("timeout", v, kat)?),
                        "run_early" => {
                            return Err(self.src.err_at(
                                kat,
                                "`run_early` is a [[test_when]] key (with `stage = \"device\"`); a [commands] command takes run, reader and timeout",
                            ))
                        }
                        _ => {
                            return Err(self.src.err_at(
                                kat,
                                format!("unknown key `{kname}` in a [commands] `{key}` command; it takes run, reader and timeout"),
                            ))
                        }
                    }
                }
                let Some(run) = run else {
                    return Err(self.src.err_at(
                        at,
                        format!("a [commands] `{key}` command written as a table needs `run`, the command"),
                    ));
                };
                Ok((run, Some((reader, timeout))))
            }
            Raw::Array(_) => Err(self.src.err_at(at, "nested arrays are not supported")),
            _ => Err(self.src.err_at(
                at,
                format!("a [commands] `{key}` command must be a string or an inline table {{ run, reader, timeout }}"),
            )),
        }
    }

    /// A `reader` value: `nextest`, `cargo` or `exit-code`.
    fn reader_value(&self, value: Raw, at: usize) -> R<ReaderKind> {
        let (s, _) = self.string("reader", value, at)?;
        ReaderKind::parse(&s).ok_or_else(|| {
            self.src.err_at(
                at,
                format!("`reader` must be \"nextest\", \"cargo\" or \"exit-code\", got `{s}`"),
            )
        })
    }

    /// A time limit (#4606): a duration from `"1s"` to `"24h"`, or a bare whole number of
    /// seconds from 1 to [`MAX_SECONDS`], in seconds.
    fn timeout(&self, name: &str, value: Raw, at: usize) -> R<u64> {
        let max = MAX_SECONDS as u64;
        let secs = match value {
            Raw::Int(n) => u64::try_from(n).ok(),
            Raw::Str(s) => parse_duration(&s).map(|d| d.as_secs()),
            _ => None,
        };
        match secs {
            Some(n) if (1..=max).contains(&n) => Ok(n),
            _ => Err(self.src.err_at(
                at,
                format!(
                    "`{name}` must be a duration from \"{}\" to \"{}\", a whole number and s, m \
                     or h such as \"30m\", or a whole number of seconds from 1 to {max}",
                    fmt_secs(1),
                    fmt_secs(max),
                ),
            )),
        }
    }

    /// A duration (#4606), a string only, from `min` to `max` seconds, in seconds. `example` is
    /// a valid value for the message.
    fn duration_in(
        &self,
        name: &str,
        value: Raw,
        at: usize,
        (min, max): (u64, u64),
        example: &str,
    ) -> R<u64> {
        let secs = match value {
            Raw::Str(s) => parse_duration(&s).map(|d| d.as_secs()),
            _ => None,
        };
        match secs {
            Some(n) if (min..=max).contains(&n) => Ok(n),
            _ => Err(self.src.err_at(
                at,
                format!(
                    "`{name}` must be a duration from \"{}\" to \"{}\", a whole number and s, m \
                     or h such as \"{example}\"",
                    fmt_secs(min),
                    fmt_secs(max),
                ),
            )),
        }
    }

    /// A whole number from `min` to `max` (unquoted).
    fn int_in(&self, name: &str, value: Raw, at: usize, min: i64, max: i64) -> R<i64> {
        match value {
            Raw::Int(n) if (min..=max).contains(&n) => Ok(n),
            _ => Err(self.src.err_at(
                at,
                format!("`{name}` must be a whole number from {min} to {max} (unquoted)"),
            )),
        }
    }

    /// A bare TOML bool.
    fn boolean(&self, name: &str, value: Raw, at: usize) -> R<bool> {
        match value {
            Raw::Bool(b) => Ok(b),
            _ => Err(self
                .src
                .err_at(at, format!("`{name}` must be true or false (unquoted)"))),
        }
    }

    /// `[stages]` (#4114): `order`, a permutation of the four stage names, and `timeout`.
    fn stages(&mut self, entries: Vec<(Spanned<String>, Raw)>) -> R<()> {
        for (key, value) in entries {
            let at = key.span().start;
            let name = key.into_inner();
            match name.as_str() {
                "order" => {
                    let items = self.array(&name, value, at)?;
                    let mut order: Vec<Stage> = Vec::new();
                    for (s, off) in &items {
                        let Some(st) = Stage::parse(s) else {
                            return Err(self.src.err_at(
                                *off,
                                format!("unknown stage `{s}` in [stages] order; the stages are lint, build, test and device"),
                            ));
                        };
                        if order.contains(&st) {
                            return Err(self
                                .src
                                .err_at(*off, format!("[stages] order lists `{s}` twice")));
                        }
                        order.push(st);
                    }
                    if order.len() != Stage::ALL.len() {
                        return Err(self.src.err_at(
                            at,
                            "[stages] order must list each of lint, build, test and device once",
                        ));
                    }
                    self.cfg.stages.order = order;
                }
                "timeout" => self.cfg.stages.timeout = Some(self.timeout(&name, value, at)?),
                _ => return Err(self.unknown_key(at, &name, "stages")),
            }
        }
        Ok(())
    }

    /// `[flaky]` (#4114): the changed-test rerun.
    fn flaky(&mut self, entries: Vec<(Spanned<String>, Raw)>) -> R<()> {
        for (key, value) in entries {
            let at = key.span().start;
            let name = key.into_inner();
            let renamed = self.rename(&["flaky"], &name, at)?;
            match renamed.map_or(name.as_str(), |(r, _)| r.new) {
                "enabled" => self.cfg.flaky.enabled = self.boolean(&name, value, at)?,
                "reruns" => self.cfg.flaky.reruns = self.int_in(&name, value, at, 1, 100)? as u32,
                "max_tests" => {
                    self.cfg.flaky.max_tests = self.int_in(&name, value, at, 0, 100_000)? as u32
                }
                // The old name, `budget_secs`, takes a whole number of seconds; the new one only
                // a duration (#4606).
                "budget" if matches!(renamed, Some((_, true))) => {
                    self.cfg.flaky.budget_secs =
                        self.int_in(&name, value, at, 0, MAX_SECONDS)? as u64
                }
                "budget" => {
                    self.cfg.flaky.budget_secs =
                        self.duration_in(&name, value, at, (0, MAX_SECONDS as u64), "120s")?
                }
                _ => return Err(self.unknown_key(at, &name, "flaky")),
            }
        }
        Ok(())
    }

    /// `[output]` (#4114): the size of the result.
    fn output(&mut self, entries: Vec<(Spanned<String>, Raw)>) -> R<()> {
        for (key, value) in entries {
            let at = key.span().start;
            let name = key.into_inner();
            match name.as_str() {
                "context_chars" => {
                    self.cfg.output.context_chars =
                        self.int_in(&name, value, at, 1, 1_000_000)? as usize
                }
                "max_failures" => {
                    self.cfg.output.max_failures =
                        self.int_in(&name, value, at, 1, 1_000_000)? as usize
                }
                _ => return Err(self.unknown_key(at, &name, "output")),
            }
        }
        Ok(())
    }

    /// `[fix]` (#3990): `run_checks`, a bool, is its only key.
    fn fix(&mut self, entries: Vec<(Spanned<String>, Raw)>) -> R<()> {
        for (key, value) in entries {
            let at = key.span().start;
            let name = key.into_inner();
            match name.as_str() {
                "run_checks" => match value {
                    Raw::Bool(b) => self.cfg.fix.run_checks = b,
                    _ => {
                        return Err(self
                            .src
                            .err_at(at, format!("`{name}` must be true or false (unquoted)")))
                    }
                },
                _ => return Err(self.unknown_key(at, &name, "fix")),
            }
        }
        Ok(())
    }

    /// `[acceptance]` (#4194): `probe_copy`, an array of repo-relative paths, is its only
    /// key. A trailing `/` is stripped, as for `templates`.
    fn acceptance(&mut self, entries: Vec<(Spanned<String>, Raw)>) -> R<()> {
        for (key, value) in entries {
            let at = key.span().start;
            let name = key.into_inner();
            match name.as_str() {
                "probe_copy" => {
                    self.cfg.acceptance.probe_copy = self
                        .list("acceptance", &name, value, at)?
                        .into_iter()
                        .map(|p| p.strip_suffix('/').unwrap_or(&p).to_string())
                        .collect()
                }
                _ => return Err(self.unknown_key(at, &name, "acceptance")),
            }
        }
        Ok(())
    }

    /// `[[test_when]]` (#3785): an array of tables, each with `paths`, `run` and an optional
    /// `repeat`. Errors name the entry's line (its `[[test_when]]` header) when a key is
    /// missing, else the key's line.
    fn test_when(&mut self, value: Raw, at: usize) -> R<()> {
        let src = self.src;
        let not_tables = || {
            src.err_at(
                at,
                "`test_when` must be an array of tables, written [[test_when]]",
            )
        };
        let Raw::Array(items) = value else {
            return Err(not_tables());
        };
        for item in items {
            let entry_at = item.span().start;
            let Raw::Table(entries) = item.into_inner() else {
                return Err(not_tables());
            };
            let mut paths: Option<Vec<String>> = None;
            let mut run: Option<String> = None;
            let mut repeat: u32 = 1;
            let mut stage = Stage::Test;
            let mut reader = None;
            let mut timeout = None;
            let mut run_early: Option<(String, usize)> = None;
            for (key, value) in entries {
                let at = key.span().start;
                let name = key.into_inner();
                match name.as_str() {
                    "paths" => paths = Some(self.list("test_when", &name, value, at)?),
                    "run_early" => {
                        run_early = Some((self.scalar("test_when", &name, value, at)?, at))
                    }
                    "run" => run = Some(self.scalar("test_when", &name, value, at)?),
                    "repeat" => match value {
                        Raw::Int(n) if (1..=TEST_WHEN_MAX_REPEAT).contains(&n) => {
                            repeat = n as u32
                        }
                        _ => {
                            return Err(self.src.err_at(
                                at,
                                format!(
                                    "`repeat` must be a whole number from 1 to {TEST_WHEN_MAX_REPEAT} (unquoted)"
                                ),
                            ))
                        }
                    },
                    "stage" => {
                        let (s, _) = self.string(&name, value, at)?;
                        stage = match Stage::parse(&s) {
                            Some(st @ (Stage::Test | Stage::Device)) => st,
                            _ => {
                                return Err(self.src.err_at(
                                    at,
                                    format!("[[test_when]] `stage` must be \"test\" or \"device\", got `{s}`"),
                                ))
                            }
                        };
                    }
                    "reader" => reader = Some(self.reader_value(value, at)?),
                    "timeout" => timeout = Some(self.timeout(&name, value, at)?),
                    _ => return Err(self.unknown_key(at, &name, "test_when")),
                }
            }
            let paths = match paths {
                Some(p) if !p.is_empty() => p,
                _ => {
                    return Err(self.src.err_at(
                        entry_at,
                        "[[test_when]] needs `paths`, a non-empty array of globs",
                    ))
                }
            };
            let Some(run) = run else {
                return Err(self
                    .src
                    .err_at(entry_at, "[[test_when]] needs `run`, the command to run"));
            };
            // Checked after the loop: `stage` may come after `run_early` in the table.
            if let Some((_, early_at)) = &run_early {
                if stage != Stage::Device {
                    return Err(self.src.err_at(
                        *early_at,
                        "[[test_when]] `run_early` needs `stage = \"device\"`: only the device stage runs an early check",
                    ));
                }
            }
            self.cfg.test_when.push(TestWhen {
                paths,
                run,
                repeat,
                stage,
                reader,
                timeout,
                run_early: run_early.map(|(s, _)| s),
            });
        }
        Ok(())
    }

    /// `[[test_pattern]]` (#3986): an array of tables, each with `paths` and `pattern`. Errors
    /// name the entry's line when a key is missing, else the key's line.
    fn test_pattern(&mut self, value: Raw, at: usize) -> R<()> {
        let src = self.src;
        let not_tables = || {
            src.err_at(
                at,
                "`test_pattern` must be an array of tables, written [[test_pattern]]",
            )
        };
        let Raw::Array(items) = value else {
            return Err(not_tables());
        };
        for item in items {
            let entry_at = item.span().start;
            let Raw::Table(entries) = item.into_inner() else {
                return Err(not_tables());
            };
            let mut paths: Option<Vec<String>> = None;
            let mut pattern: Option<String> = None;
            for (key, value) in entries {
                let at = key.span().start;
                let name = key.into_inner();
                match name.as_str() {
                    "paths" => paths = Some(self.list("test_pattern", &name, value, at)?),
                    "pattern" => pattern = Some(self.scalar("test_pattern", &name, value, at)?),
                    _ => return Err(self.unknown_key(at, &name, "test_pattern")),
                }
            }
            let paths = match paths {
                Some(p) if !p.is_empty() => p,
                _ => {
                    return Err(self.src.err_at(
                        entry_at,
                        "[[test_pattern]] needs `paths`, a non-empty array of globs",
                    ))
                }
            };
            let Some(pattern) = pattern else {
                return Err(self.src.err_at(
                    entry_at,
                    "[[test_pattern]] needs `pattern`, a regex whose first capture group is the test name",
                ));
            };
            self.cfg.test_patterns.push(TestPattern { paths, pattern });
        }
        Ok(())
    }

    /// A table key may not hold a tab or control character.
    fn key_text(&self, name: &str, at: usize) -> R<()> {
        if has_control(name) {
            return Err(self
                .src
                .err_at(at, "a value contains a tab or control character"));
        }
        Ok(())
    }

    /// The key of `[path_crates]` or `[path_tests]`: a path relative to the repo root, returned
    /// without its trailing slash.
    fn path_key(&self, name: &str, at: usize, table: &str) -> R<String> {
        self.key_text(name, at)?;
        if name.is_empty() || name.starts_with('/') {
            return Err(self.src.err_at(
                at,
                format!("{table} keys are paths relative to the repo root, not empty or absolute"),
            ));
        }
        Ok(name.strip_suffix('/').unwrap_or(name).to_string())
    }

    /// `[features]`, `[smoke_inputs]` or `[path_crates]`: any key, an array of strings each.
    fn key_lists(&mut self, table: &str, entries: Vec<(Spanned<String>, Raw)>) -> R<()> {
        for (key, value) in entries {
            let at = key.span().start;
            let name = key.into_inner();
            self.key_text(&name, at)?;
            let items = self.checked_array(table, &name, value, at)?;
            let mut key = name.clone();
            if table == "path_crates" {
                key = self.path_key(&name, at, table)?;
                for (c, off) in &items {
                    self.path_crate_lines.push((key.clone(), c.clone(), *off));
                }
            }
            let list = KeyList {
                key,
                values: values_of(items),
            };
            match table {
                "features" => self.cfg.features.push(list),
                "smoke_inputs" => self.cfg.smoke_inputs.push(list),
                _ => self.cfg.path_crates.push(list),
            }
        }
        Ok(())
    }

    /// `[path_tests]` (#4204): a relative path key, each an inline table or sub-table of crate
    /// name to a non-empty nextest filter expression.
    fn path_tests(&mut self, entries: Vec<(Spanned<String>, Raw)>) -> R<()> {
        for (key, value) in entries {
            let at = key.span().start;
            let name = key.into_inner();
            let path = self.path_key(&name, at, "path_tests")?;
            let Raw::Table(crates) = value else {
                return Err(self.src.err_at(
                    at,
                    format!(
                        "`{name}` must be a table of crate name to nextest filter, like {{ my-crate = \"test(foo)\" }}"
                    ),
                ));
            };
            let mut filters = Vec::new();
            for (krate, filter) in crates {
                let off = krate.span().start;
                let krate = krate.into_inner();
                if !chars_in(&krate, "_-") {
                    return Err(self.src.err_at(
                        off,
                        format!(
                            "path_tests crates are crate names (letters, digits, _ and - only), got `{krate}`"
                        ),
                    ));
                }
                let Raw::Str(filter) = filter else {
                    return Err(self.src.err_at(
                        off,
                        format!(
                            "[path_tests] \"{path}\" `{krate}` must be a nextest filter expression string"
                        ),
                    ));
                };
                if has_control(&filter) {
                    return Err(self
                        .src
                        .err_at(off, "a value contains a tab or control character"));
                }
                if filter.trim().is_empty() {
                    return Err(self.src.err_at(
                        off,
                        format!("[path_tests] \"{path}\" `{krate}` must not hold an empty filter"),
                    ));
                }
                self.path_test_lines
                    .push((path.clone(), krate.clone(), off));
                filters.push((krate, filter));
            }
            self.cfg.path_tests.push(PathTests { key: path, filters });
        }
        Ok(())
    }

    fn unknown_key(&self, at: usize, name: &str, table: &str) -> VerifyConfigError {
        self.src
            .err_at(at, format!("unknown key `{name}` in [{table}]"))
    }

    /// A string value, with the offset of its key.
    fn string(&self, name: &str, value: Raw, at: usize) -> R<Located> {
        match value {
            Raw::Str(s) => Ok((s, at)),
            _ => Err(self.src.err_at(at, format!("`{name}` must be a string"))),
        }
    }

    /// The value of the `[review]` key `name`, a renamed setting whose values changed too
    /// (#4605), as the old value it is stored as. Its rules are checked by [`value_rule`].
    fn renamed_value(
        &self,
        renamed: Option<(&'static Rename, bool)>,
        name: &str,
        value: Raw,
        at: usize,
    ) -> R<String> {
        let v = self.scalar("review", name, value, at)?;
        Ok(match renamed {
            Some((r, old)) => r.stored_value(old, &v).to_string(),
            None => v,
        })
    }

    /// A string value that passed `table`.`name`'s per-value rules. Every scalar key reads
    /// its value here, so a key can't skip the rules.
    fn scalar(&self, table: &str, name: &str, value: Raw, at: usize) -> R<String> {
        let (s, off) = self.string(name, value, at)?;
        self.check(table, name, &[(s.clone(), off)])?;
        Ok(s)
    }

    /// A string array that passed `table`.`name`'s per-value rules.
    fn list(&self, table: &str, name: &str, value: Raw, at: usize) -> R<Vec<String>> {
        Ok(values_of(self.checked_array(table, name, value, at)?))
    }

    /// Like `list`, keeping each element's offset for later whole-file errors.
    fn checked_array(&self, table: &str, name: &str, value: Raw, at: usize) -> R<Vec<Located>> {
        let items = self.array(name, value, at)?;
        self.check(table, name, &items)?;
        Ok(items)
    }

    /// An array of strings, each with its own offset.
    fn array(&self, name: &str, value: Raw, at: usize) -> R<Vec<Located>> {
        let Raw::Array(items) = value else {
            return Err(self.src.err_at(
                at,
                format!("`{name}` must be an array of strings, like [\"a\", \"b\"]"),
            ));
        };
        items
            .into_iter()
            .map(|item| {
                let off = item.span().start;
                match item.into_inner() {
                    Raw::Str(s) => Ok((s, off)),
                    Raw::Array(_) => Err(self.src.err_at(off, "nested arrays are not supported")),
                    Raw::Table(_) => Err(self.src.err_at(off, "inline tables are not supported")),
                    _ => Err(self
                        .src
                        .err_at(off, "array elements must be quoted strings")),
                }
            })
            .collect()
    }

    /// The per-value rules of `table`.`key`, element by element, at each element's line.
    fn check(&self, table: &str, key: &str, items: &[Located]) -> R<()> {
        for (v, off) in items {
            if has_control(v) {
                return Err(self
                    .src
                    .err_at(*off, "a value contains a tab or control character"));
            }
            if let Some(message) = value_rule(table, key, v) {
                return Err(self.src.err_at(*off, message));
            }
        }
        Ok(())
    }

    /// The whole-file rules, in the bash parser's order.
    fn finish(mut self) -> R<VerifyConfig> {
        let src = self.src;
        if let Some(s) = &self.conductor {
            let words = split_words(s);
            if words.is_empty() {
                return Err(src.err("conductor must not be empty"));
            }
            self.cfg.conductor = words;
        }
        if let Some(c) = &self.cfg.commands {
            if let Some(key) = &self.cargo_only {
                return Err(src.err(format!("[commands] replaces cargo; remove `{key}`")));
            }
            if !c.device_paths.is_empty() && !c.has_device() {
                return Err(src.err(
                    "[commands] `device_paths` names what the `device` commands cover; there are none",
                ));
            }
        }
        let review = &self.cfg.review;
        if let Some(key) = &self.not_code_key {
            if review.code != "all-except" {
                return Err(src.err(format!(
                    "[review] `{key}` needs files_are_code = \"unless-listed\""
                )));
            }
        }
        if review.code == "all-except" {
            let allow_key = if review.code_extensions.is_some() {
                Some("code_extensions")
            } else if review.code_names.is_some() {
                Some("code_names")
            } else {
                None
            };
            if let Some(key) = allow_key {
                return Err(src.err(format!(
                    "[review] `{key}` is the allow-list; it can't be combined with files_are_code = \"unless-listed\""
                )));
            }
        }
        let p = &self.cfg.prebuild;
        if self.have_prebuild && (p.command.is_empty() || p.creates.is_empty()) {
            return Err(src.err("[prebuild] needs both command and creates"));
        }
        if let Some(crates) = &self.cfg.crates {
            for (path, krate, off) in &self.path_crate_lines {
                if !crates.contains(krate) {
                    return Err(src.err_at(
                        *off,
                        format!(
                            "[path_crates] \"{path}\" lists `{krate}`, which is not a checked crate (checked: {})",
                            crates.join(" ")
                        ),
                    ));
                }
            }
            for (path, krate, off) in &self.path_test_lines {
                if !crates.contains(krate) {
                    return Err(src.err_at(
                        *off,
                        format!(
                            "[path_tests] \"{path}\" lists `{krate}`, which is not a checked crate (checked: {})",
                            crates.join(" ")
                        ),
                    ));
                }
            }
        }
        for t in &self.cfg.path_tests {
            if self.cfg.path_crates.iter().any(|l| l.key == t.key) {
                let message = format!(
                    "\"{}\" is a key of both [path_crates] and [path_tests]; keep it in one ([path_crates] runs the crates' whole suites, [path_tests] only the filtered tests)",
                    t.key
                );
                return Err(
                    match self.path_test_lines.iter().find(|(p, _, _)| *p == t.key) {
                        Some((_, _, off)) => src.err_at(*off, message),
                        None => src.err(message),
                    },
                );
            }
        }
        Ok(self.cfg)
    }
}

fn values_of(items: Vec<Located>) -> Vec<String> {
    items.into_iter().map(|(s, _)| s).collect()
}

/// A tab, newline or other control character, which would corrupt the shell lists.
fn has_control(s: &str) -> bool {
    s.chars().any(char::is_control)
}

/// Split like bash's `read -ra` with the default IFS.
fn split_words(s: &str) -> Vec<String> {
    s.split([' ', '\t', '\n'])
        .filter(|w| !w.is_empty())
        .map(str::to_string)
        .collect()
}

fn chars_in(s: &str, extra: &str) -> bool {
    !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || extra.contains(c))
}

/// The error message for value `v` of `table`.`key`, if it breaks a rule.
fn value_rule(table: &str, key: &str, v: &str) -> Option<String> {
    // A renamed key whose values changed with it (#4605): the old key takes the old values, the
    // new key the new ones, as the table of renames says.
    let renamed = setting_names::find(SettingsFile::Verify, &[table], key);
    if let Some((r, old)) = renamed.filter(|(r, _)| !r.values.is_empty()) {
        return (!r.takes(old, v))
            .then(|| format!("{key} must be {}, got `{v}`", r.values_of(old)));
    }
    let broken = match (table, key) {
        ("top", "clippy_args") if v == "--" => {
            "clippy_args takes cargo flags; lint flags after `--` are not supported".to_string()
        }
        ("smoke_inputs", _) if !v.find('=').is_some_and(|i| i > 0) => {
            format!("smoke_inputs entries must be k=v, got `{v}`")
        }
        ("path_crates", _) if !chars_in(v, "_-") => format!(
            "path_crates entries are crate names (letters, digits, _ and - only), got `{v}`"
        ),
        ("review", "code_extensions" | "not_code_extensions")
            if !v.split('.').all(|part| chars_in(part, "_+-")) =>
        {
            format!(
                "{key} entries are extensions without the dot (letters, digits and _ + - .), got `{v}`"
            )
        }
        ("review", "code_names") if v.is_empty() || v.contains(['/', '*', '?', '[']) => format!(
            "code_names entries are file names without a directory or glob characters, got `{v}`"
        ),
        ("review", "not_code_globs") if v.is_empty() || v.starts_with('/') => format!(
            "not_code_globs entries are patterns on the repo-relative path, not empty or absolute, got `{v}`"
        ),
        ("features", _) if !chars_in(v, "_/:.-") => {
            format!("feature names may use letters, digits and _ / : . - only, got `{v}`")
        }
        ("commands", "device_paths") if v.trim().is_empty() || v.starts_with('/') => format!(
            "device_paths are globs on the repo-relative path, not empty or absolute, got `{v}`"
        ),
        ("commands", "device_paths") => return None,
        ("commands", _) if v.trim().is_empty() => {
            format!("[commands] `{key}` must not hold an empty command")
        }
        ("test_when", "paths") if v.is_empty() || v.starts_with('/') => format!(
            "test_when paths are globs on the repo-relative path, not empty or absolute, got `{v}`"
        ),
        ("test_when", "run") if v.trim().is_empty() => {
            "[[test_when]] `run` must not hold an empty command".to_string()
        }
        ("test_when", "run_early") if v.trim().is_empty() => {
            "[[test_when]] `run_early` must not hold an empty command".to_string()
        }
        ("test_pattern", "paths") if v.is_empty() || v.starts_with('/') => format!(
            "test_pattern paths are globs on the repo-relative path, not empty or absolute, got `{v}`"
        ),
        ("test_pattern", "pattern") => return test_pattern_rule(v),
        ("acceptance", "probe_copy") if !probe_copy_ok(v) => format!(
            "probe_copy entries are paths relative to the repo root (no .., globs or .git), got `{v}`"
        ),
        _ => return None,
    };
    Some(broken)
}

/// Whether `v` is a usable `[acceptance] probe_copy` entry: a repo-relative path (a trailing
/// `/` allowed), not empty, `.` or absolute, without a `..` segment, glob or control
/// characters (the shell export is newline-separated), and not `.git` or anything under it.
fn probe_copy_ok(v: &str) -> bool {
    let path = v.strip_suffix('/').unwrap_or(v);
    if path.is_empty()
        || path.starts_with('/')
        || path.contains(['*', '?', '['])
        || path.chars().any(char::is_control)
    {
        return false;
    }
    let segments: Vec<&str> = path
        .split('/')
        .filter(|s| !s.is_empty() && *s != ".")
        .collect();
    !segments.is_empty() && !segments.contains(&"..") && segments.first() != Some(&".git")
}

/// Why a `[[test_pattern]]` regex can't be used: empty, not a valid `regex_lite` regex, or
/// without a capture group for the test name.
fn test_pattern_rule(v: &str) -> Option<String> {
    if v.trim().is_empty() {
        return Some("[[test_pattern]] `pattern` must not be empty".to_string());
    }
    match regex_lite::Regex::new(v) {
        Err(e) => Some(format!(
            "[[test_pattern]] `pattern` is not a valid regex: {}",
            e.to_string().lines().last().unwrap_or("").trim()
        )),
        Ok(re) if re.captures_len() < 2 => Some(
            "[[test_pattern]] `pattern` needs a capture group, the test name: (...)".to_string(),
        ),
        Ok(_) => None,
    }
}

#[cfg(test)]
mod tests;
