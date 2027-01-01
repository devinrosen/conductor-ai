//! Which checks the pipeline's `verify.sh` runs for a change (#3706), behind
//! `conductor pipeline verify-plan`.
//!
//! The decision is [`decide`], a pure function of the changed paths, the parsed
//! [`VerifyConfig`], the resolved crates and an index of which workflows call which. It
//! replaced verify.sh's `printf … | grep -qE` conditions (#3692: under `pipefail` a matching
//! `grep -q` could read as "no match" and skip the smokes) and smoke-workflows.sh's walk up the
//! callers. Every path test is a plain prefix or suffix comparison, so a templates directory
//! whose name holds regex metacharacters matches only literally.
//!
//! The I/O that gathers the inputs is kept apart: [`changed_paths`] (git merge-base, diff and
//! untracked files), [`resolve_crates`] (`cargo metadata`, through a runner the caller passes)
//! and [`workflow_index`] (the top-level `.conductor/workflows/*.wf` files). verify.sh and
//! smoke-workflows.sh still run every check themselves.
//!
//! `[[test_when]]` entries (#3785) are matched here too, with [`path_glob_matches`], and
//! listed in the plan as [`TestWhenPlan`]s, so verify.sh runs the matched ones and records
//! the others as skipped. A match keeps the plan from skipping.
//!
//! `[path_tests]` (#4204): a crate selected only because a changed path falls under a
//! `[path_tests]` key runs only that key's nextest filter, without clippy ([`CrateFilter`]).
//! Any other reason to select the crate (one of its own files, `Cargo.toml`/`Cargo.lock`, a
//! `[path_crates]` match, an unknown diff) runs its whole suite and clippy.

use std::collections::{BTreeSet, HashSet};
use std::path::Path;
use std::process::Command;

use serde::Serialize;

use super::verify_config::{ReaderKind, Stage, VerifyConfig};
use super::verify_run::script_near::NAME as NEAR_SCRIPT_TESTS;

/// The workflows directory, relative to the repo root.
const WORKFLOWS_DIR: &str = ".conductor/workflows";

/// The skip message of a cargo-mode plan with nothing to check.
pub const SKIP_CARGO: &str = "no Rust or pipeline changes; checks skipped.";
/// The skip message of a command-mode plan with nothing to check.
pub const SKIP_COMMANDS: &str = "no code or pipeline changes; checks skipped.";
/// The name prefix of verify's `[[test_when]]` checks (#3785). `pr_body` finds their skips
/// by it.
pub const TEST_WHEN_CHECK_PREFIX: &str = "test_when: ";
/// The name prefix of an early device check (#4470), `run_early` in place of `run`.
pub(crate) const TEST_WHEN_EARLY_CHECK_PREFIX: &str = "test_when (early): ";

/// A cargo workspace member verify can check.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CrateDir {
    pub name: String,
    /// The directory relative to the repo root, `.` for a root package.
    pub dir: String,
}

impl CrateDir {
    pub fn new(name: &str, dir: &str) -> Self {
        Self {
            name: name.to_string(),
            dir: dir.to_string(),
        }
    }
}

/// One top-level `.conductor/workflows/*.wf` file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WorkflowFile {
    /// The file name without `.wf`.
    pub stem: String,
    /// The name on its first `workflow <name>` line, else the stem.
    pub name: String,
    /// The workflows its `call workflow <name>` lines name, sorted and unique.
    pub callees: Vec<String>,
}

/// The workflow files that exist in the repo, for the smoke targets.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct WorkflowIndex {
    pub files: Vec<WorkflowFile>,
}

impl WorkflowIndex {
    fn by_stem(&self, stem: &str) -> Option<&WorkflowFile> {
        self.files.iter().find(|f| f.stem == stem)
    }
}

/// A workflow to smoke, with why: `changed`, `calls X` or `calls X, which <X's reason>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SmokeTarget {
    pub workflow: String,
    pub reason: String,
}

/// A changed template with no workflow of its name in the repo: named, not smoked.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SmokeSkip {
    /// `template <stem>`.
    pub workflow: String,
    pub detail: String,
}

/// A `[[test_when]]` entry (#3785) with its check name and whether the change matched it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TestWhenPlan {
    /// The check name: `test_when: <run>`, cut to 60 characters like `vc_cmd_label`, with
    /// ` (2)`, ` (3)`… when it repeats an earlier entry's.
    pub name: String,
    pub run: String,
    pub repeat: u32,
    pub paths: Vec<String>,
    /// A changed path matches one of `paths`, or the diff is unknown.
    pub matched: bool,
    /// The stage it runs in (#4114): `test` or `device`.
    pub stage: Stage,
    /// How its output is read; `None`: by exit code.
    pub reader: Option<ReaderKind>,
    /// Its own time limit in seconds, if set.
    pub timeout: Option<u64>,
    /// The early device check (#4470), run in place of `run` by `pipeline verify --early`.
    pub run_early: Option<String>,
    /// The early check's name: `test_when (early): <run_early>`, cut and numbered like `name`.
    /// No full check has it, so an early pass never stands for `run` as evidence.
    pub early_name: Option<String>,
}

