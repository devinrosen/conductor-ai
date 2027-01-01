//! Compare a repo's `.conductor/` pipeline files with conductor-ai's own copy at a git ref.
//!
//! The reference is read from git objects (never a working tree), from a registered
//! conductor-ai checkout when it has the ref, otherwise from a cached bare clone under the
//! conductor home. See `conductor pipeline drift`.

pub mod accepted_findings;
pub mod accepted_tests;
pub mod after_review;
pub mod agent_push;
pub mod base;
pub mod bump;
pub mod cache_ttl;
pub mod changed;
pub mod commit_message;
pub mod device_on_base;
pub mod hook_context;
pub mod isolation;
pub mod models;
pub mod pin;
pub mod pipeline_types;
pub mod posted_review;
pub mod pr_body;
pub mod pr_facts;
pub mod pr_ready;
pub mod queue_config;
pub mod removed_tests;
pub mod resolve;
pub mod resources;
pub mod review_body;
pub mod review_result;
pub mod review_reviewers;
pub mod review_scope;
pub mod review_state;
pub mod schema_line;
pub mod script_extensions;
pub mod smoke;
pub mod text_scrub;
pub mod verify_run;

pub use conductor_verify::pipeline::{
    command_order, env_value, setting_names, verify_config, verify_plan,
};

pub use accepted_findings::{
    same_finding, state_at as accepted_findings_at, EndedFinding, FindingsState,
};
pub use accepted_tests::{
    AboutTest, AcceptedBy, AcceptedState, AcceptedTest, AcceptedVia, TestHistory,
};
pub use after_review::{after_review_problem, repo_root_of};
pub use agent_push::{
    process_push_env, push_env, push_warnings, resolve_agent_push, resolve_agent_push_or_refuse,
    unknown_can_push, unrefused_remotes, AgentPush,
};
pub use base::{
    asset_name, base_cache_root, base_dir_override, cached_base, check_min_conductor,
    check_min_conductor_for, default_release_url, ensure_base, fetch_base, http_download,
    local_base, local_tree_sha256, FetchedBase, BASE_DIR_ENV, RELEASE_URL_ENV,
};
pub use bump::{
    bump_in_worktree, is_base_repo, pin_on_branch, run_bump, BumpDeps, BumpOptions, BumpReport,
    CheckResults, CheckStatus, ReleaseInfo, SmokeOutcome, SmokeTicket, ValidateOutcome,
    NO_TICKETS_NOTE, SMOKE_WORKFLOWS,
};
pub use cache_ttl::{
    brief_cache_ttl, cache_ttl_env, resolve_step_cache_ttl, role_default_cache_ttl, CacheTtl,
    CacheTtlSource, StepCacheTtl, SHORT_CACHE_ENV,
};
pub use changed::{
    changed_globs, changed_reviewers, check_path_glob, ChangedGlobs, ChangedReviewer,
    ChangedReviewers,
};
pub use commit_message::{commit_message, CommitMessage, PrSnapshot};
pub use device_on_base::{
    decide as device_on_base_decide, Decision as DeviceOnBaseDecision,
    Question as DeviceOnBaseQuestion,
};
pub use env_value::{env_value, env_value_from};
pub use hook_context::{hook_context_json, HookContext, HookInputs};
pub use isolation::{
    resolve_agent_isolation, AgentIsolation, IsolationSource, AGENT_ISOLATION_ARGS,
    AGENT_ISOLATION_ENV,
};
pub use models::{
    active_model_overrides, agent_model_override, model_override_warnings, model_overrides,
    repo_slug_for_id, repo_slug_for_path, resolve_step_model, user_model_overrides, ModelOverride,
    OverrideSource, StepModel,
};
pub use pin::{
    compare_versions, parse_pipeline_toml, pin_path, read_agents_config, read_cache_ttl_config,
    read_model_overrides, read_pin, read_pin_at_ref, read_pipeline_toml, rewrite_pin,
    validate_version, AgentsConfig, CiConfig, PipelineToml, PrBodyConfig, ReleaseConfig,
    ReleaseMergeMethod, ReviewConfig, ReviewDelivery,
};
pub use posted_review::{
    read_posted_reviews, ConductorReview, PostedReviews, PostedState, ReviewContent, ReviewData,
    ReviewScope,
};
pub use pr_body::{
    pr_body, pr_body_at, replace_section, replace_smokes_section, replace_verification_section,
    PrBodyError, Section as PrBodySection, REMOVED_TESTS_HEADING, VERIFICATION_HEADING,
};
pub use pr_facts::{
    collect as collect_pr_facts, Collected as CollectedPrFacts, Database as PrFactsDatabase,
    Input as PrFactsInput, PrFacts,
};
pub use pr_ready::{check as check_pr_ready, Checked as CheckedPrReady, RulesRun as PrRulesRun};
pub use queue_config::{
    long_tool_calls, read_agent_policy, read_branch_suites, read_hold_merge_rules,
    read_queue_rules, AgentPolicy, BranchSuitesConfig, Cadence as BranchSuitesCadence,
    FinishOnApproveRule, HoldMergeRule, QueueConfig, QueueRules, MIN_GIVE_BACK_SLOT_AFTER,
};
pub use removed_tests::{removed_tests, RemovedTestsReport};
pub use resolve::{
    cached_fallback_roots, local_roots, lookup_paths, lookup_repo_root, repo_layer_is_worktree,
    resolve_conductor_subdir, resolve_conductor_subdir_for_file, worktree_layers, FetchPolicy,
    PinFollower, ResolvedBase, RunPipeline,
};
pub use resources::{
    apply_step_resources, effective_step_resources, resource_call_errors, resource_warnings,
    step_resources, BASE_COMPUTE_STEPS, BASE_EXTERNAL_STEPS, BASE_SPLIT_COMPUTE_STEPS,
};
pub(crate) use resources::{clear_agent_step_resources, clear_step_resources};
pub use review_body::{build as build_review, GitPrHistory, ReviewAnswer, ReviewBodyInput};
pub use review_result::check_review_result;
pub use review_reviewers::{read_declared_reviewers, DeclaredReviewer};
pub use review_scope::{
    decide as decide_review_scope, Acceptance, GitHistory, History, NextReview, ReasonCode,
    RequestedScope, ScopeAnswer, ScopePaths, ScopeRequest,
};
pub use review_state::{
    aggregate_text, review_state_json, sign_off_replies, Aggregate, AggregateError, GitHead,
    HeadFiles, ReviewStateFailure, SignOffReplies,
};
pub use script_extensions::script_extensions;
pub use setting_names::{old_names_in, OldSettingName};
pub use smoke::{select_smoke_repos, smoke_one_repo, smoke_worktree_name, RepoSmoke, SmokeReport};
pub use verify_config::{
    load_verify_config, parse_verify_config, AfterReview, ReaderKind, Stage, TestPattern,
    VerifyConfig, VerifyConfigError, VERIFY_CONFIG_PATH,
};
pub use verify_plan::{
    changed_paths, decide, resolve_crates, run_cargo_metadata, smoke_targets, stage_of,
    workflow_index, CrateDir, SmokePlan, SmokeSkip, SmokeTarget, VerifyPlan, WorkflowIndex,
};
pub use verify_run::acceptance::{
    run_acceptance, AcceptanceOptions, AcceptanceOutcome, AcceptanceResult, Part as AcceptancePart,
};
pub use verify_run::quick::{run_quick, QuickOutcome, QuickResult};
pub use verify_run::{run_verify, VerifyOptions, VerifyOutcome};

use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;

use runkon_flow::dsl::ScriptExtensions;
use rusqlite::Connection;
use serde::{Deserialize, Serialize};

use crate::config::Config;
use crate::error::{ConductorError, Result};
use crate::git::{check_output, git_in};
use pin::io_err;

/// The directories under `.conductor/` that hold pipeline copies. Top-level
/// `.conductor/*` files are per-repo configuration and are not compared.
pub const PIPELINE_DIRS: &[&str] = &[
    "workflows",
    "scripts",
    "agents",
    "prompts",
    "schemas",
    "tests",
];

