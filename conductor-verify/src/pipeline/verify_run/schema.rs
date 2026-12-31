//! Checking a verify result against `pipeline/verify-result.schema.json` (#4114), for the
//! results of a repo's override of the verify script, which may be written in any language.
//!
//! The validator is hand-written ([`FIELDS`] is its table) and reports the first field that
//! doesn't fit, as a path such as `checks[2].status`. A unit test reads the schema file and
//! checks its `required` list and its properties' `type`s against [`FIELDS`], so the two can't
//! drift. Extra properties are allowed: an override may add to its result.
//!
//! A result must name its stage. An override that doesn't know about stages would run every
//! check in each stage's step, so a missing `stage`, or one other than the stage asked for, is
//! its own error, which says how to fix it ([`stage_error`]).

use std::path::{Path, PathBuf};

use runkon_flow::dsl::ScriptExtensions;
use serde_json::Value;

use super::host::VerifyHost;
use crate::pipeline::verify_config::Stage;

/// The schema file, relative to the conductor-ai repo root, as messages name it.
pub const SCHEMA_PATH: &str = "pipeline/verify-result.schema.json";

/// A field's type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FieldType {
    String,
    Boolean,
    /// A whole number, at least 0.
    Count,
    /// An array of strings.
    Strings,
    /// An array of `{name, status, summary, seconds}`.
    Checks,
    /// An array of objects (the smokes).
    Objects,
    /// `lint`, `build`, `test`, `device` or `all`.
    StageName,
    /// An array of `{stage, status, seconds}`.
    Stages,
}

impl FieldType {
    /// The JSON Schema `type` of the field.
    pub fn json_type(self) -> &'static str {
        match self {
            FieldType::String | FieldType::StageName => "string",
            FieldType::Boolean => "boolean",
            FieldType::Count => "integer",
            FieldType::Strings | FieldType::Checks | FieldType::Objects | FieldType::Stages => {
                "array"
            }
        }
    }
}

/// Every field of a result: name, required, type.
pub const FIELDS: &[(&str, bool, FieldType)] = &[
    ("markers", true, FieldType::Strings),
    ("context", true, FieldType::String),
    ("passed", true, FieldType::Boolean),
    ("checks", true, FieldType::Checks),
    ("smokes", false, FieldType::Objects),
    ("failures", true, FieldType::Strings),
    ("failure_count", true, FieldType::Count),
    ("leaky", false, FieldType::Strings),
    ("fix_checks", false, FieldType::String),
    ("tested_sha", false, FieldType::String),
    ("load_at_start", false, FieldType::String),
    ("stage", true, FieldType::StageName),
    ("stages", false, FieldType::Stages),
];

/// The values `stage` may take.
pub const STAGE_NAMES: &[&str] = &["lint", "build", "test", "device", "all"];
/// The values a check's `status` may take.
pub const CHECK_STATUSES: &[&str] = &["pass", "fail", "skipped"];
/// The values a `stages` entry's `status` may take.
/// `deferred` is a device stage left for the end of a review (#4117), a pass; `on_base` one left
/// to the base branch's runs (#4492), a pass too.
pub const STAGE_STATUSES: &[&str] = &["pass", "fail", "not_run", "deferred", "on_base"];

/// Why a result doesn't fit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Misfit {
    /// The field at `path` breaks a rule: `<path> <message>`.
    Field { path: String, message: String },
    /// The result has no `stage`.
    NoStage,
}

impl std::fmt::Display for Misfit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Misfit::Field { path, message } => write!(f, "{path} {message}"),
            Misfit::NoStage => write!(f, "stage is missing"),
        }
    }
}

fn field(path: impl Into<String>, message: impl Into<String>) -> Misfit {
    Misfit::Field {
        path: path.into(),
        message: message.into(),
    }
}

fn one_of(path: String, v: &Value, allowed: &[&str]) -> Result<(), Misfit> {
    match v.as_str() {
        Some(s) if allowed.contains(&s) => Ok(()),
        _ => Err(field(
            path,
            format!("must be one of {}", allowed.join(", ")),
        )),
    }
}

fn count(path: String, v: &Value) -> Result<(), Misfit> {
    if v.as_u64().is_some() {
        Ok(())
    } else {
        Err(field(path, "must be a whole number, 0 or more"))
    }
}

fn string(path: String, v: &Value) -> Result<(), Misfit> {
    if v.is_string() {
        Ok(())
    } else {
        Err(field(path, "must be a string"))
    }
}

fn array<'a>(path: &str, v: &'a Value) -> Result<&'a Vec<Value>, Misfit> {
    v.as_array().ok_or_else(|| field(path, "must be an array"))
}

fn object<'a>(path: &str, v: &'a Value) -> Result<&'a serde_json::Map<String, Value>, Misfit> {
    v.as_object()
        .ok_or_else(|| field(path, "must be an object"))
}