impl TestWhenPlan {
    /// The note of an entry the change didn't match: the one wording every skip of it uses.
    pub fn unmatched_note(&self) -> String {
        format!("skipped: no change under {}", self.paths.join(", "))
    }
}

/// A crate that runs only the tests a `[path_tests]` filter selects (#4204): `cargo nextest
/// run -p <krate> -E <filter>`, and no clippy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CrateFilter {
    pub krate: String,
    /// The nextest filter expression; several matched keys' filters joined as `(a) | (b)`.
    pub filter: String,
}

/// What verify runs for a change.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct VerifyPlan {
    /// The changed files could not be listed: every check runs (the fail-safe).
    pub unknown_diff: bool,
    /// Set when nothing needs checking: verify passes with this message.
    pub skip: Option<String>,
    /// `[commands]` is configured (#3625): no cargo.
    pub command_mode: bool,
    /// Cargo mode and not skipped: the build stage (and fmt) run. Its compile check is `test
    /// targets compile` when crates are tested (#4205); `cargo build` runs for the bin
    /// validate and the smokes use, or when nothing else compiles the code.
    pub build: bool,
    /// The crates to test, in `all_crates` order; each is linted too unless it is in
    /// `filters`.
    pub crates: Vec<String>,
    /// The crates of `crates` that run only a `[path_tests]` filter and no clippy (#4204), in
    /// `all_crates` order.
    pub filters: Vec<CrateFilter>,
    /// Every checked crate.
    pub all_crates: Vec<String>,
    /// `conductor workflow validate --all` runs.
    pub validate: bool,
    /// A workflow or template changed: the dry-run smokes run (`smokes` may still be empty,
    /// for a deleted workflow).
    pub smoke: bool,
    pub smokes: Vec<SmokeTarget>,
    pub smoke_skips: Vec<SmokeSkip>,
    /// `.conductor/tests/run.sh` runs.
    pub script_tests: bool,
    /// Command mode: the configured commands run.
    pub commands: bool,
    /// The merge base the diff was taken against, when git listed it.
    pub merge_base: Option<String>,
    /// The changed and untracked files.
    pub changed: Vec<String>,
    /// Warnings for stderr, without a `WARNING: ` prefix.
    pub warnings: Vec<String>,
    /// The `[[test_when]]` entries in config order, matched or not (#3785).
    pub test_when: Vec<TestWhenPlan>,
}

impl VerifyPlan {
    /// The `[path_tests]` filter `krate` runs with, `None` for a whole-suite run.
    pub fn filter_for(&self, krate: &str) -> Option<&str> {
        self.filters
            .iter()
            .find(|f| f.krate == krate)
            .map(|f| f.filter.as_str())
    }

    /// The crates clippy runs on: `crates` without the filtered ones.
    pub fn clippy_crates(&self) -> Vec<String> {
        self.crates
            .iter()
            .filter(|c| self.filter_for(c).is_none())
            .cloned()
            .collect()
    }
}

/// The smoke targets alone (`verify-plan --smokes-only`, for smoke-workflows.sh).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SmokePlan {
    pub smokes: Vec<SmokeTarget>,
    pub smoke_skips: Vec<SmokeSkip>,
}

/// Blank lines dropped and repeats removed, first occurrence first.
pub fn normalize_paths<S: AsRef<str>>(paths: &[S]) -> Vec<String> {
    let mut seen = HashSet::new();
    paths
        .iter()
        .map(|p| p.as_ref())
        .filter(|p| !p.is_empty() && seen.insert(*p))
        .map(str::to_string)
        .collect()
}

fn basename(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// `.rs` files, `Cargo.toml`, `Cargo.lock` (and so `build.rs`).
fn is_rust_file(path: &str) -> bool {
    path.ends_with(".rs") || matches!(basename(path), "Cargo.toml" | "Cargo.lock")
}

/// `path` is directly in `dir` (no deeper `/`) with a non-empty name ending in `suffix`;
/// returns that file's stem.
fn direct_child<'a>(path: &'a str, dir: &str, suffix: &str) -> Option<&'a str> {
    let rest = path.strip_prefix(dir)?.strip_prefix('/')?;
    if rest.contains('/') {
        return None;
    }
    rest.strip_suffix(suffix)
}