/// Whether `dir`, the first segment under `.conductor/`, is one of [`PIPELINE_DIRS`].
pub fn is_pipeline_dir(dir: &str) -> bool {
    PIPELINE_DIRS.contains(&dir)
}

pub const BASE_OWNER: &str = "devinrosen";
pub const BASE_REPO: &str = "conductor-ai";
pub const BASE_CLONE_URL: &str = "https://github.com/devinrosen/conductor-ai";

/// Where the reference tree was read from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BaseSource {
    /// A registered conductor-ai checkout.
    Checkout,
    /// The cached bare clone under the conductor home.
    Cache,
    /// The base pinned in `.conductor/pipeline.toml`, read from the pipeline-base cache.
    Pinned,
}

impl BaseSource {
    pub fn as_str(&self) -> &'static str {
        match self {
            BaseSource::Checkout => "checkout",
            BaseSource::Cache => "cache",
            BaseSource::Pinned => "pinned",
        }
    }
}

/// A file present on both sides with different content.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Override {
    /// The repo's file, relative to `.conductor/`.
    pub path: String,
    /// The base's file this one overrides, when its name differs from [`path`](Self::path):
    /// a repo's `scripts/verify.py` overrides the base's `scripts/verify.sh` (#4127). See
    /// [`script_override_candidates`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_path: Option<String>,
    /// Lines added going from the reference to the repo's copy.
    pub added: usize,
    /// Lines removed going from the reference to the repo's copy.
    pub removed: usize,
    /// Non-UTF-8 content: no line counts.
    pub binary: bool,
    /// The base's own copy of this file changed between an earlier base (a bump's old pin,
    /// or drift's `--since`) and the reference: the override may be missing the base's
    /// change. A file the earlier base didn't have counts as changed. See
    /// [`mark_base_changes`].
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub base_changed: bool,
    /// The base's change, earlier base to reference, as a capped unified diff. `None` when
    /// not marked, or when either copy is binary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_diff: Option<String>,
}

impl Override {
    /// The base's file this one overrides: [`base_path`](Self::base_path), else
    /// [`path`](Self::path).
    pub fn base_key(&self) -> &str {
        self.base_path.as_deref().unwrap_or(&self.path)
    }

    /// The path as shown in lists: `scripts/verify.py (overrides scripts/verify.sh)` when the
    /// names differ, else the path.
    pub fn path_label(&self) -> String {
        match &self.base_path {
            Some(base) => format!("{} (overrides {base})", self.path),
            None => self.path.clone(),
        }
    }