/// `obj`'s required `key` at `path.key`.
fn required<'a>(
    path: &str,
    obj: &'a serde_json::Map<String, Value>,
    key: &str,
) -> Result<&'a Value, Misfit> {
    obj.get(key)
        .ok_or_else(|| field(format!("{path}.{key}"), "is missing"))
}

/// The first field of `v` that doesn't fit the schema.
pub fn validate(v: &Value) -> Result<(), Misfit> {
    let obj = v
        .as_object()
        .ok_or_else(|| field("the result", "must be a JSON object"))?;
    for (name, req, ty) in FIELDS {
        let Some(val) = obj.get(*name) else {
            if *req {
                if *name == "stage" {
                    return Err(Misfit::NoStage);
                }
                return Err(field(*name, "is missing"));
            }
            continue;
        };
        let p = name.to_string();
        match ty {
            FieldType::String => string(p, val)?,
            FieldType::Boolean => {
                if !val.is_boolean() {
                    return Err(field(p, "must be true or false"));
                }
            }
            FieldType::Count => count(p, val)?,
            FieldType::Strings => {
                for (i, s) in array(&p, val)?.iter().enumerate() {
                    string(format!("{p}[{i}]"), s)?;
                }
            }
            FieldType::Objects => {
                for (i, o) in array(&p, val)?.iter().enumerate() {
                    object(&format!("{p}[{i}]"), o)?;
                }
            }
            FieldType::Checks => {
                for (i, c) in array(&p, val)?.iter().enumerate() {
                    let cp = format!("{p}[{i}]");
                    let o = object(&cp, c)?;
                    string(format!("{cp}.name"), required(&cp, o, "name")?)?;
                    one_of(
                        format!("{cp}.status"),
                        required(&cp, o, "status")?,
                        CHECK_STATUSES,
                    )?;
                    string(format!("{cp}.summary"), required(&cp, o, "summary")?)?;
                    count(format!("{cp}.seconds"), required(&cp, o, "seconds")?)?;
                }
            }
            FieldType::StageName => one_of(p, val, STAGE_NAMES)?,
            FieldType::Stages => {
                for (i, s) in array(&p, val)?.iter().enumerate() {
                    let sp = format!("{p}[{i}]");
                    let o = object(&sp, s)?;
                    one_of(
                        format!("{sp}.stage"),
                        required(&sp, o, "stage")?,
                        &STAGE_NAMES[..4],
                    )?;
                    one_of(
                        format!("{sp}.status"),
                        required(&sp, o, "status")?,
                        STAGE_STATUSES,
                    )?;
                    count(format!("{sp}.seconds"), required(&sp, o, "seconds")?)?;
                    // A skipped stage's commit (#4116); optional.
                    if let Some(v) = o.get("passed_on") {
                        string(format!("{sp}.passed_on"), v)?;
                    }
                }
            }
        }
    }
    Ok(())
}

/// The script a step ran, and its layer, for messages.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScriptSource {
    /// The path as shown: relative to the repo root when under it.
    pub shown: String,
    /// `repo` or `base` (`unknown` when it wasn't found).
    pub layer: String,
    /// The file, when found.
    pub path: Option<PathBuf>,
}

impl ScriptSource {
    /// `<file> (<layer> layer)`.
    pub fn describe(&self) -> String {
        format!("{} ({} layer)", self.shown, self.layer)
    }
}

/// The script `name` (without its ending) that a step runs, found as lib-path.sh's `lib_path`
/// and a workflow's `run` find one (#4127): in `$CONDUCTOR_PIPELINE_REPO/scripts`, then
/// `$CONDUCTOR_PIPELINE_BASE/scripts` (`<repo>/.conductor/scripts` when neither is set), the
/// exact file `name` wins, else the one `name.<ending>` with a script ending. Two
/// `name.<ending>` files in one folder are an error naming both.
///
/// The endings are the run's, from `$RUNKON_SCRIPT_EXTENSIONS`; outside a step, the ones `repo`'s
/// `pipeline.toml` gives, or the default list when that file can't be read.
pub fn find_script(host: &VerifyHost, name: &str, repo: &Path) -> Result<ScriptSource, String> {
    let env = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
    let mut dirs: Vec<(PathBuf, &str)> = Vec::new();
    if let Some(r) = env("CONDUCTOR_PIPELINE_REPO") {
        dirs.push((PathBuf::from(r).join("scripts"), "repo"));
    }
    if let Some(b) = env("CONDUCTOR_PIPELINE_BASE") {
        dirs.push((PathBuf::from(b).join("scripts"), "base"));
    }
    if dirs.is_empty() {
        dirs.push((repo.join(".conductor/scripts"), "repo"));
    }
    let (extensions, ignored) = effective_extensions(host, env("RUNKON_SCRIPT_EXTENSIONS"), repo);
    find_script_in(name, repo, &dirs, &extensions).map_err(|e| match ignored {
        Some(why) if e.contains(" not found in: ") => {
            format!("{e} (the default script endings were used: {why})")
        }
        _ => e,
    })
}

