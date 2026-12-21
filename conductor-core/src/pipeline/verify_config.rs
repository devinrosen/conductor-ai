//! `.conductor/verify.toml`, the per-repo settings of the pipeline's verify, lint, smoke and
//! detect scripts (#3569), parsed and validated (#3705).
//!
//! `conductor pipeline verify-config --format sh` prints the result as the `VC_*` shell
//! assignments `vc_load` in `.conductor/scripts/lib-verify-config.sh` evals, which replaced
//! that library's awk parser. The file is real TOML read with the `toml` crate: the document
//! is deserialized through serde into an ordered tree with the span of every key and array
//! element ([`Raw`]), so `[features]`, `[smoke_inputs]` and `[path_crates]` keep their
//! document order and every error names the file and line. The keys, their types and the
//! rules between them are checked here, with the messages the bash parser gave:
//!
//! - an unknown key or table, a value of the wrong type, an array element that is not a
//!   string, and a value holding a tab, newline or other control character (they would
//!   corrupt the newline and tab separated shell lists);
//! - the entry rules of `clippy_args` (no `--`), `[smoke_inputs]` (`k=v`), `[path_crates]`
//!   (crate names, relative paths), `[features]` (feature names), `[review]` (extensions,
//!   file names, globs, `code` and `detect_diff` values), `[commands]` (no empty command)
//!   and `[[test_when]]` (#3785: non-empty `paths` of relative globs, a non-blank `run`,
//!   `repeat` a whole number from 1 to 100, no other key), `[fix]` (#3990: `run_checks`,
//!   true or false, the only key; mode-neutral) and `[[test_pattern]]` (#3986: non-empty
//!   `paths` of relative globs, a `pattern` regex that compiles and has a capture group, no
//!   other key) and `[acceptance]` (#4194: `probe_copy`, repo-relative paths without `..`,
//!   globs or `.git`, the only key; mode-neutral);
//! - the whole-file rules: an empty `conductor`, `[commands]` with a cargo-only key or
//!   table, the `[review]` deny-list keys without `code = "all-except"` and the allow-list
//!   keys with it, an incomplete `[prebuild]`, and a `[path_crates]` crate missing from
//!   `crates` when `crates` is set (without `crates`, membership needs `cargo metadata`, so
//!   `vc_resolve_crates` checks it in bash).
//!
//! TOML syntax errors (an unclosed array, a duplicate key or table, an unquoted value) carry
//! the `toml` crate's message and the line it reports, which for an unclosed array is where
//! the parser noticed rather than where the array opened.

use std::fmt;
use std::path::Path;

use serde::de::{Deserialize, Deserializer, MapAccess, SeqAccess, Visitor};
use serde::Serialize;
use toml::Spanned;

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
    /// `full` or `scope`.
    pub detect_diff: String,
    /// `listed` or `all-except`.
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

/// `[commands]` (#3625); its presence, even empty, is command mode.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct CommandSettings {
    pub build: String,
    pub test: Vec<String>,
    pub lint: Vec<String>,
    pub fix: Vec<String>,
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
}

/// The largest `repeat` accepted, to catch typos such as `1000`.
pub const TEST_WHEN_MAX_REPEAT: i64 = 100;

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
    pub review: ReviewSettings,
    pub commands: Option<CommandSettings>,
    /// `[[test_when]]`, in document order. verify.sh reads them from the plan
    /// (`verify_plan::TestWhenPlan`), not from `to_shell`.
    pub test_when: Vec<TestWhen>,
    pub fix: FixSettings,
    /// `[[test_pattern]]`, in document order.
    pub test_patterns: Vec<TestPattern>,
    pub acceptance: AcceptanceSettings,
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
            review: ReviewSettings::default(),
            commands: None,
            test_when: Vec::new(),
            fix: FixSettings::default(),
            test_patterns: Vec::new(),
            acceptance: AcceptanceSettings::default(),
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
        path_crate_lines: Vec::new(),
    };
    for (key, value) in entries {
        b.top_entry(key, value)?;
    }
    b.finish()
}

impl VerifyConfig {
    /// The `VC_*` assignments `vc_load` sets, one per line, every value single-quoted.
    /// Newline lists are one quoted literal with real newlines; `VC_CONDUCTOR` and
    /// `VC_CLIPPY_ARGS` are arrays. `VC_CRATES` is empty (`vc_resolve_crates` sets it), and
    /// `_VC_CFG_CRATES` / `_VC_CFG_CRATES_SET` carry `crates` to it. `[[test_when]]` has no
    /// variable: verify.sh reads the entries, already matched, from `verify-plan`.
    /// `VC_TEST_PATTERNS` lists `[[test_pattern]]` as `path<TAB>pattern` lines, one per glob.
    /// `VC_ACCEPTANCE_PROBE_COPY` lists `[acceptance] probe_copy`, one path per line.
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
    /// Every `[path_crates]` entry: (path without its trailing slash, crate, offset).
    path_crate_lines: Vec<(String, String, usize)>,
}