fn under(path: &str, dir: &str) -> bool {
    !dir.is_empty()
        && path
            .strip_prefix(dir)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// A change that runs `workflow validate`: anything under `.conductor/` or the templates
/// directory.
fn is_pipeline_file(path: &str, templates: &str) -> bool {
    path.starts_with(".conductor/") || under(path, templates)
}

/// A change that runs the smokes: a top-level `.conductor/workflows/<x>.wf` or
/// `<templates>/<x>.wft`.
fn is_smoke_trigger(path: &str, templates: &str) -> bool {
    direct_child(path, WORKFLOWS_DIR, ".wf").is_some_and(|s| !s.is_empty())
        || (!templates.is_empty()
            && direct_child(path, templates, ".wft").is_some_and(|s| !s.is_empty()))
}

/// Command mode's code (#3625): anything outside `.conductor/` that isn't Markdown.
fn is_command_code(path: &str) -> bool {
    !path.starts_with(".conductor/") && !path.ends_with(".md")
}

/// `path` is what the plan counts as code (#4116): a change to it runs checks. Cargo mode: a
/// Rust file, a pipeline file, or a `[path_crates]` or `[path_tests]` key's path. Command
/// mode: a pipeline file, or anything outside `.conductor/` that isn't Markdown.
pub(crate) fn counts_as_code(path: &str, cfg: &VerifyConfig) -> bool {
    let templates = cfg.templates.as_str();
    if is_pipeline_file(path, templates) {
        return true;
    }
    if cfg.commands.is_some() {
        return is_command_code(path);
    }
    is_rust_file(path)
        || !path_crates_of(path, cfg).is_empty()
        || !path_tests_of(path, cfg).is_empty()
}

fn is_script_test_file(path: &str) -> bool {
    path.starts_with(".conductor/scripts/") || path.starts_with(".conductor/tests/")
}

/// The crate `path` belongs to: the one whose dir is its longest prefix (`.` matches every
/// path, with length 0).
pub fn crate_of<'a>(path: &str, crates: &'a [CrateDir]) -> Option<&'a str> {
    let mut best: Option<(&str, usize)> = None;
    for c in crates {
        let len = if c.dir == "." {
            0
        } else if under(path, &c.dir) {
            c.dir.len()
        } else {
            continue;
        };
        let better = match best {
            None => true,
            Some((_, l)) => len > l,
        };
        if better {
            best = Some((c.name.as_str(), len));
        }
    }
    best.map(|(n, _)| n)
}

/// The crates `[path_crates]` maps `path` to: every key equal to it or a directory prefix of
/// it (`.conductor` matches `.conductor/x`, not `.conductorx/x`).
pub fn path_crates_of<'a>(path: &str, cfg: &'a VerifyConfig) -> Vec<&'a str> {
    cfg.path_crates
        .iter()
        .filter(|l| path == l.key || under(path, &l.key))
        .flat_map(|l| l.values.iter().map(String::as_str))
        .collect()
}

/// The `(crate, filter)` pairs `[path_tests]` maps `path` to (#4204), with the same prefix
/// match as [`path_crates_of`].
pub fn path_tests_of<'a>(path: &str, cfg: &'a VerifyConfig) -> Vec<(&'a str, &'a str)> {
    cfg.path_tests
        .iter()
        .filter(|t| path == t.key || under(path, &t.key))
        .flat_map(|t| t.filters.iter().map(|(c, f)| (c.as_str(), f.as_str())))
        .collect()
}

/// `path` matches the `**`-style glob `pattern` (#3785). A `**` segment matches zero or more
/// whole segments; `*` matches any run of characters within one segment and `?` one
/// character other than `/`; everything else is literal and case-sensitive. A trailing `/`
/// means `/**`, so `ui/` matches everything under `ui`.
pub fn path_glob_matches(pattern: &str, path: &str) -> bool {
    let owned;
    let pattern = if pattern.ends_with('/') {
        owned = format!("{pattern}**");
        owned.as_str()
    } else {
        pattern
    };
    let pat: Vec<&str> = pattern.split('/').collect();
    let segs: Vec<&str> = path.split('/').collect();
    segments_match(&pat, &segs)
}

fn segments_match(pat: &[&str], segs: &[&str]) -> bool {
    match pat.split_first() {
        None => segs.is_empty(),
        Some((&"**", rest)) => (0..=segs.len()).any(|i| segments_match(rest, &segs[i..])),
        Some((p, rest)) => match segs.split_first() {
            Some((s, srest)) => {
                let p: Vec<char> = p.chars().collect();
                let s: Vec<char> = s.chars().collect();
                segment_matches(&p, &s) && segments_match(rest, srest)
            }
            None => false,
        },
    }
}

/// One segment against one glob segment: `*` any run, `?` one character.
fn segment_matches(p: &[char], s: &[char]) -> bool {
    match p.split_first() {
        None => s.is_empty(),
        Some(('*', rest)) => (0..=s.len()).any(|i| segment_matches(rest, &s[i..])),
        Some(('?', rest)) => !s.is_empty() && segment_matches(rest, &s[1..]),
        Some((c, rest)) => s.first() == Some(c) && segment_matches(rest, &s[1..]),
    }
}