/// The script endings for `find_script`: the run's `env_list` (`$RUNKON_SCRIPT_EXTENSIONS`), else
/// `repo`'s `pipeline.toml`, else the default list. The second value says why a source that is set
/// but unusable was passed over, so the caller can carry it into its error.
pub(super) fn effective_extensions(
    host: &VerifyHost,
    env_list: Option<String>,
    repo: &Path,
) -> (ScriptExtensions, Option<String>) {
    let mut ignored = None;
    if let Some(list) = env_list {
        match ScriptExtensions::with_extras(list.split_whitespace()) {
            Ok(ext) => return (ext, None),
            Err(e) => ignored = Some(format!("RUNKON_SCRIPT_EXTENSIONS was ignored: {e}")),
        }
    }
    match (host.script_extensions)(repo) {
        Ok(ext) => (ext, ignored),
        Err(e) => (
            ScriptExtensions::default(),
            Some(match ignored {
                Some(prev) => format!("{prev}; pipeline.toml was ignored: {e}"),
                None => format!("pipeline.toml was ignored: {e}"),
            }),
        ),
    }
}

/// [`find_script`] in `dirs`, each with its layer's name, with the script endings `extensions`.
pub(super) fn find_script_in(
    name: &str,
    repo: &Path,
    dirs: &[(PathBuf, &str)],
    extensions: &ScriptExtensions,
) -> Result<ScriptSource, String> {
    for (dir, layer) in dirs {
        let exact = dir.join(name);
        let found = if exact.is_file() {
            Some(exact)
        } else {
            let mut matches: Vec<PathBuf> = std::fs::read_dir(dir)
                .into_iter()
                .flatten()
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.is_file())
                .filter(|p| {
                    let f = p.file_name().map(|f| f.to_string_lossy().into_owned());
                    f.and_then(|f| f.strip_prefix(&format!("{name}.")).map(str::to_string))
                        .is_some_and(|e| !e.contains('.') && extensions.contains(&e))
                })
                .collect();
            matches.sort();
            if matches.len() > 1 {
                let list: Vec<String> = matches.iter().map(|p| p.display().to_string()).collect();
                return Err(format!(
                    "{name} matches more than one file in {}: {}; keep one",
                    dir.display(),
                    list.join(", ")
                ));
            }
            matches.pop()
        };
        if let Some(path) = found {
            return Ok(ScriptSource {
                shown: shown_path(&path, repo),
                layer: layer.to_string(),
                path: Some(path),
            });
        }
    }
    Err(format!(
        "{name} not found in: {}",
        dirs.iter()
            .map(|(d, _)| d.display().to_string())
            .collect::<Vec<_>>()
            .join(" ")
    ))
}

/// `path` relative to `repo` when under it, else as it is.
pub fn shown_path(path: &Path, repo: &Path) -> String {
    let canon = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let (p, r) = (canon(path), canon(repo));
    p.strip_prefix(&r)
        .map(|rel| rel.display().to_string())
        .unwrap_or_else(|_| path.display().to_string())
}

/// The message for a result that doesn't fit, naming the script, its layer and the field.
pub fn misfit_message(
    source: &ScriptSource,
    misfit: &Misfit,
    step: &str,
    want: Option<Stage>,
) -> String {
    match misfit {
        Misfit::NoStage => stage_error(source, None, step, want),
        m => format!(
            "verify result from {} does not fit {SCHEMA_PATH}: {m}",
            source.describe()
        ),
    }
}

/// The message for a result without the stage `want`: `got` is its `stage`, `None` when it
/// has none.
pub fn stage_error(
    source: &ScriptSource,
    got: Option<&str>,
    step: &str,
    want: Option<Stage>,
) -> String {
    let asked = match want {
        Some(w) => format!("but {step} asked for \"{w}\""),
        None => "but every result must name its stage".to_string(),
    };
    let (has, why) = match got {
        None => (
            "has no stage".to_string(),
            "the script doesn't know about stages and may have run every check",
        ),
        Some("all") => (
            "has stage \"all\"".to_string(),
            "the script ran every check",
        ),
        Some(s) => (
            format!("has stage \"{s}\""),
            "the script ran another stage's checks",
        ),
    };
    format!(
        "verify result from {} {has} {asked}: {why}. Pass VERIFY_STAGE / --stage through to conductor pipeline verify, or set \"stage\" in its result.",
        source.describe()
    )
}

/// Check `v` against the schema and, when `want` is set, its `stage`; the error is the message
/// to print.
pub fn check_result(
    v: &Value,
    source: &ScriptSource,
    step: &str,
    want: Option<Stage>,
) -> Result<(), String> {
    validate(v).map_err(|m| misfit_message(source, &m, step, want))?;
    if let Some(w) = want {
        let got = v.get("stage").and_then(Value::as_str);
        if got != Some(w.as_str()) {
            return Err(stage_error(source, got, step, want));
        }
    }
    Ok(())
}