const TABLES: &[&str] = &[
    "prebuild",
    "features",
    "smoke_inputs",
    "path_crates",
    "review",
    "commands",
    "fix",
    "acceptance",
];

impl Builder<'_> {
    fn top_entry(&mut self, key: Spanned<String>, value: Raw) -> R<()> {
        let at = key.span().start;
        let name = key.into_inner();
        match name.as_str() {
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
            "test_when" => self.test_when(value, at)?,
            "test_pattern" => self.test_pattern(value, at)?,
            t if TABLES.contains(&t) => {
                let Raw::Table(entries) = value else {
                    return Err(self
                        .src
                        .err_at(at, format!("`{name}` must be a [{name}] table")));
                };
                if matches!(t, "prebuild" | "features" | "path_crates") {
                    self.cargo_only.get_or_insert_with(|| format!("[{name}]"));
                }
                match t {
                    "prebuild" => self.prebuild(entries)?,
                    "review" => self.review(entries)?,
                    "commands" => self.commands(entries)?,
                    "fix" => self.fix(entries)?,
                    "acceptance" => self.acceptance(entries)?,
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
            match name.as_str() {
                "detect_diff" => {
                    self.cfg.review.detect_diff = self.scalar("review", &name, value, at)?
                }
                "code" => self.cfg.review.code = self.scalar("review", &name, value, at)?,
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
                "build" => c.build = self.scalar("commands", &name, value, at)?,
                "test" => c.test = self.list("commands", &name, value, at)?,
                "lint" => c.lint = self.list("commands", &name, value, at)?,
                "fix" => c.fix = self.list("commands", &name, value, at)?,
                _ => return Err(self.unknown_key(at, &name, "commands")),
            }
        }
        self.cfg.commands = Some(c);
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
            for (key, value) in entries {
                let at = key.span().start;
                let name = key.into_inner();
                match name.as_str() {
                    "paths" => paths = Some(self.list("test_when", &name, value, at)?),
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
            self.cfg.test_when.push(TestWhen { paths, run, repeat });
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

    /// `[features]`, `[smoke_inputs]` or `[path_crates]`: any key, an array of strings each.
    fn key_lists(&mut self, table: &str, entries: Vec<(Spanned<String>, Raw)>) -> R<()> {
        for (key, value) in entries {
            let at = key.span().start;
            let name = key.into_inner();
            if has_control(&name) {
                return Err(self
                    .src
                    .err_at(at, "a value contains a tab or control character"));
            }
            let items = self.checked_array(table, &name, value, at)?;
            let mut key = name.clone();
            if table == "path_crates" {
                if name.is_empty() || name.starts_with('/') {
                    return Err(self.src.err_at(
                        at,
                        "path_crates keys are paths relative to the repo root, not empty or absolute",
                    ));
                }
                key = name.strip_suffix('/').unwrap_or(&name).to_string();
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
        if self.cfg.commands.is_some() {
            if let Some(key) = &self.cargo_only {
                return Err(src.err(format!("[commands] replaces cargo; remove `{key}`")));
            }
        }
        let review = &self.cfg.review;
        if let Some(key) = &self.not_code_key {
            if review.code != "all-except" {
                return Err(src.err(format!("[review] `{key}` needs code = \"all-except\"")));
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
                    "[review] `{key}` is the allow-list; it can't be combined with code = \"all-except\""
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
        ("review", "code") if v != "listed" && v != "all-except" => {
            format!("code must be \"listed\" or \"all-except\", got `{v}`")
        }
        ("review", "detect_diff") if v != "full" && v != "scope" => {
            format!("detect_diff must be \"full\" or \"scope\", got `{v}`")
        }
        ("features", _) if !chars_in(v, "_/:.-") => {
            format!("feature names may use letters, digits and _ / : . - only, got `{v}`")
        }
        ("commands", _) if v.trim().is_empty() => {
            format!("[commands] `{key}` must not hold an empty command")
        }
        ("test_when", "paths") if v.is_empty() || v.starts_with('/') => format!(
            "test_when paths are globs on the repo-relative path, not empty or absolute, got `{v}`"
        ),
        ("test_when", "run") if v.trim().is_empty() => {
            "[[test_when]] `run` must not hold an empty command".to_string()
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