/// `test_when: <run>` with `run` cut to 60 characters (59 and `…`), as `vc_cmd_label`
/// in lib-verify-config.sh cuts a command check's name.
fn test_when_label(run: &str) -> String {
    format!("{TEST_WHEN_CHECK_PREFIX}{}", cut_command(run))
}

/// `run` cut to 60 characters (59 and `…`).
fn cut_command(run: &str) -> String {
    if run.chars().count() <= 60 {
        run.to_string()
    } else {
        let mut c: String = run.chars().take(59).collect();
        c.push('…');
        c
    }
}

/// A name from `base` no earlier check has: `base`, else `base (2)`, `base (3)`…
fn unique_name(base: String, used: &mut HashSet<String>) -> String {
    let mut name = base.clone();
    let mut n = 2;
    while used.contains(&name) {
        name = format!("{base} ({n})");
        n += 1;
    }
    used.insert(name.clone());
    name
}

/// The config's `[[test_when]]` entries with unique check names, each matched when
/// `changed` is `None` (an unknown diff runs them all) or a changed path matches.
fn test_when_plans(cfg: &VerifyConfig, changed: Option<&[String]>) -> Vec<TestWhenPlan> {
    let mut used: HashSet<String> = HashSet::new();
    cfg.test_when
        .iter()
        .map(|t| {
            let name = unique_name(test_when_label(&t.run), &mut used);
            let early_name = t.run_early.as_deref().map(|e| {
                unique_name(
                    format!("{TEST_WHEN_EARLY_CHECK_PREFIX}{}", cut_command(e)),
                    &mut used,
                )
            });
            let matched = changed.is_none_or(|changed| {
                changed
                    .iter()
                    .any(|p| t.paths.iter().any(|g| path_glob_matches(g, p)))
            });
            TestWhenPlan {
                name,
                run: t.run.clone(),
                repeat: t.repeat,
                paths: t.paths.clone(),
                matched,
                stage: t.stage,
                reader: t.reader,
                timeout: t.timeout,
                run_early: t.run_early.clone(),
                early_name,
            }
        })
        .collect()
}

/// Decide the plan. `changed` is `None` when the diff failed: the fail-safe plan, every
/// crate, validate, the script tests, the commands and every `[[test_when]]` entry, with
/// `unknown_diff`. A matched `[[test_when]]` entry keeps the plan from skipping.
pub fn decide(
    changed: Option<&[String]>,
    cfg: &VerifyConfig,
    crates: &[CrateDir],
    wf: &WorkflowIndex,
) -> VerifyPlan {
    let command_mode = cfg.commands.is_some();
    let all_crates: Vec<String> = crates.iter().map(|c| c.name.clone()).collect();
    let mut plan = VerifyPlan {
        unknown_diff: false,
        skip: None,
        command_mode,
        build: !command_mode,
        crates: Vec::new(),
        filters: Vec::new(),
        all_crates: all_crates.clone(),
        validate: false,
        smoke: false,
        smokes: Vec::new(),
        smoke_skips: Vec::new(),
        script_tests: false,
        commands: false,
        merge_base: None,
        changed: Vec::new(),
        warnings: Vec::new(),
        test_when: Vec::new(),
    };
    let Some(changed) = changed else {
        plan.test_when = test_when_plans(cfg, None);
        plan.unknown_diff = true;
        plan.crates = all_crates;
        plan.validate = true;
        plan.script_tests = true;
        plan.commands = command_mode;
        return plan;
    };
    let changed = normalize_paths(changed);
    let templates = cfg.templates.as_str();
    plan.test_when = test_when_plans(cfg, Some(changed.as_slice()));
    let test_when_matched = plan.test_when.iter().any(|t| t.matched);

    plan.validate = changed.iter().any(|p| is_pipeline_file(p, templates));
    plan.smoke = changed.iter().any(|p| is_smoke_trigger(p, templates));
    plan.script_tests = changed.iter().any(|p| is_script_test_file(p));
    if plan.smoke {
        let (smokes, skips) = smoke_targets(&changed, templates, wf);
        plan.smokes = smokes;
        plan.smoke_skips = skips;
    }

    if command_mode {
        plan.commands = changed.iter().any(|p| is_command_code(p));
        if !plan.commands && !plan.validate && !test_when_matched {
            plan.skip = Some(SKIP_COMMANDS.to_string());
        }
        plan.changed = changed;
        return plan;
    }

    let hits: BTreeSet<&str> = changed
        .iter()
        .flat_map(|p| path_crates_of(p, cfg))
        .collect();
    // [path_tests] (#4204): crate -> its filters, each once, in the order first matched.
    let mut test_hits: Vec<(&str, Vec<&str>)> = Vec::new();
    for (krate, filter) in changed.iter().flat_map(|p| path_tests_of(p, cfg)) {
        match test_hits.iter_mut().find(|(c, _)| *c == krate) {
            Some((_, filters)) => {
                if !filters.contains(&filter) {
                    filters.push(filter);
                }
            }
            None => test_hits.push((krate, vec![filter])),
        }
    }
    let rust: Vec<&str> = changed
        .iter()
        .map(String::as_str)
        .filter(|p| is_rust_file(p))
        .collect();
    if rust.is_empty()
        && !plan.validate
        && hits.is_empty()
        && test_hits.is_empty()
        && !test_when_matched
    {
        plan.skip = Some(SKIP_CARGO.to_string());
        plan.build = false;
        plan.changed = changed;
        return plan;
    }
    if rust
        .iter()
        .any(|p| matches!(*p, "Cargo.toml" | "Cargo.lock"))
    {
        plan.crates = all_crates;
    } else if !rust.is_empty() || !hits.is_empty() || !test_hits.is_empty() {
        // A crate selected by its own files or [path_crates] runs whole; one selected only by
        // [path_tests] runs filtered.
        let mut full: HashSet<&str> = hits.iter().copied().collect();
        full.extend(rust.iter().filter_map(|p| crate_of(p, crates)));
        for c in &all_crates {
            if full.contains(c.as_str()) {
                plan.crates.push(c.clone());
            } else if let Some((_, filters)) = test_hits.iter().find(|(k, _)| *k == c.as_str()) {
                plan.crates.push(c.clone());
                plan.filters.push(CrateFilter {
                    krate: c.clone(),
                    filter: join_filters(filters),
                });
            }
        }
    }
    // Otherwise pipeline files or a matched [[test_when]] only: build, validate when a
    // pipeline file changed, no per-crate checks.
    plan.changed = changed;
    plan
}