    /// The diff size as shown in lists: `binary` or `+<added> -<removed>`.
    pub fn size_label(&self) -> String {
        if self.binary {
            "binary".to_string()
        } else {
            format!("+{} -{}", self.added, self.removed)
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DriftReport {
    pub repo_path: String,
    pub base_ref: String,
    pub base_commit: String,
    pub base_source: BaseSource,
    /// SHA-256 of the pinned base's tarball. Only set when `base_source` is `pinned`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_checksum: Option<String>,
    pub unchanged: Vec<String>,
    pub overrides: Vec<Override>,
    pub missing: Vec<String>,
    pub repo_only: Vec<String>,
    pub drift: bool,
    /// Active per-agent model overrides (#3646). Listed for information: an override is
    /// intended, so it never counts as drift.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub model_overrides: Vec<ModelOverride>,
    /// The released base version the overrides' base copies were compared with
    /// (`--since`): overrides whose base copy changed since it are marked `base_changed`
    /// and listed first.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since: Option<String>,
    /// The old setting names the repo's `pipeline.toml` and `verify.toml` use, each with its new
    /// name (#4605). Listed for information: an old name still works, so it never counts as
    /// drift.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub old_setting_names: Vec<OldSettingName>,
}

impl DriftReport {
    /// Overrides and missing files count as drift (see [`has_drift`](Self::has_drift) for the
    /// pinned-base case); unchanged copies and repo-only files don't.
    /// Build a report from a `compare` result and compute its `drift` flag.
    fn from_comparison(
        repo_root: &Path,
        base_ref: String,
        base_commit: String,
        base_source: BaseSource,
        base_checksum: Option<String>,
        (unchanged, overrides, missing, repo_only): Comparison,
    ) -> Self {
        let mut report = DriftReport {
            repo_path: repo_root.display().to_string(),
            base_ref,
            base_commit,
            base_source,
            base_checksum,
            unchanged,
            overrides,
            missing,
            repo_only,
            drift: false,
            model_overrides: Vec::new(),
            since: None,
            old_setting_names: Vec::new(),
        };
        report.drift = report.has_drift();
        report
    }

    /// Overrides count as drift. Missing files do too, except against a pinned base: a run
    /// resolves a base file the repo doesn't copy from the base, so `missing` then lists
    /// files that resolve from the base ("from base"), not drift.
    pub fn has_drift(&self) -> bool {
        !self.overrides.is_empty()
            || (self.base_source != BaseSource::Pinned && !self.missing.is_empty())
    }
}

pub type FileTree = BTreeMap<String, Vec<u8>>;

/// The installed conductor's release tag.
pub fn default_base_ref() -> String {
    format!("v{}", crate::build_info::VERSION)
}

/// Read every file under the pipeline directories of `repo_root/.conductor`, keyed by path
/// relative to `.conductor/`.
pub fn read_repo_tree(repo_root: &Path) -> Result<FileTree> {
    let root = repo_root.join(".conductor");
    if !root.is_dir() {
        return Err(ConductorError::InvalidInput(format!(
            "{} has no .conductor/ directory",
            repo_root.display()
        )));
    }
    let mut tree = FileTree::new();
    for dir in PIPELINE_DIRS {
        let path = root.join(dir);
        if path.is_dir() {
            walk(&path, dir, &mut tree)?;
        }
    }
    Ok(tree)
}

fn walk(dir: &Path, rel: &str, tree: &mut FileTree) -> Result<()> {
    let entries = std::fs::read_dir(dir).map_err(|e| io_err("read directory", dir, e))?;
    for entry in entries {
        let entry = entry.map_err(|e| io_err("read directory", dir, e))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if name == ".DS_Store" {
            continue;
        }
        let path = entry.path();
        let rel_path = format!("{rel}/{name}");
        let file_type = entry.file_type().map_err(|e| io_err("stat", &path, e))?;
        if file_type.is_dir() {
            walk(&path, &rel_path, tree)?;
        } else if file_type.is_file() {
            tree.insert(
                rel_path,
                std::fs::read(&path).map_err(|e| io_err("read", &path, e))?,
            );
        } else if file_type.is_symlink() {
            // A symlinked file is read through; a symlinked directory is not followed.
            // A symlink that points nowhere is an error, not a silently missing file.
            match std::fs::metadata(&path) {
                Ok(m) if m.is_file() => {
                    tree.insert(
                        rel_path,
                        std::fs::read(&path).map_err(|e| io_err("read", &path, e))?,
                    );
                }
                Ok(_) => {}
                Err(e) => return Err(io_err("follow symlink", &path, e)),
            }
        }
    }
    Ok(())
}

fn resolves(git_dir: &Path, base_ref: &str) -> bool {
    check_output(git_in(git_dir).args([
        "rev-parse",
        "--verify",
        "--quiet",
        &format!("{base_ref}^{{commit}}"),
    ]))
    .is_ok()
}

/// Read conductor-ai's pipeline files at `base_ref` from the git repository at `git_dir`.
/// Returns the resolved commit and the tree.
pub fn read_ref_tree(git_dir: &Path, base_ref: &str) -> Result<(String, FileTree)> {
    let out = check_output(git_in(git_dir).args([
        "rev-parse",
        "--verify",
        &format!("{base_ref}^{{commit}}"),
    ]))?;
    let commit = String::from_utf8_lossy(&out.stdout).trim().to_string();

    let mut cmd = git_in(git_dir);
    cmd.args(["ls-tree", "-r", "-z", &commit, "--"]);
    for dir in PIPELINE_DIRS {
        cmd.arg(format!(".conductor/{dir}"));
    }
    let out = check_output(&mut cmd)?;

    // Entries: `<mode> <type> <oid>\t<path>` separated by NUL.
    let mut entries: Vec<(String, String)> = Vec::new(); // (rel path, oid)
    for rec in out.stdout.split(|b| *b == 0).filter(|r| !r.is_empty()) {
        let rec = String::from_utf8_lossy(rec);
        let Some((meta, path)) = rec.split_once('\t') else {
            continue;
        };
        let mut parts = meta.split(' ');
        let (_mode, kind, oid) = (parts.next(), parts.next(), parts.next());
        if kind != Some("blob") {
            continue; // skips submodules
        }
        let (Some(oid), Some(rel)) = (oid, path.strip_prefix(".conductor/")) else {
            continue;
        };
        if rel.rsplit('/').next() == Some(".DS_Store") {
            continue;
        }
        entries.push((rel.to_string(), oid.to_string()));
    }

    let mut tree = FileTree::new();
    if entries.is_empty() {
        return Ok((commit, tree));
    }

    let mut child = git_in(git_dir)
        .args(["cat-file", "--batch"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut stdin = child.stdin.take().expect("piped stdin");
    let stdout = child.stdout.take().expect("piped stdout");
    let oids: Vec<String> = entries.iter().map(|(_, o)| o.clone()).collect();
    // Feed requests from a thread so a full stdout pipe can't deadlock us.
    let writer = std::thread::spawn(move || {
        for oid in oids {
            if writeln!(stdin, "{oid}").is_err() {
                break;
            }
        }
    });

    let mut reader = BufReader::new(stdout);
    let read_result = read_blobs(&mut reader, &entries, &mut tree);
    if read_result.is_err() {
        let _ = child.kill();
    }
    let _ = writer.join();
    let mut stderr_text = String::new();
    if let Some(mut stderr) = child.stderr.take() {
        let _ = stderr.read_to_string(&mut stderr_text);
    }
    let _ = child.wait();
    if let Err(e) = read_result {
        let stderr_text = stderr_text.trim();
        return Err(if stderr_text.is_empty() {
            e
        } else {
            ConductorError::InvalidInput(format!("{e}; git said: {stderr_text}"))
        });
    }
    Ok((commit, tree))
}

/// Read one `git cat-file --batch` response per entry into `tree`.
fn read_blobs(
    reader: &mut impl BufRead,
    entries: &[(String, String)],
    tree: &mut FileTree,
) -> Result<()> {
    for (rel, oid) in entries {
        let read_err = |e: std::io::Error| {
            ConductorError::InvalidInput(format!("failed to read blob {oid} for {rel}: {e}"))
        };
        let mut header = String::new();
        if reader.read_line(&mut header).map_err(read_err)? == 0 {
            return Err(ConductorError::InvalidInput(format!(
                "git cat-file ended early before {oid} ({rel})"
            )));
        }
        let fields: Vec<&str> = header.split_whitespace().collect();
        let size = match fields.as_slice() {
            [_, "blob", size] => size.parse::<usize>().ok(),
            _ => None,
        };
        let Some(size) = size else {
            return Err(ConductorError::InvalidInput(format!(
                "unexpected git cat-file header for {rel}: {}",
                header.trim()
            )));
        };
        let mut buf = vec![0u8; size];
        reader.read_exact(&mut buf).map_err(read_err)?;
        let mut nl = [0u8; 1];
        reader.read_exact(&mut nl).map_err(read_err)?;
        tree.insert(rel.clone(), buf);
    }
    Ok(())
}

/// The name without the ending of a base script a repo may override in any language (#4127):
/// a key `scripts/<stem>.<ending>` directly under `scripts/`, whose ending is one segment in
/// `extensions` and whose stem has no `.` and isn't a library's (`lib-*`): libraries are sourced
/// by their full name. `None` for any other key.
fn overridable_script_stem<'a>(key: &'a str, extensions: &ScriptExtensions) -> Option<&'a str> {
    let name = key.strip_prefix("scripts/")?;
    if name.contains('/') {
        return None;
    }
    let (stem, ending) = name.split_once('.')?;
    if stem.is_empty() || stem.starts_with("lib-") || ending.contains('.') {
        return None;
    }
    extensions.contains(ending).then_some(stem)
}

/// The repo files (keys of `repo`) that override the base's file `key`, the way a run finds a
/// script named without its ending (#4127). A base script `scripts/<stem>.<ending>` (see
/// [`overridable_script_stem`]) is overridden by the repo's `scripts/<stem>` when it has one,
/// else by each `scripts/<stem>.<e>` with `e` in `extensions` (the repo's effective list, see
/// [`script_extensions()`]), leaving out another file of the base's own (`base` holds the base's
/// keys). Any other key is overridden only by itself. More than one result means the repo has two
/// overrides of one script.
pub fn script_override_candidates(
    key: &str,
    base: &BTreeSet<String>,
    repo: &BTreeSet<String>,
    extensions: &ScriptExtensions,
) -> Vec<String> {
    let Some(stem) = overridable_script_stem(key, extensions) else {
        return repo.get(key).cloned().into_iter().collect();
    };
    let exact = format!("scripts/{stem}");
    if repo.contains(&exact) {
        return vec![exact];
    }
    let prefix = format!("{exact}.");
    repo.range(prefix.clone()..)
        .take_while(|k| k.starts_with(&prefix))
        .filter(|k| {
            let ending = &k[prefix.len()..];
            !ending.contains(['.', '/']) && extensions.contains(ending)
        })
        .filter(|k| k.as_str() == key || !base.contains(k.as_str()))
        .cloned()
        .collect()
}

/// The error for two or more repo files that override the base's `key`.
fn two_overrides_error(key: &str, files: &[String]) -> ConductorError {
    let named: Vec<String> = files.iter().map(|f| format!("`.conductor/{f}`")).collect();
    let (last, rest) = named.split_last().expect("two or more files");
    ConductorError::InvalidInput(format!(
        "{} and {last} both override the base's {key}; keep one",
        rest.join(", ")
    ))
}

/// The four lists of a [`compare`]: `(unchanged, overrides, missing, repo_only)`.
pub type Comparison = (Vec<String>, Vec<Override>, Vec<String>, Vec<String>);

/// Categorize files. Returns `(unchanged, overrides, missing, repo_only)`, each sorted.
///
/// A base script is matched to the repo's file of the same name with any one script ending
/// (see [`script_override_candidates`]): the repo's `scripts/verify.py` is an override of the
/// base's `scripts/verify.sh`, with [`Override::base_path`] set, and `unchanged` lists the
/// repo's file. Two repo files for one base script are an error that names both. `extensions` is
/// the repo's effective list of script endings.
pub fn compare(
    reference: &FileTree,
    repo: &FileTree,
    extensions: &ScriptExtensions,
) -> Result<Comparison> {
    let base_keys: BTreeSet<String> = reference.keys().cloned().collect();
    let repo_keys: BTreeSet<String> = repo.keys().cloned().collect();
    let mut unchanged = Vec::new();
    let mut overrides = Vec::new();
    let mut missing = Vec::new();
    let mut used = BTreeSet::new();
    for (path, base) in reference {
        let candidates = script_override_candidates(path, &base_keys, &repo_keys, extensions);
        let mine_path = match candidates.as_slice() {
            [] => {
                missing.push(path.clone());
                continue;
            }
            [one] => one,
            many => return Err(two_overrides_error(path, many)),
        };
        used.insert(mine_path.clone());
        let mine = &repo[mine_path];
        if mine == base {
            unchanged.push(mine_path.clone());
        } else {
            let mut o = diff_stat(mine_path, base, mine);
            if mine_path != path {
                o.base_path = Some(path.clone());
            }
            overrides.push(o);
        }
    }
    let repo_only = repo_keys.difference(&used).cloned().collect();
    unchanged.sort();
    overrides.sort_by(|a, b| a.path.cmp(&b.path));
    Ok((unchanged, overrides, missing, repo_only))
}

fn diff_stat(path: &str, base: &[u8], mine: &[u8]) -> Override {
    match (std::str::from_utf8(base), std::str::from_utf8(mine)) {
        (Ok(a), Ok(b)) => {
            let diff = similar::TextDiff::from_lines(a, b);
            let (mut added, mut removed) = (0, 0);
            for change in diff.iter_all_changes() {
                match change.tag() {
                    similar::ChangeTag::Insert => added += 1,
                    similar::ChangeTag::Delete => removed += 1,
                    similar::ChangeTag::Equal => {}
                }
            }
            Override {
                path: path.to_string(),
                added,
                removed,
                binary: false,
                ..Default::default()
            }
        }
        _ => Override {
            path: path.to_string(),
            binary: true,
            ..Default::default()
        },
    }
}

/// Most lines of one base diff kept in [`Override::base_diff`].
pub const MAX_BASE_DIFF_LINES: usize = 80;
/// Most characters of one base diff kept in [`Override::base_diff`].
pub const MAX_BASE_DIFF_CHARS: usize = 4000;

/// Mark each override whose base copy changed between `old_tree` (the base at `from`) and
/// `new_tree` (the reference, at `to`): its bytes differ, or `old_tree` lacks the path (the
/// base added the file since `from`). A marked override gets the base's diff, capped (see
/// [`base_diff`]). An override whose base file `new_tree` lacks is left alone. The base's
/// file is [`Override::base_key`], so a repo's `verify.py` is marked when the base's
/// `verify.sh` changed.
pub fn mark_base_changes(
    overrides: &mut [Override],
    old_tree: &FileTree,
    new_tree: &FileTree,
    from: &str,
    to: &str,
) {
    for o in overrides.iter_mut() {
        let key = o.base_key().to_string();
        let Some(new) = new_tree.get(&key) else {
            continue;
        };
        let old = old_tree.get(&key);
        if old == Some(new) {
            continue;
        }
        o.base_changed = true;
        o.base_diff = base_diff(&key, old.map(Vec::as_slice), new, from, to);
    }
}

/// Sort overrides with the base-changed ones first, each group by path.
pub fn sort_base_changed_first(overrides: &mut [Override]) {
    overrides.sort_by(base_changed_first);
}

/// The ordering [`sort_base_changed_first`] applies: base-changed first, then by path.
pub fn base_changed_first(a: &Override, b: &Override) -> std::cmp::Ordering {
    (!a.base_changed, &a.path).cmp(&(!b.base_changed, &b.path))
}

/// The unified diff (3 lines of context) of the base's copy of `path` from `old` (at `from`;
/// `None` when that base didn't have the file) to `new` (at `to`), capped at
/// [`MAX_BASE_DIFF_LINES`] lines and [`MAX_BASE_DIFF_CHARS`] characters, whichever comes
/// first; a cut diff ends with a line saying how many lines were left out. A file new in the
/// base starts with a line saying so and diffs against empty. `None` when either side is
/// not UTF-8.
pub fn base_diff(
    path: &str,
    old: Option<&[u8]>,
    new: &[u8],
    from: &str,
    to: &str,
) -> Option<String> {
    let old_text = match old {
        Some(bytes) => std::str::from_utf8(bytes).ok()?,
        None => "",
    };
    let new_text = std::str::from_utf8(new).ok()?;
    let old_label = if old.is_some() {
        format!("base {from}/{path}")
    } else {
        "/dev/null".to_string()
    };
    let new_label = format!("base {to}/{path}");
    let diff = similar::TextDiff::from_lines(old_text, new_text);
    let full = diff
        .unified_diff()
        .context_radius(3)
        .header(&old_label, &new_label)
        .to_string();

    let mut out = String::new();
    if old.is_none() {
        out.push_str(&format!("# new in the base since {from}\n"));
    }
    let lines: Vec<&str> = full.lines().collect();
    let mut chars = out.chars().count();
    let mut kept = 0;
    for line in &lines {
        let len = line.chars().count() + 1;
        if kept >= MAX_BASE_DIFF_LINES || chars + len > MAX_BASE_DIFF_CHARS {
            break;
        }
        out.push_str(line);
        out.push('\n');
        chars += len;
        kept += 1;
    }
    let cut = lines.len() - kept;
    if cut > 0 {
        out.push_str(&format!("… {cut} more line(s) not shown\n"));
    }
    Some(out)
}

/// A registered repo whose remote is conductor-ai, if any.
pub fn find_source_checkout(conn: &Connection, config: &Config) -> Result<Option<PathBuf>> {
    let repos = crate::repo::RepoManager::new(conn, config).list()?;
    Ok(repos
        .into_iter()
        .find(|r| {
            crate::github::parse_github_remote(&r.remote_url)
                .is_some_and(|(o, n)| o == BASE_OWNER && n == BASE_REPO)
                && Path::new(&r.local_path).is_dir()
        })
        .map(|r| PathBuf::from(r.local_path)))
}

/// Pick the git directory to read the reference from: the checkout when it has the ref,
/// otherwise the bare cache at `cache_dir` (cloned from `clone_url` on first use, fetched
/// when the ref doesn't resolve).
pub fn resolve_base_source(
    source_checkout: Option<&Path>,
    base_ref: &str,
    cache_dir: &Path,
    clone_url: &str,
) -> Result<(PathBuf, BaseSource)> {
    if let Some(checkout) = source_checkout {
        if resolves(checkout, base_ref) {
            return Ok((checkout.to_path_buf(), BaseSource::Checkout));
        }
    }
    let git_dir = cache_dir.to_path_buf();
    let clone_err = |e: ConductorError| {
        ConductorError::InvalidInput(format!(
            "could not read conductor-ai {base_ref}: the ref is not in a registered \
             conductor-ai checkout, and the cached clone at {} failed ({e}); the first \
             use clones {clone_url} over the network",
            cache_dir.display()
        ))
    };
    if git_dir.join("HEAD").is_file() {
        if !resolves(&git_dir, base_ref) {
            check_output(git_in(&git_dir).args([
                "fetch",
                "--tags",
                "--force",
                "origin",
                "+refs/heads/*:refs/heads/*",
            ]))
            .map_err(clone_err)?;
        }
    } else {
        let parent = cache_dir.parent().unwrap_or(Path::new("."));
        std::fs::create_dir_all(parent)?;
        check_output(git_in(parent).args([
            "clone",
            "--bare",
            clone_url,
            &cache_dir.to_string_lossy(),
        ]))
        .map_err(clone_err)?;
    }
    if !resolves(&git_dir, base_ref) {
        return Err(ConductorError::InvalidInput(format!(
            "ref '{base_ref}' not found in conductor-ai (tried a registered checkout and the \
             cached clone at {})",
            cache_dir.display()
        )));
    }
    Ok((git_dir, BaseSource::Cache))
}

/// Where the cached bare clone lives.
pub fn default_cache_dir() -> PathBuf {
    crate::config::conductor_dir()
        .join("cache")
        .join("pipeline-base")
        .join("conductor-ai.git")
}

/// Env var that overrides where the cached conductor-ai clone is cloned from (tests and
/// advanced use).
pub const BASE_URL_ENV: &str = "CONDUCTOR_PIPELINE_BASE_URL";

/// Compare `repo_root`'s pipeline files with a reference. The reference is, in order: the
/// git ref `base` when given; the base pinned in `.conductor/pipeline.toml` (fetched into
/// the pipeline-base cache on first use); the installed conductor's tag. Owns the
/// source-checkout lookup, the cache dirs and the URL overrides, so every consumer (CLI,
/// MCP) resolves them the same way. `conn` is optional: without it no registered checkout
/// is used and the cached clone is read. With `since` (a released base version, fetched
/// like a pin), overrides whose base copy changed between it and the reference are marked
/// (see [`mark_base_changes`]) and listed first.
pub fn drift_for_repo(
    conn: Option<&Connection>,
    config: &Config,
    repo_root: &Path,
    base: Option<&str>,
    since: Option<&str>,
) -> Result<DriftReport> {
    drift_for_repo_with(conn, config, repo_root, base, since, &http_download)
}

/// [`drift_for_repo`] with an injectable downloader for the pinned base's and the `since`
/// base's release assets.
pub fn drift_for_repo_with(
    conn: Option<&Connection>,
    config: &Config,
    repo_root: &Path,
    base: Option<&str>,
    since: Option<&str>,
    download: base::Downloader<'_>,
) -> Result<DriftReport> {
    if let Some(since) = since {
        validate_version(since)?;
    }
    let (mut report, reference) = drift_files_for_repo(conn, config, repo_root, base, download)?;
    if let Some(since) = since {
        let earlier = fetch_base(
            &base_cache_root(),
            since,
            &default_release_url(),
            false,
            download,
        )?;
        let earlier_tree = read_repo_tree(&earlier.path)?;
        let to = report.base_ref.clone();
        mark_base_changes(&mut report.overrides, &earlier_tree, &reference, since, &to);
        sort_base_changed_first(&mut report.overrides);
        report.since = Some(since.to_string());
    }
    report.model_overrides = repo_model_overrides(conn, config, repo_root)?;
    report.old_setting_names = old_names_in(repo_root);
    Ok(report)
}

/// The active model overrides of the repo at `repo_root`: its `pipeline.toml` `[models]` and,
/// when `conn` finds the registered repo, the user's `[repos.<slug>.models]`.
fn repo_model_overrides(
    conn: Option<&Connection>,
    config: &Config,
    repo_root: &Path,
) -> Result<Vec<ModelOverride>> {
    let repo = read_model_overrides(repo_root)?.unwrap_or_default();
    let slug = match conn {
        Some(conn) => repo_slug_for_path(conn, config, repo_root)?,
        None => None,
    };
    Ok(active_model_overrides(
        &repo,
        user_model_overrides(config, slug.as_deref()),
    ))
}

/// [`drift_for_repo_with`] without the model overrides or the `since` marks. Also returns
/// the reference tree.
fn drift_files_for_repo(
    conn: Option<&Connection>,
    config: &Config,
    repo_root: &Path,
    base: Option<&str>,
    download: base::Downloader<'_>,
) -> Result<(DriftReport, FileTree)> {
    if base.is_none() {
        // An invalid pipeline.toml is an error, never a silent fallback.
        if let Some(fetched) = ensure_base(
            repo_root,
            &base_cache_root(),
            &default_release_url(),
            download,
        )? {
            return drift_against_base(repo_root, &fetched);
        }
    }
    let source_checkout = match conn {
        Some(conn) => find_source_checkout(conn, config)?,
        None => None,
    };
    let base_ref = base.map(str::to_string).unwrap_or_else(default_base_ref);
    let clone_url = std::env::var(BASE_URL_ENV).unwrap_or_else(|_| BASE_CLONE_URL.to_string());
    drift(
        repo_root,
        &base_ref,
        source_checkout.as_deref(),
        &default_cache_dir(),
        &clone_url,
    )
}

/// The script endings `repo_root`'s own `pipeline.toml` gives.
fn own_script_extensions(repo_root: &Path) -> Result<ScriptExtensions> {
    script_extensions(repo_root, repo_root)
}

/// Compare `repo_root`'s pipeline files with a fetched pipeline base, returning the base's
/// tree with the report.
pub fn drift_against_base(
    repo_root: &Path,
    fetched: &FetchedBase,
) -> Result<(DriftReport, FileTree)> {
    let repo_tree = read_repo_tree(repo_root)?;
    let base_tree = read_repo_tree(&fetched.path)?;
    let comparison = compare(&base_tree, &repo_tree, &own_script_extensions(repo_root)?)?;
    let report = DriftReport::from_comparison(
        repo_root,
        fetched.version.clone(),
        fetched.commit.clone(),
        BaseSource::Pinned,
        Some(fetched.sha256.clone()),
        comparison,
    );
    Ok((report, base_tree))
}

/// Compare `repo_root`'s pipeline files with conductor-ai's at `base_ref`, returning the
/// reference tree with the report.
pub fn drift(
    repo_root: &Path,
    base_ref: &str,
    source_checkout: Option<&Path>,
    cache_dir: &Path,
    clone_url: &str,
) -> Result<(DriftReport, FileTree)> {
    let repo_tree = read_repo_tree(repo_root)?;
    let (git_dir, source) = resolve_base_source(source_checkout, base_ref, cache_dir, clone_url)?;
    let (commit, ref_tree) = read_ref_tree(&git_dir, base_ref)?;
    let comparison = compare(&ref_tree, &repo_tree, &own_script_extensions(repo_root)?)?;
    let report = DriftReport::from_comparison(
        repo_root,
        base_ref.to_string(),
        commit,
        source,
        None,
        comparison,
    );
    Ok((report, ref_tree))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_helpers::{git_fixture, write_fixture};

    fn tree(files: &[(&str, &[u8])]) -> FileTree {
        files
            .iter()
            .map(|(p, c)| (p.to_string(), c.to_vec()))
            .collect()
    }

    /// [`compare`] with the default script endings.
    fn compare_std(reference: &FileTree, repo: &FileTree) -> Result<Comparison> {
        compare(reference, repo, &ScriptExtensions::default())
    }

    /// A fixture "conductor-ai" repo tagged v9.9.9.
    fn fixture_base() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        git_fixture(dir.path(), &["init", "-q", "-b", "main"]);
        write_fixture(dir.path(), ".conductor/scripts/same.sh", b"echo same\n");
        write_fixture(dir.path(), ".conductor/workflows/t.wf", b"a\nb\nc\n");
        write_fixture(dir.path(), ".conductor/agents/gone.md", b"agent\n");
        write_fixture(dir.path(), ".conductor/prompts/bin.bin", [0, 159, 146, 150]);
        write_fixture(dir.path(), ".conductor/config.toml", b"top = 1\n");
        write_fixture(dir.path(), "src/ignored.rs", b"x\n");
        git_fixture(dir.path(), &["add", "-A"]);
        git_fixture(dir.path(), &["commit", "-q", "-m", "base"]);
        git_fixture(dir.path(), &["tag", "v9.9.9"]);
        dir
    }

    fn fixture_repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        write_fixture(dir.path(), ".conductor/scripts/same.sh", b"echo same\n");
        write_fixture(dir.path(), ".conductor/workflows/t.wf", b"a\nB\nc\nd\n");
        write_fixture(dir.path(), ".conductor/prompts/bin.bin", [0, 1, 2]);
        write_fixture(dir.path(), ".conductor/prompts/mine.md", b"mine\n");
        write_fixture(dir.path(), ".conductor/config.toml", b"top = 2\n");
        write_fixture(dir.path(), ".conductor/scripts/.DS_Store", b"junk");
        dir
    }

    #[test]
    fn compare_sorts_into_categories() {
        let reference = tree(&[
            ("a", b"1\n"),
            ("b", b"1\n2\n"),
            ("c", b"x\n"),
            ("d", &[0xff]),
        ]);
        let repo = tree(&[
            ("a", b"1\n"),
            ("b", b"1\n3\n4\n"),
            ("d", &[0xfe]),
            ("z", b""),
        ]);
        let (unchanged, overrides, missing, repo_only) = compare_std(&reference, &repo).unwrap();
        assert_eq!(unchanged, ["a"]);
        assert_eq!(missing, ["c"]);
        assert_eq!(repo_only, ["z"]);
        assert_eq!(
            overrides,
            [
                Override {
                    path: "b".into(),
                    added: 2,
                    removed: 1,
                    binary: false,
                    ..Default::default()
                },
                Override {
                    path: "d".into(),
                    added: 0,
                    removed: 0,
                    binary: true,
                    ..Default::default()
                },
            ]
        );
    }

    #[test]
    fn compare_matches_a_script_in_another_language() {
        let reference = tree(&[
            ("scripts/verify.sh", b"base\n"),
            ("scripts/same.sh", b"same\n"),
            ("workflows/t.wf", b"wf\n"),
        ]);
        let repo = tree(&[
            ("scripts/verify.py", b"mine\n"),
            ("scripts/same.rb", b"same\n"),
            ("workflows/t.py", b"not a script override\n"),
        ]);
        let (unchanged, overrides, missing, repo_only) = compare_std(&reference, &repo).unwrap();
        assert_eq!(unchanged, ["scripts/same.rb"]);
        assert_eq!(missing, ["workflows/t.wf"]);
        assert_eq!(repo_only, ["workflows/t.py"]);
        assert_eq!(overrides.len(), 1);
        assert_eq!(overrides[0].path, "scripts/verify.py");
        assert_eq!(overrides[0].base_path.as_deref(), Some("scripts/verify.sh"));
        assert_eq!(overrides[0].base_key(), "scripts/verify.sh");
        assert_eq!(
            overrides[0].path_label(),
            "scripts/verify.py (overrides scripts/verify.sh)"
        );
        // The exact name leaves base_path out of the JSON.
        let (_, exact, _, _) =
            compare_std(&reference, &tree(&[("scripts/verify.sh", b"mine\n")])).unwrap();
        assert_eq!(exact[0].base_path, None);
        let json = serde_json::to_value(&exact[0]).unwrap();
        assert!(json.get("base_path").is_none(), "{json}");
    }

    #[test]
    fn compare_two_overrides_of_one_script_is_an_error_naming_both() {
        let reference = tree(&[("scripts/verify.sh", b"base\n")]);
        let repo = tree(&[("scripts/verify.sh", b"a\n"), ("scripts/verify.py", b"b\n")]);
        let err = compare_std(&reference, &repo).unwrap_err().to_string();
        assert!(err.contains("`.conductor/scripts/verify.py`"), "{err}");
        assert!(err.contains("`.conductor/scripts/verify.sh`"), "{err}");
        assert!(err.contains("scripts/verify.sh; keep one"), "{err}");
    }

    #[test]
    fn compare_matches_an_added_extension_only_with_the_key() {
        let kts = ScriptExtensions::with_extras(["kts"]).unwrap();
        let reference = tree(&[("scripts/x.sh", b"base\n")]);
        let repo = tree(&[("scripts/x.kts", b"mine\n")]);
        let (_, overrides, missing, repo_only) = compare(&reference, &repo, &kts).unwrap();
        assert_eq!(overrides[0].path, "scripts/x.kts");
        assert_eq!(overrides[0].base_path.as_deref(), Some("scripts/x.sh"));
        assert!(missing.is_empty() && repo_only.is_empty());

        let (_, overrides, missing, repo_only) = compare_std(&reference, &repo).unwrap();
        assert!(overrides.is_empty(), "{overrides:?}");
        assert_eq!(missing, ["scripts/x.sh"]);
        assert_eq!(repo_only, ["scripts/x.kts"]);

        // Both files are two overrides of one script with the key.
        let both = tree(&[("scripts/x.sh", b"a\n"), ("scripts/x.kts", b"b\n")]);
        let err = compare(&reference, &both, &kts).unwrap_err().to_string();
        assert!(err.contains("x.kts") && err.contains("keep one"), "{err}");
        assert!(compare_std(&reference, &both).is_ok());
    }

    #[test]
    fn drift_reads_the_repos_own_script_extensions() {
        let base = fixture_base();
        let repo = tempfile::tempdir().unwrap();
        write_fixture(repo.path(), ".conductor/scripts/same.kts", b"mine\n");
        let run = || {
            let cache = tempfile::tempdir().unwrap();
            drift(
                repo.path(),
                "v9.9.9",
                Some(base.path()),
                cache.path(),
                "http://unused",
            )
            .unwrap()
            .0
        };
        assert!(run().overrides.is_empty());
        write_fixture(
            repo.path(),
            ".conductor/pipeline.toml",
            "[scripts]\nextensions = [\"kts\"]\n",
        );
        let report = run();
        assert_eq!(report.overrides.len(), 1, "{:?}", report.overrides);
        assert_eq!(report.overrides[0].path, "scripts/same.kts");
    }

    /// lib-path.sh's fallback list, used when the engine doesn't set
    /// `RUNKON_SCRIPT_EXTENSIONS`, is a copy of runkon's.
    #[test]
    fn lib_path_fallback_list_equals_the_default_script_endings() {
        let lib = include_str!("../../../.conductor/scripts/lib-path.sh");
        let list = lib
            .lines()
            .find_map(|l| l.strip_prefix("LIB_PATH_SCRIPT_ENDINGS=\""))
            .and_then(|l| l.strip_suffix('"'))
            .expect("lib-path.sh sets LIB_PATH_SCRIPT_ENDINGS");
        assert_eq!(list, ScriptExtensions::default().to_string());
    }

    #[test]
    fn compare_keeps_libraries_backups_and_other_files_exact() {
        let reference = tree(&[
            ("scripts/lib-x.sh", b"lib\n"),
            ("scripts/run.sh", b"run\n"),
            ("agents/a.md", b"a\n"),
        ]);
        let repo = tree(&[
            ("scripts/lib-x.py", b"lib\n"),
            ("scripts/run.sh.bak", b"run\n"),
            ("scripts/.run.sh", b"run\n"),
            ("scripts/run.md", b"run\n"),
            ("agents/a.txt", b"a\n"),
        ]);
        let (unchanged, overrides, missing, repo_only) = compare_std(&reference, &repo).unwrap();
        assert!(
            unchanged.is_empty() && overrides.is_empty(),
            "{unchanged:?} {overrides:?}"
        );
        assert_eq!(
            missing,
            ["agents/a.md", "scripts/lib-x.sh", "scripts/run.sh"]
        );
        assert_eq!(repo_only.len(), 5);
    }

    #[test]
    fn compare_prefers_the_name_without_an_ending() {
        let reference = tree(&[("scripts/run.sh", b"run\n")]);
        let repo = tree(&[("scripts/run", b"mine\n"), ("scripts/run.py", b"other\n")]);
        let (_, overrides, _, repo_only) = compare_std(&reference, &repo).unwrap();
        assert_eq!(overrides[0].path, "scripts/run");
        assert_eq!(repo_only, ["scripts/run.py"]);
    }

    #[test]
    fn mark_base_changes_marks_an_override_in_another_language() {
        let old = tree(&[("scripts/x.sh", b"v1\n"), ("scripts/y.sh", b"same\n")]);
        let new = tree(&[("scripts/x.sh", b"v2\n"), ("scripts/y.sh", b"same\n")]);
        let mut overrides = vec![
            Override {
                path: "scripts/x.py".into(),
                base_path: Some("scripts/x.sh".into()),
                ..Default::default()
            },
            Override {
                path: "scripts/y.py".into(),
                base_path: Some("scripts/y.sh".into()),
                ..Default::default()
            },
        ];
        mark_base_changes(&mut overrides, &old, &new, "0.25.0", "0.26.0");
        assert!(overrides[0].base_changed);
        let diff = overrides[0].base_diff.as_deref().unwrap();
        assert!(diff.contains("--- base 0.25.0/scripts/x.sh"), "{diff}");
        assert!(!overrides[1].base_changed);
    }

    #[test]
    fn read_repo_tree_scope() {
        let repo = fixture_repo();
        write_fixture(repo.path(), ".conductor/workflows/x/agents/y.md", b"y");
        write_fixture(repo.path(), ".conductor/other/skip.txt", b"s");
        let t = read_repo_tree(repo.path()).unwrap();
        let keys: Vec<&str> = t.keys().map(String::as_str).collect();
        assert_eq!(
            keys,
            [
                "prompts/bin.bin",
                "prompts/mine.md",
                "scripts/same.sh",
                "workflows/t.wf",
                "workflows/x/agents/y.md"
            ]
        );
    }

    #[test]
    fn read_repo_tree_requires_conductor_dir() {
        let dir = tempfile::tempdir().unwrap();
        let err = read_repo_tree(dir.path()).unwrap_err().to_string();
        assert!(err.contains("no .conductor/ directory"), "{err}");
    }

    #[test]
    fn read_ref_tree_reads_blobs_intact() {
        let base = fixture_base();
        let (commit, t) = read_ref_tree(base.path(), "v9.9.9").unwrap();
        assert_eq!(commit.len(), 40);
        assert_eq!(t["prompts/bin.bin"], vec![0, 159, 146, 150]);
        assert_eq!(t["workflows/t.wf"], b"a\nb\nc\n");
        assert!(!t.contains_key("config.toml"));
        assert_eq!(t.len(), 4);
    }

    #[test]
    fn drift_end_to_end_with_checkout() {
        let base = fixture_base();
        let repo = fixture_repo();
        let cache = tempfile::tempdir().unwrap();
        let (report, _) = drift(
            repo.path(),
            "v9.9.9",
            Some(base.path()),
            &cache.path().join("c.git"),
            "unused",
        )
        .unwrap();
        assert_eq!(report.base_source, BaseSource::Checkout);
        assert_eq!(report.unchanged, ["scripts/same.sh"]);
        assert_eq!(report.missing, ["agents/gone.md"]);
        assert_eq!(report.repo_only, ["prompts/mine.md"]);
        let paths: Vec<&str> = report.overrides.iter().map(|o| o.path.as_str()).collect();
        assert_eq!(paths, ["prompts/bin.bin", "workflows/t.wf"]);
        assert!(report.drift);

        // An identical tree has no drift.
        let same = tempfile::tempdir().unwrap();
        write_fixture(same.path(), ".conductor/scripts/same.sh", b"echo same\n");
        write_fixture(same.path(), ".conductor/workflows/t.wf", b"a\nb\nc\n");
        write_fixture(same.path(), ".conductor/agents/gone.md", b"agent\n");
        write_fixture(
            same.path(),
            ".conductor/prompts/bin.bin",
            [0, 159, 146, 150],
        );
        let (report, _) = drift(
            same.path(),
            "v9.9.9",
            Some(base.path()),
            &cache.path().join("c.git"),
            "unused",
        )
        .unwrap();
        assert!(!report.drift);
        assert_eq!(report.unchanged.len(), 4);
    }

    #[test]
    fn cache_clone_and_fetch_on_new_tag() {
        let base = fixture_base();
        let cache = tempfile::tempdir().unwrap();
        let cache_dir = cache.path().join("cache").join("c.git");
        let url = base.path().to_string_lossy().into_owned();

        // A checkout lacking the ref falls back to the cache.
        let other = tempfile::tempdir().unwrap();
        git_fixture(other.path(), &["init", "-q", "-b", "main"]);
        let (dir, source) =
            resolve_base_source(Some(other.path()), "v9.9.9", &cache_dir, &url).unwrap();
        assert_eq!(source, BaseSource::Cache);
        assert_eq!(dir, cache_dir);

        // A tag created after the clone is fetched.
        write_fixture(base.path(), ".conductor/scripts/new.sh", b"new\n");
        git_fixture(base.path(), &["add", "-A"]);
        git_fixture(base.path(), &["commit", "-q", "-m", "more"]);
        git_fixture(base.path(), &["tag", "v9.9.10"]);
        let repo = fixture_repo();
        let (report, _) = drift(repo.path(), "v9.9.10", None, &cache_dir, &url).unwrap();
        assert_eq!(report.base_source, BaseSource::Cache);
        assert!(report.missing.contains(&"scripts/new.sh".to_string()));

        let err = drift(repo.path(), "v0.0.0-nope", None, &cache_dir, &url)
            .unwrap_err()
            .to_string();
        assert!(err.contains("v0.0.0-nope"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn dangling_symlink_is_an_error_naming_the_path() {
        let dir = tempfile::tempdir().unwrap();
        write_fixture(dir.path(), ".conductor/scripts/ok.sh", "echo\n");
        std::os::unix::fs::symlink(
            dir.path().join("nowhere"),
            dir.path().join(".conductor/scripts/dangling.sh"),
        )
        .unwrap();
        let err = read_repo_tree(dir.path()).unwrap_err().to_string();
        assert!(err.contains("dangling.sh"), "{err}");
    }

    #[test]
    fn read_blobs_reports_the_blob_on_truncated_output() {
        let entries = vec![("scripts/a.sh".to_string(), "abc123".to_string())];
        let mut tree = FileTree::new();
        let mut short: &[u8] = b"abc123 blob 10\nhi";
        let err = read_blobs(&mut short, &entries, &mut tree)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("abc123") && err.contains("scripts/a.sh"),
            "{err}"
        );
    }

    #[test]
    fn pinned_repo_compares_with_the_fetched_base() {
        use base::tests::{good_tarball, serve};
        let home = tempfile::tempdir().unwrap();
        let tar = good_tarball("0.24.0");
        let sum = base::sha256_hex(&tar);
        let calls = std::cell::Cell::new(0);
        let dl = serve(&tar, sum.clone(), &calls);
        let repo = tempfile::tempdir().unwrap();
        write_fixture(
            repo.path(),
            ".conductor/pipeline.toml",
            "base = \"0.24.0\"\n",
        );
        write_fixture(
            repo.path(),
            ".conductor/scripts/verify.sh",
            "#!/bin/bash\necho hi\n",
        );
        write_fixture(repo.path(), ".conductor/workflows/x.wf", "local edit\n");
        write_fixture(repo.path(), ".conductor/scripts/mine.sh", "mine\n");

        let fetched = fetch_base(
            &home.path().join("pipeline-base"),
            "0.24.0",
            "http://x",
            false,
            &dl,
        )
        .unwrap();
        let (report, _) = drift_against_base(repo.path(), &fetched).unwrap();
        assert_eq!(report.base_source, BaseSource::Pinned);
        assert_eq!(report.base_ref, "0.24.0");
        assert_eq!(report.base_commit, "abc123");
        assert_eq!(report.base_checksum.as_deref(), Some(sum.as_str()));
        assert_eq!(report.unchanged, ["scripts/verify.sh"]);
        assert_eq!(report.repo_only, ["scripts/mine.sh"]);
        assert_eq!(report.overrides.len(), 1);
        assert!(report.drift);
    }

    #[test]
    fn drift_lists_model_overrides_without_counting_them() {
        let version = "8.6.46";
        resolve::install_fixture_base(
            &base_cache_root(),
            version,
            &[("agents/implement.md", "---\nmodel: base-model\n---\nbase\n")],
        );
        let repo = tempfile::tempdir().unwrap();
        write_fixture(
            repo.path(),
            ".conductor/pipeline.toml",
            format!("base = \"{version}\"\n\n[models]\nimplement = \"claude-opus-5-5\"\n"),
        );
        let never = |_: &str| -> Result<Vec<u8>> { panic!("network used") };
        let report =
            drift_for_repo_with(None, &Config::default(), repo.path(), None, None, &never).unwrap();
        assert_eq!(report.base_source, BaseSource::Pinned);
        assert!(!report.drift, "{report:?}");
        assert_eq!(
            report.model_overrides,
            [ModelOverride {
                agent: "implement".into(),
                model: "claude-opus-5-5".into(),
                source: OverrideSource::PipelineToml,
                shadows: None,
            }]
        );
    }

    #[test]
    fn explicit_base_ignores_the_pin_and_invalid_pin_is_an_error() {
        let base = fixture_base();
        let repo = fixture_repo();
        write_fixture(
            repo.path(),
            ".conductor/pipeline.toml",
            "base = \"0.24.0\"\nbogus = 1\n",
        );
        let never = |_: &str| -> Result<Vec<u8>> { panic!("network used") };
        let config = Config::default();
        // With no --base the invalid pin is reported.
        let err = drift_for_repo_with(None, &config, repo.path(), None, None, &never)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("bogus") && err.contains("pipeline.toml"),
            "{err}"
        );
        // With --base the pin is not consulted: the git path runs (and fails on this ref).
        let url = base.path().to_string_lossy().into_owned();
        std::env::set_var(BASE_URL_ENV, &url);
        let err = drift_for_repo_with(
            None,
            &config,
            repo.path(),
            Some("v0.0.0-nope"),
            None,
            &never,
        )
        .unwrap_err()
        .to_string();
        std::env::remove_var(BASE_URL_ENV);
        assert!(err.contains("v0.0.0-nope"), "{err}");
    }

    fn marked(overrides: &[Override]) -> Vec<(&str, bool)> {
        overrides
            .iter()
            .map(|o| (o.path.as_str(), o.base_changed))
            .collect()
    }

    fn overrides_for(paths: &[&str]) -> Vec<Override> {
        paths
            .iter()
            .map(|p| Override {
                path: p.to_string(),
                ..Default::default()
            })
            .collect()
    }

    #[test]
    fn mark_base_changes_compares_two_base_trees() {
        let old = tree(&[
            (
                "scripts/changed.sh",
                b"a
b
c
",
            ),
            (
                "scripts/same.sh",
                b"same
",
            ),
            ("prompts/bin.bin", &[0, 159, 146, 150]),
        ]);
        let new = tree(&[
            (
                "scripts/changed.sh",
                b"a
B
c
",
            ),
            (
                "scripts/same.sh",
                b"same
",
            ),
            (
                "scripts/added.sh",
                b"new
",
            ),
            ("prompts/bin.bin", &[0, 159, 146, 151]),
        ]);
        let mut overrides = overrides_for(&[
            "prompts/bin.bin",
            "scripts/added.sh",
            "scripts/changed.sh",
            "scripts/not-in-base.sh",
            "scripts/same.sh",
        ]);
        mark_base_changes(&mut overrides, &old, &new, "0.25.0", "0.26.0");
        assert_eq!(
            marked(&overrides),
            [
                ("prompts/bin.bin", true),
                ("scripts/added.sh", true),
                ("scripts/changed.sh", true),
                ("scripts/not-in-base.sh", false),
                ("scripts/same.sh", false),
            ]
        );
        // Binary content: marked, no diff.
        assert_eq!(overrides[0].base_diff, None);
        // New in the base: says so and diffs against empty.
        let added = overrides[1].base_diff.as_deref().unwrap();
        assert!(
            added.starts_with("# new in the base since 0.25.0\n"),
            "{added}"
        );
        assert!(added.contains("--- /dev/null\n"), "{added}");
        assert!(
            added.contains("+++ base 0.26.0/scripts/added.sh\n"),
            "{added}"
        );
        assert!(added.contains("\n+new\n"), "{added}");
        // Changed: the base's own change, old to new.
        let changed = overrides[2].base_diff.as_deref().unwrap();
        assert!(
            changed.starts_with(
                "--- base 0.25.0/scripts/changed.sh\n+++ base 0.26.0/scripts/changed.sh\n"
            ),
            "{changed}"
        );
        assert!(changed.contains("\n-b\n+B\n"), "{changed}");
        // Unmarked ones carry nothing.
        assert_eq!(overrides[3].base_diff, None);
        assert_eq!(overrides[4].base_diff, None);

        // An unmarked override serializes without the new fields.
        let json = serde_json::to_value(&overrides[4]).unwrap();
        assert!(json.get("base_changed").is_none(), "{json}");
        assert!(json.get("base_diff").is_none(), "{json}");
        let json = serde_json::to_value(&overrides[2]).unwrap();
        assert_eq!(json["base_changed"], true);

        sort_base_changed_first(&mut overrides);
        assert_eq!(
            marked(&overrides),
            [
                ("prompts/bin.bin", true),
                ("scripts/added.sh", true),
                ("scripts/changed.sh", true),
                ("scripts/not-in-base.sh", false),
                ("scripts/same.sh", false),
            ]
        );
    }

    #[test]
    fn a_long_base_diff_is_cut_with_a_note() {
        let old: String = (0..200).map(|i| format!("line {i}\n")).collect();
        let new: String = (0..200).map(|i| format!("LINE {i}\n")).collect();
        let diff = base_diff(
            "scripts/x.sh",
            Some(old.as_bytes()),
            new.as_bytes(),
            "1.0.0",
            "1.1.0",
        )
        .unwrap();
        let lines: Vec<&str> = diff.lines().collect();
        assert_eq!(lines.len(), MAX_BASE_DIFF_LINES + 1, "{diff}");
        assert!(diff.chars().count() <= MAX_BASE_DIFF_CHARS + 40, "{diff}");
        // 2 header lines, 1 hunk header, 400 changed lines.
        let total = 403;
        assert_eq!(
            lines.last().unwrap(),
            &format!("… {} more line(s) not shown", total - MAX_BASE_DIFF_LINES)
        );

        // The character cap cuts long lines first.
        let old = format!("{}\n", "a".repeat(3000));
        let new = format!("{}\n", "b".repeat(3000));
        let diff = base_diff(
            "scripts/x.sh",
            Some(old.as_bytes()),
            new.as_bytes(),
            "1.0.0",
            "1.1.0",
        )
        .unwrap();
        assert!(
            diff.chars().count() <= MAX_BASE_DIFF_CHARS + 40,
            "{}",
            diff.len()
        );
        assert!(diff.ends_with("… 1 more line(s) not shown\n"), "{diff}");

        // A short diff is whole.
        let diff = base_diff("scripts/x.sh", Some(b"a\n"), b"b\n", "1.0.0", "1.1.0").unwrap();
        assert!(!diff.contains("not shown"), "{diff}");
    }

    #[test]
    fn drift_since_marks_overrides_whose_base_copy_changed() {
        let (since, pinned) = ("8.7.1", "8.7.2");
        resolve::install_fixture_base(
            &base_cache_root(),
            since,
            &[
                ("scripts/changed.sh", "echo old\n"),
                ("scripts/same.sh", "echo same\n"),
            ],
        );
        resolve::install_fixture_base(
            &base_cache_root(),
            pinned,
            &[
                ("scripts/changed.sh", "echo new\n"),
                ("scripts/same.sh", "echo same\n"),
            ],
        );
        let repo = tempfile::tempdir().unwrap();
        write_fixture(
            repo.path(),
            ".conductor/pipeline.toml",
            format!("base = \"{pinned}\"\n"),
        );
        write_fixture(repo.path(), ".conductor/scripts/changed.sh", "mine\n");
        write_fixture(repo.path(), ".conductor/scripts/same.sh", "mine too\n");
        let never = |_: &str| -> Result<Vec<u8>> { panic!("network used") };
        let config = Config::default();

        // Without --since nothing is marked.
        let plain = drift_for_repo_with(None, &config, repo.path(), None, None, &never).unwrap();
        assert_eq!(plain.since, None);
        assert!(plain.overrides.iter().all(|o| !o.base_changed));
        let json = serde_json::to_value(&plain).unwrap();
        assert!(json.get("since").is_none(), "{json}");

        let report =
            drift_for_repo_with(None, &config, repo.path(), None, Some(since), &never).unwrap();
        assert_eq!(report.since.as_deref(), Some(since));
        assert_eq!(
            marked(&report.overrides),
            [("scripts/changed.sh", true), ("scripts/same.sh", false)]
        );
        let diff = report.overrides[0].base_diff.as_deref().unwrap();
        assert!(diff.contains("-echo old\n+echo new\n"), "{diff}");
        assert!(
            diff.contains(&format!("+++ base {pinned}/scripts/changed.sh")),
            "{diff}"
        );
        assert!(report.drift);

        // An invalid version is refused before anything is read.
        let err = drift_for_repo_with(None, &config, repo.path(), None, Some("nope"), &never)
            .unwrap_err()
            .to_string();
        assert!(err.contains("nope"), "{err}");
    }
}