/// One nextest filter expression from several: a single one as written, more as
/// `(a) | (b)`.
fn join_filters(filters: &[&str]) -> String {
    match filters {
        [one] => (*one).to_string(),
        _ => filters
            .iter()
            .map(|f| format!("({f})"))
            .collect::<Vec<_>>()
            .join(" | "),
    }
}

/// The workflows to smoke for `changed` and the templates skipped by name, as
/// smoke-workflows.sh listed them (#3453, #3473):
///
/// - each changed top-level `.conductor/workflows/<x>.wf` that still exists, under its
///   workflow name, and each changed `<templates>/<x>.wft` whose `<x>.wf` exists; reason
///   `changed`, names sorted and unique;
/// - a `.wft` with no `.wf` of its stem is a [`SmokeSkip`];
/// - then their callers, breadth-first, each once with the shortest chain: a round's
///   frontier is sorted, and a caller is listed on first discovery. A self-call is ignored.
pub fn smoke_targets(
    changed: &[String],
    templates: &str,
    wf: &WorkflowIndex,
) -> (Vec<SmokeTarget>, Vec<SmokeSkip>) {
    let mut names: BTreeSet<String> = BTreeSet::new();
    let mut skips: Vec<SmokeSkip> = Vec::new();
    for path in normalize_paths(changed) {
        if let Some(stem) = direct_child(&path, WORKFLOWS_DIR, ".wf") {
            if let Some(f) = wf.by_stem(stem) {
                names.insert(f.name.clone());
            }
        } else if !templates.is_empty() {
            if let Some(stem) = direct_child(&path, templates, ".wft") {
                match wf.by_stem(stem) {
                    Some(f) => {
                        names.insert(f.name.clone());
                    }
                    None => skips.push(SmokeSkip {
                        workflow: format!("template {stem}"),
                        detail: format!(
                            "template {stem} has no workflow in this repo (covered by validate --templates)"
                        ),
                    }),
                }
            }
        }
    }

    let changed_names: Vec<String> = names.into_iter().collect();
    let mut targets: Vec<SmokeTarget> = changed_names
        .iter()
        .map(|n| SmokeTarget {
            workflow: n.clone(),
            reason: "changed".to_string(),
        })
        .collect();
    targets.extend(caller_walk(&changed_names, &call_edges(wf)));
    (targets, skips)
}

/// Every `(caller, callee)` pair of the index, self-calls left out. Files whose name starts
/// with `.` are skipped, as the shell's `*.wf` glob skipped them.
pub fn call_edges(wf: &WorkflowIndex) -> Vec<(String, String)> {
    let mut edges = Vec::new();
    for f in &wf.files {
        if f.stem.starts_with('.') {
            continue;
        }
        for callee in &f.callees {
            if *callee != f.name {
                edges.push((f.name.clone(), callee.clone()));
            }
        }
    }
    edges
}

/// The callers of `start` (sorted, unique), transitively, breadth-first over `edges`
/// (`(caller, callee)`), each once in discovery order with the shortest chain as its reason.
/// `start` itself is never listed; the visited set also ends call loops.
pub fn caller_walk(start: &[String], edges: &[(String, String)]) -> Vec<SmokeTarget> {
    let start_set: HashSet<&str> = start.iter().map(String::as_str).collect();
    let mut visited: HashSet<String> = start.iter().cloned().collect();
    let mut found: Vec<SmokeTarget> = Vec::new();
    let mut frontier: Vec<String> = start
        .iter()
        .cloned()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    while !frontier.is_empty() {
        let mut next: BTreeSet<String> = BTreeSet::new();
        for c in &frontier {
            let reason = if start_set.contains(c.as_str()) {
                format!("calls {c}")
            } else {
                let prev = found
                    .iter()
                    .find(|t| t.workflow == *c)
                    .map(|t| t.reason.as_str())
                    .unwrap_or_default();
                format!("calls {c}, which {prev}")
            };
            let callers: BTreeSet<&str> = edges
                .iter()
                .filter(|(_, callee)| callee == c)
                .map(|(caller, _)| caller.as_str())
                .collect();
            for p in callers {
                if !visited.insert(p.to_string()) {
                    continue;
                }
                found.push(SmokeTarget {
                    workflow: p.to_string(),
                    reason: reason.clone(),
                });
                next.insert(p.to_string());
            }
        }
        frontier = next.into_iter().collect();
    }
    found
}

// --- stages (#4114) -----------------------------------------------------------------------

/// The checks that belong to no single stage: a config error is recorded by whichever stage
/// meets it, and the schema tripwire runs around every stage.
pub const CROSS_STAGE_CHECKS: &[&str] = &["verify config", "conductor database schema"];

/// The stage check `check` of a verify run with `plan` belongs to, `None` for the
/// [`CROSS_STAGE_CHECKS`] and a name verify never records. The runner and the "each check in
/// exactly one stage" test both use it.
///
/// | Stage    | Cargo mode                                                     | Command mode |
/// |----------|----------------------------------------------------------------|--------------|
/// | `lint`   | `cargo fmt`, `cargo clippy -p <crate>`, `pipeline command order` | `lint: …`, `pipeline command order` |
/// | `build`  | `test targets compile`, `pending snapshots`, `cargo build` (`--bin <X>` or the fallback, #4205), `conductor workflow validate` | `build`, validate |
/// | `test`   | `cargo nextest -p <crate>` (with `-E <filter>` for a `[path_tests]` crate), `flaky tests`, script tests, smokes, `[[test_when]]` | `test: …`, script tests, smokes, `[[test_when]]` |
/// | `device` | `[[test_when]]` with `stage = "device"`                        | `device: …`, those `[[test_when]]` |
pub fn stage_of(check: &str, plan: &VerifyPlan) -> Option<Stage> {
    if let Some(t) = plan.test_when.iter().find(|t| t.name == check) {
        return Some(t.stage);
    }
    if CROSS_STAGE_CHECKS.contains(&check) {
        return None;
    }
    match check {
        "cargo fmt" | super::command_order::CHECK_NAME => return Some(Stage::Lint),
        "cargo build"
        | "build"
        | "test targets compile"
        | "pending snapshots"
        | "conductor workflow validate" => return Some(Stage::Build),
        "flaky tests" | "pipeline script tests" | "workflow smokes" | NEAR_SCRIPT_TESTS => {
            return Some(Stage::Test)
        }
        _ => {}
    }
    let prefixed = [
        ("cargo clippy -p ", Stage::Lint),
        ("lint: ", Stage::Lint),
        ("cargo nextest -p ", Stage::Test),
        ("test: ", Stage::Test),
        ("device: ", Stage::Device),
    ];
    prefixed
        .iter()
        .find(|(p, _)| check.starts_with(p))
        .map(|(_, s)| *s)
}

// --- reading the inputs ------------------------------------------------------------------

/// POSIX `[[:space:]]`.
fn is_space(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n' | '\x0b' | '\x0c' | '\r')
}

fn is_name_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-')
}

/// `rest` after `keyword` and at least one space, else `None`.
fn after_keyword<'a>(s: &'a str, keyword: &str) -> Option<&'a str> {
    let rest = s.strip_prefix(keyword)?;
    let trimmed = rest.trim_start_matches(is_space);
    (trimmed.len() < rest.len()).then_some(trimmed)
}

/// The leading run of name characters of `s` and what follows it; `None` when empty.
fn take_name(s: &str) -> Option<(&str, &str)> {
    let end = s.find(|c: char| !is_name_char(c)).unwrap_or(s.len());
    (end > 0).then(|| s.split_at(end))
}

/// The name of a `workflow <name>` line (`^\s*workflow\s+([A-Za-z0-9_.-]+)`).
pub fn workflow_line_name(line: &str) -> Option<&str> {
    let rest = after_keyword(line.trim_start_matches(is_space), "workflow")?;
    take_name(rest).map(|(n, _)| n)
}

/// The callee of a `call workflow <name>` line
/// (`^\s*call\s+workflow\s+([A-Za-z0-9_.-]+)([\s{].*)?$`): the name must end the line or be
/// followed by a space or `{`, so `call workflow child-x` never names `child`.
pub fn call_line_callee(line: &str) -> Option<&str> {
    let rest = after_keyword(line.trim_start_matches(is_space), "call")?;
    let rest = after_keyword(rest, "workflow")?;
    let (name, tail) = take_name(rest)?;
    match tail.chars().next() {
        None => Some(name),
        Some(c) if is_space(c) || c == '{' => Some(name),
        Some(_) => None,
    }
}

/// Parse one `.wf` file's text.
pub fn parse_workflow_file(stem: &str, text: &str) -> WorkflowFile {
    let name = text
        .lines()
        .find_map(workflow_line_name)
        .unwrap_or(stem)
        .to_string();
    let callees: BTreeSet<String> = text
        .lines()
        .filter_map(call_line_callee)
        .map(str::to_string)
        .collect();
    WorkflowFile {
        stem: stem.to_string(),
        name,
        callees: callees.into_iter().collect(),
    }
}

/// The top-level `.conductor/workflows/*.wf` files under `repo_root` that exist, by file
/// name, and a warning for each directory, entry or file that could not be read (such a
/// workflow is missing from the index, so its callers may go unsmoked). A missing directory
/// is an empty index with no warning.
pub fn workflow_index(repo_root: &Path) -> (WorkflowIndex, Vec<String>) {
    let dir = repo_root.join(WORKFLOWS_DIR);
    let mut warnings = Vec::new();
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return (WorkflowIndex::default(), warnings);
        }
        Err(e) => {
            warnings.push(format!(
                "could not read {}: {e}; workflow callers may be missed",
                dir.display()
            ));
            return (WorkflowIndex::default(), warnings);
        }
    };
    let mut files: Vec<WorkflowFile> = Vec::new();
    for entry in entries {
        let e = match entry {
            Ok(e) => e,
            Err(err) => {
                warnings.push(format!(
                    "could not read an entry of {}: {err}; workflow callers may be missed",
                    dir.display()
                ));
                continue;
            }
        };
        let file_name = e.file_name().to_string_lossy().into_owned();
        let Some(stem) = file_name.strip_suffix(".wf") else {
            continue;
        };
        let path = e.path();
        if !path.is_file() {
            continue;
        }
        match std::fs::read(&path) {
            Ok(bytes) => files.push(parse_workflow_file(stem, &String::from_utf8_lossy(&bytes))),
            Err(err) => warnings.push(format!(
                "could not read {}: {err}; workflow callers may be missed",
                path.display()
            )),
        }
    }
    files.sort_by(|a, b| a.stem.cmp(&b.stem));
    (WorkflowIndex { files }, warnings)
}

/// Run git in `repo_root`; the error names the command, the repo and git's stderr (or its
/// exit status when stderr is empty).
pub fn git(repo_root: &Path, args: &[&str]) -> Result<String, String> {
    let cmd = format!("git {}", args.join(" "));
    let out = Command::new("git")
        .args(args)
        .current_dir(repo_root)
        .output()
        .map_err(|e| format!("could not run `{cmd}` in {}: {e}", repo_root.display()))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        let detail = if stderr.is_empty() {
            format!("exited with {}", out.status)
        } else {
            stderr
        };
        return Err(format!(
            "`{cmd}` failed in {}: {detail}",
            repo_root.display()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// The merge base with `base` (`origin/<base>`, then `<base>`) and the files changed since
/// it plus the untracked ones, as verify.sh listed them. `Err` carries the warning to print;
/// the caller then plans every check.
pub fn changed_paths(repo_root: &Path, base: &str) -> Result<(String, Vec<String>), String> {
    let merge_base = git(
        repo_root,
        &["merge-base", "HEAD", &format!("origin/{base}")],
    )
    .or_else(|origin_err| {
        git(repo_root, &["merge-base", "HEAD", base])
            .map_err(|local_err| format!("{origin_err}; {local_err}"))
    })
    .map(|s| s.trim().to_string())
    .and_then(|s| {
        if s.is_empty() {
            Err("git merge-base printed nothing".to_string())
        } else {
            Ok(s)
        }
    })
    .map_err(|e| format!("could not find the merge base with {base}: {e}; checking every crate"))?;
    let diff = git(repo_root, &["diff", "--name-only", &merge_base])
        .map_err(|e| format!("git could not list the changed files: {e}; checking every crate"))?;
    let untracked = git(repo_root, &["ls-files", "--others", "--exclude-standard"])
        .map_err(|e| format!("git could not list the changed files: {e}; checking every crate"))?;
    let all: Vec<&str> = diff.lines().chain(untracked.lines()).collect();
    Ok((merge_base, normalize_paths(&all)))
}

/// `cargo metadata --no-deps --format-version 1` in `repo_root`: its stdout, or its stderr
/// (or the spawn error) on failure.
pub fn run_cargo_metadata(repo_root: &Path) -> Result<String, String> {
    let out = Command::new("cargo")
        .args(["metadata", "--no-deps", "--format-version", "1"])
        .current_dir(repo_root)
        .output()
        .map_err(|e| format!("could not run cargo: {e}"))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        let err = String::from_utf8_lossy(&out.stderr).into_owned();
        Err(if err.trim().is_empty() {
            String::from_utf8_lossy(&out.stdout).into_owned()
        } else {
            err
        })
    }
}

/// The workspace members of a `cargo metadata` document, `.` for a root package.
pub fn metadata_members(json: &str) -> Result<Vec<CrateDir>, String> {
    let v: serde_json::Value = serde_json::from_str(json).map_err(|e| e.to_string())?;
    let root = v["workspace_root"]
        .as_str()
        .ok_or("cargo metadata has no workspace_root")?;
    let packages = v["packages"]
        .as_array()
        .ok_or("cargo metadata has no packages")?;
    let mut members = Vec::new();
    for p in packages {
        let name = p["name"].as_str().ok_or("a package has no name")?;
        let manifest = p["manifest_path"]
            .as_str()
            .ok_or("a package has no manifest_path")?;
        let dir = manifest.strip_suffix("/Cargo.toml").unwrap_or(manifest);
        let rel = if dir == root {
            ".".to_string()
        } else {
            dir.strip_prefix(&format!("{root}/"))
                .unwrap_or(dir)
                .to_string()
        };
        members.push(CrateDir::new(name, &rel));
    }
    Ok(members)
}

/// The last `n` non-empty lines of `s`, newline-joined.
fn tail_lines(s: &str, n: usize) -> String {
    let lines: Vec<&str> = s.lines().filter(|l| !l.trim().is_empty()).collect();
    lines[lines.len().saturating_sub(n)..].join("\n")
}

/// The crates verify checks, as `vc_resolve_crates` resolved them: the workspace members
/// from `metadata`, filtered and ordered by `crates` when configured. Returns the crates and
/// any warnings. An error when a configured crate is not a member, when `metadata` fails
/// and no `crates` list is configured (verify fails closed), or when a `[path_crates]` or
/// `[path_tests]` crate is not a checked crate (verify_config checks that itself when
/// `crates` is set).
/// With `crates` set and a failing `metadata`, each crate's dir is its name, with a warning.
/// Command mode has no crates and runs nothing.
pub fn resolve_crates(
    cfg: &VerifyConfig,
    metadata: impl FnOnce() -> Result<String, String>,
) -> Result<(Vec<CrateDir>, Vec<String>), String> {
    if cfg.commands.is_some() {
        return Ok((Vec::new(), Vec::new()));
    }
    let members = metadata().and_then(|json| metadata_members(&json));
    let mut warnings = Vec::new();
    let crates = match (&cfg.crates, members) {
        (Some(names), Ok(members)) => {
            let mut out = Vec::new();
            for name in names {
                let Some(found) = members.iter().rev().find(|m| m.name == *name) else {
                    let listed: Vec<&str> = members.iter().map(|m| m.name.as_str()).collect();
                    return Err(format!(
                        "{}: crate `{name}` is not a workspace member (cargo metadata lists: {})",
                        cfg.config_file,
                        listed.join(" ")
                    ));
                };
                out.push(found.clone());
            }
            out
        }
        (Some(names), Err(e)) => {
            warnings.push(format!(
                "cargo metadata failed; assuming each configured crate's directory is its name (a crate whose directory differs from its name will not match its changed files): {}",
                tail_lines(&e, 3)
            ));
            names.iter().map(|n| CrateDir::new(n, n)).collect()
        }
        (None, Err(e)) => {
            return Err(format!(
                "cargo metadata failed, so the workspace crates are unknown (set `crates` in .conductor/verify.toml to skip it): {}",
                tail_lines(&e, 5)
            ));
        }
        (None, Ok(members)) => members,
    };
    if cfg.crates.is_none() {
        let names: Vec<&str> = crates.iter().map(|c| c.name.as_str()).collect();
        for l in &cfg.path_crates {
            for c in &l.values {
                if !names.contains(&c.as_str()) {
                    return Err(format!(
                        "{}: [path_crates] \"{}\" lists `{c}`, which is not a checked crate (checked: {})",
                        cfg.config_file,
                        l.key,
                        names.join(" ")
                    ));
                }
            }
        }
        for t in &cfg.path_tests {
            for (c, _) in &t.filters {
                if !names.contains(&c.as_str()) {
                    return Err(format!(
                        "{}: [path_tests] \"{}\" lists `{c}`, which is not a checked crate (checked: {})",
                        cfg.config_file,
                        t.key,
                        names.join(" ")
                    ));
                }
            }
        }
    }
    Ok((crates, warnings))
}

#[cfg(test)]
mod tests;
