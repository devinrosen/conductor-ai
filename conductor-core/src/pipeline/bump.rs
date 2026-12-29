//! `conductor pipeline bump`: move a repo from its pinned pipeline base X to a newer base Y
//! and open the PR (#3593).
//!
//! The bump runs in a conductor worktree: it rewrites the pin, deletes every repo file
//! identical to Y's copy, lists the overrides that remain, runs the validate and smoke
//! checks, and only when they pass commits `.conductor/`, pushes and opens the PR. The
//! checks and the publishing are injected ([`BumpDeps`]) so the logic runs without the
//! network, `gh` or the `conductor` binary.

use std::cmp::Ordering;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use rusqlite::Connection;
use serde::{Deserialize, Serialize};

use super::base::{check_min_conductor, fetch_base, Downloader, FetchedBase};
use super::pin::{
    compare_versions, pin_path, read_pin, read_pin_at_ref, rewrite_pin, validate_version, PIN_FILE,
};
use super::schema_line::rewrite_schema_line;
use super::verify_config::VERIFY_CONFIG_PATH;
use super::{
    base_changed_first, drift_against_base, mark_base_changes, read_repo_tree, FileTree, Override,
    BASE_OWNER, BASE_REPO,
};
use crate::config::Config;
use crate::error::{ConductorError, Result};
use crate::git::{check_output, git_in};
use crate::pipeline::pin::io_err;

/// The workflows whose dry-run smokes a bump runs.
pub const SMOKE_WORKFLOWS: &[&str] = &[
    "ticket-to-pr",
    "iterate-pr",
    "review-pr",
    "quick-fix-pr",
    "verify-and-merge",
];

/// Most characters of one version's release notes kept in the PR body.
const MAX_NOTES_CHARS: usize = 8000;
/// A PR body longer than this drops the release notes' text for links (GitHub's limit is 65536).
const MAX_BODY_CHARS: usize = 60_000;

/// The result of one check.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CheckStatus {
    Pass,
    Fail,
    /// Not run, for example because a required input has no value. A skip doesn't block.
    Skip,
}

/// One workflow's dry-run smoke. Mirrors the JSON object `conductor workflow validate
/// <name> --dry-run --json` prints; only the fields the bump uses.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SmokeOutcome {
    pub workflow: String,
    pub status: CheckStatus,
    #[serde(default)]
    pub run_id: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub missing_inputs: Vec<String>,
    #[serde(default)]
    pub warnings: Vec<String>,
    /// An explanation the bump adds, for example why a ticket smoke has no ticket.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// Why a smoke needing `ticket_id` was skipped when the bump had no ticket to give it.
pub const NO_TICKETS_NOTE: &str =
    "the repo has no tickets conductor knows; sync its tickets or pass --ticket";

/// The ticket the smokes ran with.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SmokeTicket {
    /// Conductor's ticket ID (ULID).
    pub id: String,
    pub source_id: String,
    pub source_type: String,
    pub title: String,
    /// The ticket came from `--ticket`; otherwise it is the repo's most recent known ticket,
    /// used only by the smokes (no worktree link, no Closes).
    pub given: bool,
    /// A GitHub issue of the bumped repo, so `#<source_id>` names it there.
    #[serde(default)]
    pub same_repo_github: bool,
}

/// A GitHub issue of the repo, the only kind `#N` and a Closes line can name.
fn is_repo_github_issue(t: &crate::tickets::Ticket, repo_id: &str) -> bool {
    t.repo_id == repo_id && t.source_type == "github"
}

impl SmokeTicket {
    fn from_ticket(t: &crate::tickets::Ticket, repo_id: &str, given: bool) -> Self {
        Self {
            id: t.id.clone(),
            source_id: t.source_id.clone(),
            source_type: t.source_type.clone(),
            title: t.title.clone(),
            given,
            same_repo_github: is_repo_github_issue(t, repo_id),
        }
    }

    /// `#N` for a GitHub issue of the bumped repo, else the source type and ID.
    pub fn label(&self) -> String {
        if self.same_repo_github {
            format!("#{}", self.source_id)
        } else {
            format!("{} {}", self.source_type, self.source_id)
        }
    }
}

/// The static validation of every workflow (`conductor workflow validate --all`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValidateOutcome {
    pub passed: bool,
    /// The command's summary line, or the tail of its output when it failed.
    pub detail: String,
}

/// What the injected checker returns for a worktree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckResults {
    pub validate: ValidateOutcome,
    pub smokes: Vec<SmokeOutcome>,
}

impl CheckResults {
    /// The first failure, as a sentence, or `None` when nothing failed.
    pub fn failure(&self) -> Option<String> {
        if !self.validate.passed {
            return Some(format!(
                "`conductor workflow validate --all` failed: {}",
                self.validate.detail
            ));
        }
        self.smokes
            .iter()
            .find(|s| s.status == CheckStatus::Fail)
            .map(|s| {
                format!(
                    "the dry-run smoke of `{}` failed: {}",
                    s.workflow,
                    s.error.as_deref().unwrap_or("no detail")
                )
            })
    }
}

/// An override the bump keeps.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeptOverride {
    #[serde(flatten)]
    pub file: Override,
    /// The repo's copy is byte-identical to the old base's: the new base changed the file,
    /// and the repo never did. Kept only with `--keep-stale`; otherwise such a file is in
    /// `BumpPlan::deleted_stale`.
    pub stale_copy_of_from: bool,
}

/// What a bump deletes and keeps.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BumpPlan {
    /// Repo files (relative to `.conductor/`) identical to the new base's copy.
    pub deleted: Vec<String>,
    /// Repo files identical to the old base's copy and different from the new base's: the
    /// repo never edited them. Deleted unless `--keep-stale`.
    #[serde(default)]
    pub deleted_stale: Vec<String>,
    pub kept: Vec<KeptOverride>,
    /// Files only the repo has; never touched.
    pub repo_only_count: usize,
}

/// One released version's notes. `body` is `None` when they couldn't be fetched.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseNote {
    pub version: String,
    pub body: Option<String>,
}

/// A GitHub release: its tag (`vX.Y.Z`) and notes.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ReleaseInfo {
    pub tag: String,
    #[serde(default)]
    pub body: Option<String>,
}

impl BumpPlan {
    /// Every path the bump deletes, of either kind. The one definition of the deleted set:
    /// applying the deletions and scanning `.github/` both use it.
    pub fn all_deleted(&self) -> Vec<String> {
        self.deleted
            .iter()
            .chain(&self.deleted_stale)
            .cloned()
            .collect()
    }
}

/// A line under `.github/` that names a deleted `.conductor/` file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GithubMention {
    /// The deleted path, `.conductor/<rel>`.
    pub deleted: String,
    /// The file that names it, relative to the repo root.
    pub file: String,
    /// 1-based line number.
    pub line: usize,
    /// The line, trimmed.
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BumpReport {
    pub repo: String,
    /// The version pinned before; `None` for a repo that had no pin.
    pub from: Option<String>,
    pub to: String,
    pub base_branch: String,
    pub dry_run: bool,
    pub worktree_path: Option<String>,
    pub branch: Option<String>,
    pub plan: BumpPlan,
    pub validate: Option<ValidateOutcome>,
    pub smokes: Vec<SmokeOutcome>,
    /// The ticket the smokes ran with, if any.
    #[serde(default)]
    pub smoke_ticket: Option<SmokeTicket>,
    pub release_notes: Vec<ReleaseNote>,
    /// Why the release notes are missing, when the lookup failed.
    pub release_notes_error: Option<String>,
    /// Why the old base couldn't be fetched, when it couldn't: unchanged copies of it can't
    /// be identified then, so any are kept among the overrides.
    #[serde(default)]
    pub old_base_error: Option<String>,
    /// The bump ran with `--keep-stale`.
    #[serde(default)]
    pub keep_stale: bool,
    /// Deleted files (of either kind) that `.github/` names.
    #[serde(default)]
    pub github_mentions: Vec<GithubMention>,
    /// Paths under `.github/` the scan couldn't read, with the error: a mention in one of
    /// them would be missing from `github_mentions`.
    #[serde(default)]
    pub github_scan_errors: Vec<String>,
    pub commit: Option<String>,
    pub pr_url: Option<String>,
    /// Why the bump stopped before the PR: a failed check. Set means exit 1.
    pub stopped: Option<String>,
}

/// What the publisher gets to push and open the PR.
#[derive(Debug, Clone)]
pub struct PublishRequest {
    pub worktree_path: PathBuf,
    pub owner: String,
    pub repo: String,
    pub branch: String,
    pub base_branch: String,
    pub title: String,
    pub body: String,
}

pub struct BumpDeps<'a> {
    pub download: Downloader<'a>,
    pub cache_root: PathBuf,
    pub release_url: String,
    /// Every release of conductor-ai.
    pub release_lister: &'a dyn Fn() -> Result<Vec<ReleaseInfo>>,
    /// Runs validate and the smokes against a worktree. The second argument is a ticket ID
    /// to give every smoke as `--input ticket_id=<id>` (`None`: pass nothing).
    pub checker: &'a dyn Fn(&Path, Option<&str>) -> Result<CheckResults>,
    /// Pushes the branch and opens the PR; returns its URL.
    pub publisher: &'a dyn Fn(&PublishRequest) -> Result<String>,
}

pub struct BumpOptions {
    pub version: String,
    /// Branch the worktree starts from and the PR targets (default: the repo's default).
    pub from_branch: Option<String>,
    /// Conductor ticket ID to link the worktree to.
    pub ticket: Option<String>,
    pub dry_run: bool,
    /// Keep unchanged copies of the old base as overrides instead of deleting them.
    pub keep_stale: bool,
}

// ---------------------------------------------------------------------------------------
// Plan

/// Whether `content` of `path` is an unchanged copy of the old base's file. The one rule
/// both `plan_bump` and `earlier_deletions` use to call a copy stale.
fn is_stale_copy(old_tree: Option<&FileTree>, path: &str, content: &[u8]) -> bool {
    old_tree
        .and_then(|t| t.get(path))
        .is_some_and(|old| old.as_slice() == content)
}

/// Decide what a bump to `new` deletes and keeps in the repo at `repo_root`. `old` is the
/// base the repo is moving from, used to find stale copies: they are deleted unless
/// `keep_stale`, and kept (marked) with it. With `old`, each kept override whose base copy
/// changed between `old` and `new` is marked `base_changed` with the base's diff, and the
/// marked ones are listed first; without it nothing is marked.
pub fn plan_bump(
    repo_root: &Path,
    new: &FetchedBase,
    old: Option<&FetchedBase>,
    keep_stale: bool,
) -> Result<BumpPlan> {
    let (mut report, _) = drift_against_base(repo_root, new)?;
    let old_tree = match old {
        Some(o) => Some(read_repo_tree(&o.path)?),
        None => None,
    };
    if let (Some(o), Some(old_tree)) = (old, &old_tree) {
        if !report.overrides.is_empty() {
            let new_tree = read_repo_tree(&new.path)?;
            mark_base_changes(
                &mut report.overrides,
                old_tree,
                &new_tree,
                &o.version,
                &new.version,
            );
        }
    }
    let repo_tree = if old_tree.is_some() && !report.overrides.is_empty() {
        Some(read_repo_tree(repo_root)?)
    } else {
        None
    };
    let mut deleted_stale = Vec::new();
    let mut kept = Vec::new();
    for file in report.overrides {
        // The repo's bytes against the old base's copy of the file it overrides: a repo's
        // `verify.py` is compared with the old base's `verify.sh` (#4127).
        let stale = repo_tree
            .as_ref()
            .and_then(|mine| mine.get(&file.path))
            .is_some_and(|mine| is_stale_copy(old_tree.as_ref(), file.base_key(), mine));
        if stale && !keep_stale {
            deleted_stale.push(file.path);
        } else {
            kept.push(KeptOverride {
                file,
                stale_copy_of_from: stale,
            });
        }
    }
    deleted_stale.sort();
    kept.sort_by(|a, b| base_changed_first(&a.file, &b.file));
    Ok(BumpPlan {
        deleted: report.unchanged,
        deleted_stale,
        kept,
        repo_only_count: report.repo_only.len(),
    })
}

/// The result of scanning `.github/`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GithubScan {
    pub mentions: Vec<GithubMention>,
    /// `<path>: <error>` for each directory or file that couldn't be read. Non-UTF-8 files
    /// are skipped without a report: they hold no text to match.
    pub errors: Vec<String>,
}

/// Scan `<root>/.github/` for lines naming a path `plan` deletes.
pub fn scan_github_for_plan(root: &Path, plan: &BumpPlan) -> GithubScan {
    scan_github_mentions(root, &plan.all_deleted())
}

/// Search `<root>/.github/` for lines naming a deleted `.conductor/<rel>` path (plain
/// substring match). A missing `.github/` is no error; other unreadable paths are listed in
/// `errors`.
pub fn scan_github_mentions(root: &Path, deleted: &[String]) -> GithubScan {
    let mut scan = GithubScan::default();
    let mut files = Vec::new();
    let github = root.join(".github");
    if github.exists() {
        collect_files(root, &github, &mut files, &mut scan.errors);
    }
    for path in files {
        let rel_file = scan_rel(root, &path);
        let text = match std::fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::InvalidData => continue,
            Err(e) => {
                scan.errors.push(format!("{rel_file}: {e}"));
                continue;
            }
        };
        for (i, line) in text.lines().enumerate() {
            for rel in deleted {
                let needle = format!(".conductor/{rel}");
                if line.contains(&needle) {
                    scan.mentions.push(GithubMention {
                        deleted: needle,
                        file: rel_file.clone(),
                        line: i + 1,
                        text: line.trim().to_string(),
                    });
                }
            }
        }
    }
    scan.mentions
        .sort_by(|a, b| (&a.file, a.line, &a.deleted).cmp(&(&b.file, b.line, &b.deleted)));
    scan.errors.sort();
    scan
}

/// `path` relative to `root` with forward slashes: the one form every scan result and error
/// uses, so no local absolute path reaches the report or the PR body.
fn scan_rel(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

/// Every regular file under `dir`, recursively; symlinks are not followed. Read errors go
/// to `errors` as `<path relative to root>: <error>`.
fn collect_files(root: &Path, dir: &Path, out: &mut Vec<PathBuf>, errors: &mut Vec<String>) {
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) => {
            errors.push(format!("{}: {e}", scan_rel(root, dir)));
            return;
        }
    };
    for entry in entries {
        let entry = match entry {
            Ok(e) => e,
            Err(e) => {
                errors.push(format!("{}: {e}", scan_rel(root, dir)));
                continue;
            }
        };
        match entry.file_type() {
            Ok(ft) if ft.is_dir() => collect_files(root, &entry.path(), out, errors),
            Ok(ft) if ft.is_file() => out.push(entry.path()),
            Ok(_) => {}
            Err(e) => errors.push(format!("{}: {e}", scan_rel(root, &entry.path()))),
        }
    }
}

/// Delete the planned files under `<root>/.conductor/` and the directories that leaves empty
/// (never `.conductor/` itself or its top-level pipeline directories' parents).
pub fn apply_deletions(root: &Path, deleted: &[String]) -> Result<()> {
    let base = root.join(".conductor");
    let mut dirs = BTreeSet::new();
    for rel in deleted {
        let path = base.join(rel);
        std::fs::remove_file(&path).map_err(|e| io_err("delete", &path, e))?;
        let mut parent = path.parent();
        while let Some(p) = parent {
            if p == base.as_path() {
                break;
            }
            dirs.insert(p.to_path_buf());
            parent = p.parent();
        }
    }
    // Deepest first, so a parent empties after its children.
    let mut dirs: Vec<PathBuf> = dirs.into_iter().collect();
    dirs.sort_by_key(|d| std::cmp::Reverse(d.components().count()));
    for dir in dirs {
        // Fails when the directory still has files: that is the point.
        let _ = std::fs::remove_dir(&dir);
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------
// Release notes

/// The releases in `(from, to]`, ascending; only `to` when there is no `from`. Tags that
/// aren't `vX.Y.Z` are ignored. A version in range with no release gets `body: None`.
pub fn releases_between(
    releases: &[ReleaseInfo],
    from: Option<&str>,
    to: &str,
) -> Vec<ReleaseNote> {
    let mut notes: Vec<(String, Option<String>)> = releases
        .iter()
        .filter_map(|r| {
            let v = r.tag.strip_prefix('v')?;
            validate_version(v).ok()?;
            let after_from = match from {
                Some(f) => compare_versions(v, f) == Ordering::Greater,
                None => v == to,
            };
            (after_from && compare_versions(v, to) != Ordering::Greater)
                .then(|| (v.to_string(), r.body.clone()))
        })
        .collect();
    notes.sort_by(|a, b| compare_versions(&a.0, &b.0));
    notes.dedup_by(|a, b| a.0 == b.0);
    let mut out: Vec<ReleaseNote> = notes
        .into_iter()
        .map(|(version, body)| ReleaseNote { version, body })
        .collect();
    if !out.iter().any(|n| n.version == to) {
        out.push(ReleaseNote {
            version: to.to_string(),
            body: None,
        });
    }
    out
}

const CLOSING_WORDS: &[&str] = &[
    "close", "closes", "closed", "fix", "fixes", "fixed", "resolve", "resolves", "resolved",
];

const RELEASE_PR_ONLY_START: &str = "<!-- release-pr-only -->";
const RELEASE_PR_ONLY_END: &str = "<!-- /release-pr-only -->";

/// Drop text written only for conductor-ai's release PR from a release body, so a bump PR in
/// another repo quotes just the notes: a section between `<!-- release-pr-only -->` and
/// `<!-- /release-pr-only -->` (an unclosed start drops the rest of the body), a blockquote
/// that starts `> **Merge with` (with its `>` continuation lines), a `🤖 Generated with` line
/// and a line that is only a `https://claude.ai/code/session_` URL. Code fences are left
/// alone, and the blank lines left behind are collapsed.
pub fn strip_release_pr_only(body: &str) -> String {
    let mut kept: Vec<&str> = Vec::new();
    let mut in_fence = false;
    let mut in_section = false;
    let mut in_merge_quote = false;
    for line in body.lines() {
        let t = line.trim();
        if in_section {
            if t == RELEASE_PR_ONLY_END {
                in_section = false;
            }
            continue;
        }
        if t.starts_with("```") {
            in_fence = !in_fence;
            in_merge_quote = false;
            kept.push(line);
            continue;
        }
        if in_fence {
            kept.push(line);
            continue;
        }
        if t == RELEASE_PR_ONLY_START {
            in_section = true;
            continue;
        }
        if in_merge_quote {
            if t.starts_with('>') {
                continue;
            }
            in_merge_quote = false;
        }
        if t.starts_with("> **Merge with") {
            in_merge_quote = true;
            continue;
        }
        if t.starts_with("🤖 Generated with")
            || (t.starts_with("https://claude.ai/code/session_")
                && !t.contains(char::is_whitespace))
        {
            continue;
        }
        kept.push(line);
    }
    let mut out: Vec<&str> = Vec::with_capacity(kept.len());
    for line in kept {
        if line.trim().is_empty() && out.last().is_none_or(|l| l.trim().is_empty()) {
            continue;
        }
        out.push(line);
    }
    let mut text = out.join("\n");
    text.truncate(text.trim_end().len());
    text
}

/// Make release notes safe to paste into another repo's PR: `#N` points at conductor-ai
/// (bare, it would link the target repo's issue N), a closing keyword in front of a
/// reference becomes `ref` (it would close the issue on merge), and `@name` mentions are
/// wrapped in backticks (they would notify people). Code spans and fences are left alone.
pub fn linkify_notes(body: &str) -> String {
    let mut out = String::with_capacity(body.len());
    let mut in_fence = false;
    for line in body.split_inclusive('\n') {
        if line.trim_start().starts_with("```") {
            in_fence = !in_fence;
            out.push_str(line);
            continue;
        }
        if in_fence {
            out.push_str(line);
            continue;
        }
        out.push_str(&linkify_line(line));
    }
    out
}

fn linkify_line(line: &str) -> String {
    let chars: Vec<char> = line.chars().collect();
    let mut out = String::with_capacity(line.len() + 16);
    let mut in_code = false;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let prev = if i == 0 { None } else { Some(chars[i - 1]) };
        let word_before = prev.is_some_and(|p| p.is_alphanumeric() || matches!(p, '/' | '_' | '-'));
        if c == '`' {
            in_code = !in_code;
            out.push(c);
            i += 1;
        } else if in_code || word_before {
            out.push(c);
            i += 1;
        } else if c == '#' && chars.get(i + 1).is_some_and(|d| d.is_ascii_digit()) {
            let mut j = i + 1;
            while j < chars.len() && chars[j].is_ascii_digit() {
                j += 1;
            }
            neutralize_closing_word(&mut out);
            out.push_str(&format!("{BASE_OWNER}/{BASE_REPO}"));
            out.extend(&chars[i..j]);
            i = j;
        } else if c == '@' && chars.get(i + 1).is_some_and(|d| d.is_ascii_alphanumeric()) {
            let mut j = i + 1;
            while j < chars.len() && (chars[j].is_ascii_alphanumeric() || chars[j] == '-') {
                j += 1;
            }
            out.push('`');
            out.extend(&chars[i..j]);
            out.push('`');
            i = j;
        } else {
            out.push(c);
            i += 1;
        }
    }
    out
}

/// If `out` ends with a closing keyword (and optional `:` and spaces), replace the keyword
/// with `ref`.
fn neutralize_closing_word(out: &mut String) {
    let trimmed_len = out.trim_end_matches([' ', ':']).len();
    let head = &out[..trimmed_len];
    // Step past the whole non-letter character: it may be more than one byte (`–`, `→`).
    let word_start = head
        .char_indices()
        .rev()
        .find(|(_, c)| !c.is_ascii_alphabetic())
        .map(|(p, c)| p + c.len_utf8())
        .unwrap_or(0);
    let word = &head[word_start..];
    if CLOSING_WORDS.contains(&word.to_ascii_lowercase().as_str()) {
        let tail = out[trimmed_len..].to_string();
        out.truncate(word_start);
        out.push_str("ref");
        out.push_str(&tail);
    }
}

// ---------------------------------------------------------------------------------------
// PR body

/// The PR title and commit subject.
pub fn pr_title(to: &str, ticket_number: Option<&str>) -> String {
    match ticket_number {
        Some(n) => format!("chore(pipeline): move to pipeline base {to} (#{n})"),
        None => format!("chore(pipeline): move to pipeline base {to}"),
    }
}

fn smoke_line(s: &SmokeOutcome) -> String {
    match s.status {
        CheckStatus::Pass => match &s.run_id {
            Some(id) => format!("- `{}`: pass, run `{id}`", s.workflow),
            None => format!("- `{}`: pass", s.workflow),
        },
        CheckStatus::Fail => format!(
            "- `{}`: FAIL, {}",
            s.workflow,
            s.error.as_deref().unwrap_or("no detail")
        ),
        CheckStatus::Skip => {
            let why = if !s.missing_inputs.is_empty() {
                format!(
                    "required input without a value: {}",
                    s.missing_inputs.join(", ")
                )
            } else {
                s.error.clone().unwrap_or_else(|| "no detail".to_string())
            };
            match &s.note {
                Some(note) => format!("- `{}`: skipped, {why}; {note}", s.workflow),
                None => format!("- `{}`: skipped, {why}", s.workflow),
            }
        }
    }
}

/// The PR description. `closes` is the target repo's issue number to close, if any.
pub fn render_pr_body(report: &BumpReport, closes: Option<&str>) -> String {
    let to = &report.to;
    let from_text = report
        .from
        .as_deref()
        .map(|f| format!("`{f}`"))
        .unwrap_or_else(|| "no pin".to_string());
    let mut body = String::new();
    body.push_str("## Summary\n\n");
    body.push_str(&format!(
        "Moves the pipeline base from {from_text} to `{to}` (`conductor pipeline bump`): \
         {} repo file(s) identical to the new base deleted, {}{} override(s) kept{}.\n\n",
        report.plan.deleted.len(),
        if report.plan.deleted_stale.is_empty() {
            String::new()
        } else {
            format!(
                "{} unchanged copie(s) of the old base deleted, ",
                report.plan.deleted_stale.len()
            )
        },
        report.plan.kept.len(),
        match (base_changed_count(report), report.from.as_deref()) {
            (0, _) | (_, None) => String::new(),
            (n, Some(f)) => format!(", {n} of them changed in the base since `{f}`"),
        }
    ));

    body.push_str("## Deleted\n\n");
    if report.plan.deleted.is_empty() {
        body.push_str("None: no repo file equals the new base's copy.\n\n");
    } else {
        body.push_str(&format!(
            "Identical to base `{to}`; the base provides them.\n\n"
        ));
        for p in &report.plan.deleted {
            body.push_str(&format!("- `.conductor/{p}`\n"));
        }
        body.push('\n');
    }

    if !report.plan.deleted_stale.is_empty() {
        let from = report.from.as_deref().unwrap_or("the old base");
        body.push_str(&format!("## Deleted: unchanged copies of `{from}`\n\n"));
        body.push_str(&format!(
            "Byte-identical to base `{from}`, which the new base changed: the repo never \
             edited them, so the new base's versions take over. Restore one if something \
             outside conductor (CI, a Makefile) runs it directly.\n\n"
        ));
        for p in &report.plan.deleted_stale {
            body.push_str(&format!("- `.conductor/{p}`\n"));
        }
        body.push('\n');
    }
    if !report.github_mentions.is_empty() {
        body.push_str("## Referenced outside conductor\n\n");
        body.push_str(
            "These deleted files are named under `.github/`; conductor's checks don't cover \
             them. Restore the file or update the reference.\n\n",
        );
        for m in &report.github_mentions {
            let text: String = m.text.chars().take(200).collect();
            let fence = if text.contains('`') { "``" } else { "`" };
            body.push_str(&format!(
                "- `{}:{}`: {fence} {text} {fence}\n",
                m.file, m.line
            ));
        }
        body.push('\n');
    }

    if !report.github_scan_errors.is_empty() {
        body.push_str("## `.github/` not fully scanned\n\n");
        body.push_str(
            "These paths couldn't be read, so a reference to a deleted file in them would \
             not be listed above:\n\n",
        );
        for e in &report.github_scan_errors {
            body.push_str(&format!("- {e}\n"));
        }
        body.push('\n');
    }

    // The overrides section goes between `head` and what `body` collects from here on.
    let head = std::mem::take(&mut body);

    body.push_str("## Checks\n\n");
    match &report.validate {
        Some(v) if v.passed => {
            body.push_str("- `conductor workflow validate --all`: passed\n\n");
        }
        Some(v) => {
            body.push_str(&format!(
                "- `conductor workflow validate --all`: FAILED, {}\n\n",
                v.detail
            ));
        }
        None => body.push_str("- not run\n\n"),
    }

    body.push_str("## Smokes\n\n");
    if let Some(t) = report.smoke_ticket.as_ref().filter(|t| !t.given) {
        let title: String = t
            .title
            .chars()
            .filter(|c| !c.is_control())
            .take(120)
            .collect();
        let fence = "`".repeat(longest_backtick_run(&title) + 1);
        body.push_str(&format!(
            "Smoked with ticket {} ({fence} {title} {fence}), the repo's most recent known \
             ticket; a dry run changes nothing.\n\n",
            t.label()
        ));
    }
    if report.smokes.is_empty() {
        body.push_str("None run.\n\n");
    } else {
        for s in &report.smokes {
            body.push_str(&smoke_line(s));
            body.push('\n');
        }
        body.push('\n');
    }

    // Too long: the release notes' text gives way to links first, then the base diffs.
    let assemble = |with_diffs: bool, links_only: bool| {
        format!(
            "{head}{}{body}{}",
            render_overrides(report, with_diffs),
            render_notes(report, links_only)
        )
    };
    let mut out = assemble(true, false);
    if out.chars().count() > MAX_BODY_CHARS {
        out = assemble(true, true);
    }
    if out.chars().count() > MAX_BODY_CHARS {
        out = assemble(false, true);
    }
    if let Some(n) = closes {
        out.push_str(&format!("Closes #{n}\n"));
    }
    out
}

/// How many kept overrides are marked base changed.
fn base_changed_count(report: &BumpReport) -> usize {
    report
        .plan
        .kept
        .iter()
        .filter(|k| k.file.base_changed)
        .count()
}

/// The `## Overrides kept` section, and the note when the old base couldn't be fetched.
/// Without `with_diffs` the base diffs are left out, with a pointer to `pipeline drift
/// --since`.
fn render_overrides(report: &BumpReport, with_diffs: bool) -> String {
    let mut out = String::from("## Overrides kept\n\n");
    let from = report.from.as_deref().unwrap_or("the old base");
    let to = &report.to;
    if report.plan.kept.is_empty() {
        out.push_str("None.\n\n");
    } else {
        out.push_str(
            "Listed for a person to judge (some may now be configuration); the bump doesn't \
             delete them.\n\n",
        );
        let marked = base_changed_count(report);
        if marked > 0 {
            out.push_str(&format!(
                "{marked} override(s) marked **base changed since your pin**: the base changed \
                 its own copy between `{from}` and `{to}`, so the override may be missing that \
                 change. Re-check each against the base diff under it before merging.\n\n"
            ));
            if !with_diffs {
                out.push_str(&format!(
                    "Base diffs omitted for size; run `conductor pipeline drift --since {from}` \
                     in the PR's branch to see them.\n\n"
                ));
            }
        }
        for k in &report.plan.kept {
            let size = k.file.size_label();
            let changed = if k.file.base_changed {
                format!(" — **base changed since your pin** (`{from}` → `{to}`)")
            } else {
                String::new()
            };
            let stale = if k.stale_copy_of_from {
                " — kept with --keep-stale: unchanged copy of the old base, and the new base changed this file"
            } else {
                ""
            };
            out.push_str(&format!(
                "- `.conductor/{}` ({size}){changed}{stale}\n",
                k.file.path
            ));
            if k.file.base_changed && with_diffs {
                out.push_str(&render_base_diff(k.file.base_diff.as_deref(), from, to));
            }
        }
        out.push('\n');
    }
    if let Some(e) = &report.old_base_error {
        out.push_str(&format!(
            "Could not fetch the old base ({e}): unchanged copies of it can't be identified, so \
             any are kept among the overrides above, and the bump can't tell whether the base \
             changed an override's file since the old pin, so none is marked.\n\n"
        ));
    }
    out
}

/// A collapsed block under a list item holding one override's base diff, in a `diff` fence
/// longer than any backtick run in the diff.
fn render_base_diff(diff: Option<&str>, from: &str, to: &str) -> String {
    let mut out = format!("\n  <details><summary>Base diff {from} → {to}</summary>\n\n");
    match diff {
        Some(d) => {
            let fence = "`".repeat(longest_backtick_run(d).max(2) + 1);
            out.push_str(&format!("  {fence}diff\n"));
            for line in d.lines() {
                out.push_str(&format!("  {line}\n"));
            }
            out.push_str(&format!("  {fence}\n"));
        }
        None => out.push_str("  Binary file; no diff.\n"),
    }
    out.push_str("\n  </details>\n\n");
    out
}

fn longest_backtick_run(text: &str) -> usize {
    let (mut longest, mut run) = (0, 0);
    for c in text.chars() {
        if c == '`' {
            run += 1;
            longest = longest.max(run);
        } else {
            run = 0;
        }
    }
    longest
}

fn render_notes(report: &BumpReport, links_only: bool) -> String {
    let mut out = String::from("## Base release notes\n\n");
    if report.release_notes.is_empty() {
        match &report.release_notes_error {
            Some(e) => out.push_str(&format!(
                "Could not fetch them ({e}); see https://github.com/{BASE_OWNER}/{BASE_REPO}/releases.\n\n"
            )),
            None => out.push_str("None.\n\n"),
        }
        return out;
    }
    for n in &report.release_notes {
        let url = format!(
            "https://github.com/{BASE_OWNER}/{BASE_REPO}/releases/tag/v{}",
            n.version
        );
        out.push_str(&format!("<details>\n<summary>{}</summary>\n\n", n.version));
        match (&n.body, links_only) {
            (Some(b), false) if strip_release_pr_only(b).is_empty() => {
                out.push_str(&format!("Release notes: {url}\n"))
            }
            (Some(b), false) => {
                let linked = linkify_notes(&strip_release_pr_only(b));
                if linked.chars().count() > MAX_NOTES_CHARS {
                    let cut: String = linked.chars().take(MAX_NOTES_CHARS).collect();
                    out.push_str(&format!("{cut}\n\n… truncated; full notes: {url}\n"));
                } else {
                    out.push_str(&format!("{linked}\n"));
                }
            }
            (Some(_), true) => out.push_str(&format!("Release notes: {url}\n")),
            (None, _) => out.push_str(&format!("Release notes unavailable: {url}\n")),
        }
        out.push_str("\n</details>\n\n");
    }
    out
}

// ---------------------------------------------------------------------------------------
// Orchestration

/// The new base, and the old one when it can be had. The old base only flags stale copies, so
/// a failed fetch of it is returned as a message for the report, not as an error.
fn fetch_bases(
    deps: &BumpDeps<'_>,
    to: &str,
    from: Option<&str>,
) -> Result<(FetchedBase, Option<FetchedBase>, Option<String>)> {
    let new = fetch_base(
        &deps.cache_root,
        to,
        &deps.release_url,
        false,
        deps.download,
    )?;
    // Only the new base is checked: the old one is just compared against.
    check_min_conductor(&new)?;
    let (old, old_error) = match from {
        Some(f) => match fetch_base(&deps.cache_root, f, &deps.release_url, false, deps.download) {
            Ok(o) => (Some(o), None),
            Err(e) => (None, Some(format!("base {f}: {e}"))),
        },
        None => (None, None),
    };
    Ok((new, old, old_error))
}

/// The release notes of every version from `from` (exclusive) to `to`, or why they are missing.
fn release_notes_for(
    deps: &BumpDeps<'_>,
    from: Option<&str>,
    to: &str,
) -> (Vec<ReleaseNote>, Option<String>) {
    match (deps.release_lister)() {
        Ok(all) => (releases_between(&all, from, to), None),
        Err(e) => (Vec::new(), Some(e.to_string())),
    }
}

/// Everything the worktree phase needs.
pub struct WorktreeBump<'a> {
    pub repo: &'a str,
    pub owner: &'a str,
    pub repo_name: &'a str,
    pub worktree_path: &'a Path,
    pub branch: &'a str,
    pub base_branch: &'a str,
    pub from: Option<&'a str>,
    pub to: &'a str,
    /// The target repo's GitHub issue number to close and name in the subject.
    pub ticket_number: Option<&'a str>,
    /// The ticket the smokes run with: the `--ticket` one, else the repo's most recent known
    /// ticket (see [`resolve_smoke_ticket`]). `None` when the repo has none.
    pub smoke_ticket: Option<&'a SmokeTicket>,
    /// Keep unchanged copies of the old base instead of deleting them.
    pub keep_stale: bool,
}

/// Files under `.conductor/` that the branch already deletes relative to its fork point on
/// the base branch, sorted like `plan_bump` sorts them: `(deleted, deleted_stale)`. A stopped
/// run has deleted them from the worktree, so a re-run's plan can't see them. Each is judged
/// by its content at the fork point: identical to the new base is `deleted`, an unchanged
/// copy of the old base is `deleted_stale` (not with `keep_stale`); anything else is a
/// deletion the person made and isn't a bump deletion. A file restored in the worktree isn't
/// deleted, so it stays an override. Without a base ref or fork point nothing is added.
/// Each deleted file is compared with the base's file of the same name only: a deleted copy
/// under another ending (`verify.py` for the base's `verify.sh`, #4127) isn't recognised.
fn earlier_deletions(
    wt: &Path,
    base_branch: &str,
    new: &FetchedBase,
    old: Option<&FetchedBase>,
    keep_stale: bool,
) -> Result<(Vec<String>, Vec<String>)> {
    let none = || Ok((Vec::new(), Vec::new()));
    let resolve = |name: &str| -> Option<String> {
        let out = git_in(wt)
            .args(["rev-parse", "--verify", "-q", name])
            .output()
            .ok()?;
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
    };
    let Some(base_ref) = resolve(&format!("origin/{base_branch}")).or_else(|| resolve(base_branch))
    else {
        return none();
    };
    let Ok(mb) = check_output(git_in(wt).args(["merge-base", "HEAD", &base_ref])) else {
        return none();
    };
    let mb = String::from_utf8_lossy(&mb.stdout).trim().to_string();
    let out = check_output(git_in(wt).args([
        "diff",
        "--name-only",
        "-z",
        "--diff-filter=D",
        "--no-renames",
        &mb,
        "--",
        ".conductor",
    ]))?;
    let new_tree = read_repo_tree(&new.path)?;
    let old_tree = match old {
        Some(o) if !keep_stale => Some(read_repo_tree(&o.path)?),
        _ => None,
    };
    let (mut deleted, mut stale) = (Vec::new(), Vec::new());
    for path in String::from_utf8_lossy(&out.stdout).split('\0') {
        let Some(rel) = path.strip_prefix(".conductor/") else {
            continue;
        };
        if !rel.split('/').next().is_some_and(super::is_pipeline_dir) {
            continue;
        }
        let Ok(blob) = check_output(git_in(wt).args(["show", &format!("{mb}:{path}")])) else {
            continue;
        };
        if new_tree.get(rel) == Some(&blob.stdout) {
            deleted.push(rel.to_string());
        } else if is_stale_copy(old_tree.as_ref(), rel, &blob.stdout) {
            stale.push(rel.to_string());
        }
    }
    Ok((deleted, stale))
}

/// Add `earlier` (see `earlier_deletions`) to the plan's deletions, sorted and deduplicated.
fn merge_earlier_deletions(plan: &mut BumpPlan, earlier: (Vec<String>, Vec<String>)) {
    let union = |list: &mut Vec<String>, extra: Vec<String>| {
        let set: BTreeSet<String> = list.drain(..).chain(extra).collect();
        list.extend(set);
    };
    union(&mut plan.deleted, earlier.0);
    union(&mut plan.deleted_stale, earlier.1);
}

/// Steps 3 to 7 inside an existing worktree: fetch the new base, rewrite the pin, delete
/// identical files, check, and publish when everything passed. The plan also lists the
/// deletions an earlier stopped run already made, relative to the base branch. A failed check is not an
/// `Err`: the report's `stopped` says why, and nothing was committed or pushed.
pub fn bump_in_worktree(ctx: &WorktreeBump<'_>, deps: &BumpDeps<'_>) -> Result<BumpReport> {
    let (new, old, old_base_error) = fetch_bases(deps, ctx.to, ctx.from)?;

    let wt = ctx.worktree_path;
    let pin_file = pin_path(wt);
    let existing = std::fs::read_to_string(&pin_file).ok();
    if let Some(parent) = pin_file.parent() {
        std::fs::create_dir_all(parent).map_err(|e| io_err("create", parent, e))?;
    }
    std::fs::write(&pin_file, rewrite_pin(existing.as_deref(), ctx.to))
        .map_err(|e| io_err("write", &pin_file, e))?;
    if read_pin(wt)?.as_deref() != Some(ctx.to) {
        return Err(ConductorError::InvalidInput(format!(
            "{} does not pin {} after the rewrite",
            pin_file.display(),
            ctx.to
        )));
    }
    // A `#:schema` first line (#4425) follows the version; a file without one gets none.
    for file in [PIN_FILE, VERIFY_CONFIG_PATH] {
        let path = wt.join(file);
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        if let Some(moved) = rewrite_schema_line(&text, ctx.to) {
            std::fs::write(&path, moved).map_err(|e| io_err("write", &path, e))?;
        }
    }

    let mut plan = plan_bump(wt, &new, old.as_ref(), ctx.keep_stale)?;
    // Only this run's deletions are applied: the earlier ones are already gone.
    apply_deletions(wt, &plan.all_deleted())?;
    merge_earlier_deletions(
        &mut plan,
        earlier_deletions(wt, ctx.base_branch, &new, old.as_ref(), ctx.keep_stale)?,
    );
    let scan = scan_github_for_plan(wt, &plan);

    let (release_notes, release_notes_error) = release_notes_for(deps, ctx.from, ctx.to);

    // A `--ticket` ticket reaches the smokes through the worktree link; only the fallback
    // ticket, which isn't linked, is passed as an input.
    let smoke_input = ctx.smoke_ticket.filter(|t| !t.given).map(|t| t.id.as_str());
    let mut checks = (deps.checker)(wt, smoke_input)?;
    if ctx.smoke_ticket.is_none() {
        for s in &mut checks.smokes {
            if s.status == CheckStatus::Skip && s.missing_inputs.iter().any(|i| i == "ticket_id") {
                s.note = Some(NO_TICKETS_NOTE.to_string());
            }
        }
    }
    let stopped = checks.failure();
    let mut report = BumpReport {
        repo: ctx.repo.to_string(),
        from: ctx.from.map(str::to_string),
        to: ctx.to.to_string(),
        base_branch: ctx.base_branch.to_string(),
        dry_run: false,
        worktree_path: Some(wt.display().to_string()),
        branch: Some(ctx.branch.to_string()),
        plan,
        validate: Some(checks.validate),
        smokes: checks.smokes,
        smoke_ticket: ctx.smoke_ticket.cloned(),
        release_notes,
        release_notes_error,
        old_base_error,
        keep_stale: ctx.keep_stale,
        github_mentions: scan.mentions,
        github_scan_errors: scan.errors,
        commit: None,
        pr_url: None,
        stopped,
    };
    if report.stopped.is_some() {
        return Ok(report);
    }

    let title = pr_title(ctx.to, ctx.ticket_number);
    check_output(git_in(wt).args(["add", "-A", ".conductor"]))?;
    let nothing_staged = git_in(wt)
        .args(["diff", "--cached", "--quiet"])
        .status()
        .map_err(ConductorError::Io)?
        .success();
    // Nothing staged: an earlier run committed already and failed later (the push).
    if !nothing_staged {
        check_output(git_in(wt).args(["commit", "-q", "-m", &title]))?;
    }
    let head = check_output(git_in(wt).args(["rev-parse", "HEAD"]))?;
    report.commit = Some(String::from_utf8_lossy(&head.stdout).trim().to_string());

    let body = render_pr_body(&report, ctx.ticket_number);
    let url = (deps.publisher)(&PublishRequest {
        worktree_path: wt.to_path_buf(),
        owner: ctx.owner.to_string(),
        repo: ctx.repo_name.to_string(),
        branch: ctx.branch.to_string(),
        base_branch: ctx.base_branch.to_string(),
        title,
        body,
    })?;
    report.pr_url = Some(url);
    Ok(report)
}

/// The default publisher: `git push -u origin <branch>`, then `gh pr create`.
pub fn publish_with_gh(req: &PublishRequest) -> Result<String> {
    check_output(git_in(&req.worktree_path).args(["push", "-u", "origin", &req.branch]))?;
    crate::github::create_pr_with_body(
        &req.owner,
        &req.repo,
        &req.branch,
        &req.title,
        &req.body,
        Some(&req.base_branch),
    )
}

/// The default release lister: `gh api repos/<owner>/<repo>/releases --paginate`.
pub fn list_releases_with_gh() -> Result<Vec<ReleaseInfo>> {
    let out = std::process::Command::new("gh")
        .args([
            "api",
            &format!("repos/{BASE_OWNER}/{BASE_REPO}/releases"),
            "--paginate",
            "--jq",
            ".[] | {tag: .tag_name, body: .body}",
        ])
        .output()
        .map_err(|e| ConductorError::InvalidInput(format!("failed to run gh: {e}")))?;
    if !out.status.success() {
        return Err(ConductorError::InvalidInput(format!(
            "gh api releases failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    parse_release_lines(&String::from_utf8_lossy(&out.stdout))
}

fn parse_release_lines(text: &str) -> Result<Vec<ReleaseInfo>> {
    text.lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| {
            serde_json::from_str::<ReleaseInfo>(l).map_err(|e| {
                ConductorError::InvalidInput(format!("unreadable release listing: {e}"))
            })
        })
        .collect()
}

/// Move the registered repo `repo_slug` to pipeline base `opts.version`.
///
/// Creates (or reuses) the conductor worktree `chore-pipeline-base-X-Y-Z`, then runs
/// [`bump_in_worktree`]. With `dry_run`, only the plan is computed, against the repo's main
/// checkout: nothing is written.
pub fn run_bump(
    conn: &Connection,
    config: &Config,
    repo_slug: &str,
    opts: &BumpOptions,
    deps: &BumpDeps<'_>,
) -> Result<BumpReport> {
    validate_version(&opts.version)?;
    let repo = crate::repo::RepoManager::new(conn, config).get_by_slug(repo_slug)?;
    let (owner, repo_name) =
        crate::github::parse_github_remote(&repo.remote_url).ok_or_else(|| {
            ConductorError::InvalidInput(format!(
                "{repo_slug}: remote {} is not a GitHub repo, so the PR can't be opened",
                repo.remote_url
            ))
        })?;
    if owner == BASE_OWNER && repo_name == BASE_REPO {
        return Err(ConductorError::InvalidInput(
            "conductor-ai's own .conductor/ is the pipeline base's source; there is nothing to bump"
                .into(),
        ));
    }
    // Refuse a base this conductor can't run before anything touches the repo: no git
    // fetch, no worktree (#3704). The fetch also warms the cache for the later steps.
    let new_base = fetch_base(
        &deps.cache_root,
        &opts.version,
        &deps.release_url,
        false,
        deps.download,
    )?;
    check_min_conductor(&new_base)?;
    let base_branch = opts
        .from_branch
        .clone()
        .unwrap_or_else(|| repo.default_branch.clone());
    let main_checkout = PathBuf::from(&repo.local_path);

    // The ticket decides the PR subject and its Closes line, but only a GitHub issue of
    // this repo can be closed by number.
    let given = match &opts.ticket {
        Some(id) => Some(crate::tickets::TicketSyncer::new(conn).get_by_id(id)?),
        None => None,
    };
    let ticket_number = given
        .as_ref()
        .filter(|t| is_repo_github_issue(t, &repo.id))
        .map(|t| t.source_id.clone());
    let smoke_ticket = resolve_smoke_ticket(conn, &repo.id, given.as_ref())?;

    let from = pin_before(&main_checkout, &base_branch)?;
    if let Some(f) = &from {
        match compare_versions(&opts.version, f) {
            Ordering::Equal => {
                return Err(ConductorError::InvalidInput(format!(
                    "{repo_slug} already pins pipeline base {f} on {base_branch}"
                )))
            }
            Ordering::Less => {
                return Err(ConductorError::InvalidInput(format!(
                    "{repo_slug} pins {f} on {base_branch}, newer than {}: refusing to go back",
                    opts.version
                )))
            }
            Ordering::Greater => {}
        }
    }

    if opts.dry_run {
        let (new, old, old_base_error) = fetch_bases(deps, &opts.version, from.as_deref())?;
        // The checkout may hold the old pin's files only if it is on the base branch; the
        // plan is the same either way for files identical to the new base.
        let plan = plan_bump(&main_checkout, &new, old.as_ref(), opts.keep_stale)?;
        let scan = scan_github_for_plan(&main_checkout, &plan);
        let (release_notes, release_notes_error) =
            release_notes_for(deps, from.as_deref(), &opts.version);
        return Ok(BumpReport {
            repo: repo_slug.to_string(),
            from,
            to: opts.version.clone(),
            base_branch,
            dry_run: true,
            worktree_path: None,
            branch: None,
            plan,
            validate: None,
            smokes: Vec::new(),
            smoke_ticket,
            release_notes,
            release_notes_error,
            old_base_error,
            keep_stale: opts.keep_stale,
            github_mentions: scan.mentions,
            github_scan_errors: scan.errors,
            commit: None,
            pr_url: None,
            stopped: None,
        });
    }

    let wt_name = format!("chore-pipeline-base-{}", opts.version.replace('.', "-"));
    let (wt, _) = ensure_worktree(
        conn,
        config,
        repo_slug,
        &repo.id,
        &wt_name,
        &base_branch,
        opts.ticket.clone(),
    )?;
    bump_in_worktree(
        &WorktreeBump {
            repo: repo_slug,
            owner: &owner,
            repo_name: &repo_name,
            worktree_path: Path::new(&wt.path),
            branch: &wt.branch,
            base_branch: &base_branch,
            from: from.as_deref(),
            to: &opts.version,
            ticket_number: ticket_number.as_deref(),
            smoke_ticket: smoke_ticket.as_ref(),
            keep_stale: opts.keep_stale,
        },
        deps,
    )
}

/// The ticket the smokes of `ticket-to-pr` and `quick-fix-pr` run with: the `--ticket` one
/// when given, else the repo's most recent known ticket (open first), which only the smokes
/// use. `None` when the repo has no tickets.
pub fn resolve_smoke_ticket(
    conn: &Connection,
    repo_id: &str,
    given: Option<&crate::tickets::Ticket>,
) -> Result<Option<SmokeTicket>> {
    if let Some(t) = given {
        return Ok(Some(SmokeTicket::from_ticket(t, repo_id, true)));
    }
    Ok(crate::tickets::TicketSyncer::new(conn)
        .smoke_ticket_for_repo(repo_id)?
        .map(|t| SmokeTicket::from_ticket(&t, repo_id, false)))
}

/// Whether `remote_url` is conductor-ai itself, whose `.conductor/` is the base's source.
pub fn is_base_repo(remote_url: &str) -> bool {
    crate::github::parse_github_remote(remote_url)
        .is_some_and(|(owner, repo)| owner == BASE_OWNER && repo == BASE_REPO)
}

/// The active worktree `wt_name` of a repo, created from `from_branch` when it doesn't
/// exist or isn't active. The warnings are the create's (empty for a reused worktree).
pub(crate) fn ensure_worktree(
    conn: &Connection,
    config: &Config,
    repo_slug: &str,
    repo_id: &str,
    wt_name: &str,
    from_branch: &str,
    ticket_id: Option<String>,
) -> Result<(crate::worktree::Worktree, Vec<String>)> {
    let manager = crate::worktree::WorktreeManager::new(conn, config);
    match manager.get_by_slug(repo_id, wt_name) {
        Ok(existing) if existing.is_active() => Ok((existing, Vec::new())),
        _ => manager.create(
            repo_slug,
            wt_name,
            crate::worktree::WorktreeCreateOptions {
                from_branch: Some(from_branch.to_string()),
                ticket_id,
                ..Default::default()
            },
        ),
    }
}

/// The base version `base_branch` of a registered repo pins, read as `pipeline bump` reads
/// it: `origin/<base>` after a fetch, else the checkout's file. `None` without a pin.
pub fn pin_on_branch(main_checkout: &Path, base_branch: &str) -> Result<Option<String>> {
    pin_before(main_checkout, base_branch)
}

/// The pin on the base branch: `origin/<base>` when it exists, else the checkout's file.
/// Reading the branch, not a worktree, keeps a re-run after a failure (whose worktree
/// already holds the new pin) on the right old version. It fetches `origin <base>` first,
/// so a stale remote-tracking ref can't give the wrong old version (#3640).
fn pin_before(main_checkout: &Path, base_branch: &str) -> Result<Option<String>> {
    fetch_base_branch(main_checkout, base_branch)?;
    match read_pin_at_ref(main_checkout, &format!("origin/{base_branch}")) {
        Ok(pin) => Ok(pin),
        Err(ConductorError::Git(_)) => read_pin(main_checkout),
        Err(e) => Err(e),
    }
}

/// Bring `origin/<base>` up to date in the main checkout. A checkout with no `origin`
/// remote has nothing to fetch (the pin then comes from the checkout's file); a failed
/// fetch stops the bump rather than reading a possibly stale ref.
fn fetch_base_branch(main_checkout: &Path, base_branch: &str) -> Result<()> {
    let has_origin = git_in(main_checkout)
        .args(["remote", "get-url", "origin"])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    if !has_origin {
        return Ok(());
    }
    // An explicit refspec, so the fetch doesn't depend on `remote.origin.fetch`; its
    // `+refs/heads/` prefix also keeps a branch name from being read as an option.
    let refspec = format!("+refs/heads/{base_branch}:refs/remotes/origin/{base_branch}");
    check_output(git_in(main_checkout).args(["fetch", "-q", "origin", &refspec]))
        .map(|_| ())
        .map_err(|e| {
            ConductorError::InvalidInput(format!(
                "could not fetch origin {base_branch} to read the current pin: {e}"
            ))
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipeline::resolve::{install_fixture_base, install_fixture_base_requiring};
    use crate::test_helpers::{git_fixture, write_fixture};
    use std::cell::{Cell, RefCell};

    fn rel(tag: &str, body: &str) -> ReleaseInfo {
        ReleaseInfo {
            tag: tag.into(),
            body: Some(body.into()),
        }
    }

    fn pass(workflow: &str, id: &str) -> SmokeOutcome {
        SmokeOutcome {
            workflow: workflow.into(),
            status: CheckStatus::Pass,
            run_id: Some(id.into()),
            error: None,
            missing_inputs: vec![],
            warnings: vec![],
            note: None,
        }
    }

    fn all_pass() -> CheckResults {
        CheckResults {
            validate: ValidateOutcome {
                passed: true,
                detail: "5/5 workflow(s) passed.".into(),
            },
            smokes: vec![pass("ticket-to-pr", "R1"), pass("review-pr", "R2")],
        }
    }

    fn no_download(_: &str) -> Result<Vec<u8>> {
        Err(ConductorError::InvalidInput("network used".into()))
    }

    // -- plan -------------------------------------------------------------------------

    /// A repo checkout with the given `.conductor/` files, plus a cache holding bases.
    fn repo_with(files: &[(&str, &str)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        write_fixture(
            dir.path(),
            ".conductor/pipeline.toml",
            "base = \"0.25.0\"\n",
        );
        for (p, c) in files {
            write_fixture(dir.path(), &format!(".conductor/{p}"), c);
        }
        dir
    }

    fn fetched(cache: &Path, version: &str, files: &[(&str, &str)]) -> FetchedBase {
        let sha256 = install_fixture_base(cache, version, files);
        FetchedBase {
            path: cache.join(version),
            version: version.into(),
            sha256,
            commit: "fixture".into(),
            min_conductor: None,
            fetched: false,
        }
    }

    #[test]
    fn identical_file_is_deleted_and_differing_one_is_kept() {
        let cache = tempfile::tempdir().unwrap();
        let old = fetched(
            cache.path(),
            "0.25.0",
            &[("scripts/a.sh", "old a\n"), ("scripts/b.sh", "old b\n")],
        );
        let new = fetched(
            cache.path(),
            "0.26.0",
            &[
                ("scripts/a.sh", "same\n"),
                ("scripts/b.sh", "new b\n"),
                ("scripts/c.sh", "new c\n"),
            ],
        );
        let repo = repo_with(&[
            ("scripts/a.sh", "same\n"),
            ("scripts/b.sh", "old b\n"),
            ("scripts/own.sh", "mine\n"),
        ]);
        let plan = plan_bump(repo.path(), &new, Some(&old), false).unwrap();
        assert_eq!(plan.deleted, vec!["scripts/a.sh"]);
        assert_eq!(
            plan.deleted_stale,
            vec!["scripts/b.sh"],
            "b.sh equals the old base's"
        );
        assert!(plan.kept.is_empty());
        assert_eq!(plan.repo_only_count, 1);
    }

    #[test]
    fn with_keep_stale_an_unchanged_copy_is_kept_and_marked() {
        let cache = tempfile::tempdir().unwrap();
        let old = fetched(cache.path(), "0.25.0", &[("scripts/b.sh", "old b\n")]);
        let new = fetched(cache.path(), "0.26.0", &[("scripts/b.sh", "new b\n")]);
        let repo = repo_with(&[("scripts/b.sh", "old b\n")]);
        let plan = plan_bump(repo.path(), &new, Some(&old), true).unwrap();
        assert!(plan.deleted_stale.is_empty());
        assert_eq!(plan.kept.len(), 1);
        assert_eq!(plan.kept[0].file.path, "scripts/b.sh");
        assert!(plan.kept[0].stale_copy_of_from);
    }

    #[test]
    fn without_an_old_base_nothing_is_stale() {
        let cache = tempfile::tempdir().unwrap();
        let new = fetched(cache.path(), "0.26.0", &[("scripts/b.sh", "new b\n")]);
        let repo = repo_with(&[("scripts/b.sh", "old b\n")]);
        let plan = plan_bump(repo.path(), &new, None, false).unwrap();
        assert!(plan.deleted_stale.is_empty());
        assert_eq!(plan.kept.len(), 1);
        assert!(!plan.kept[0].stale_copy_of_from);
    }

    #[test]
    fn a_real_override_is_not_a_stale_copy() {
        let cache = tempfile::tempdir().unwrap();
        let old = fetched(cache.path(), "0.25.0", &[("scripts/b.sh", "old b\n")]);
        let new = fetched(cache.path(), "0.26.0", &[("scripts/b.sh", "new b\n")]);
        let repo = repo_with(&[("scripts/b.sh", "my b\nline\n")]);
        let plan = plan_bump(repo.path(), &new, Some(&old), false).unwrap();
        assert!(plan.deleted.is_empty());
        assert!(plan.deleted_stale.is_empty());
        assert!(!plan.kept[0].stale_copy_of_from);
        assert_eq!(plan.kept[0].file.added, 2);
        assert_eq!(plan.kept[0].file.removed, 1);
    }

    #[test]
    fn overrides_whose_base_copy_changed_are_marked_and_listed_first() {
        let cache = tempfile::tempdir().unwrap();
        let old = fetched(
            cache.path(),
            "0.25.0",
            &[("scripts/x.sh", "v1\n"), ("scripts/y.sh", "same\n")],
        );
        let new = fetched(
            cache.path(),
            "0.26.0",
            &[
                ("scripts/x.sh", "v2\n"),
                ("scripts/y.sh", "same\n"),
                ("scripts/z.sh", "added\n"),
            ],
        );
        let repo = repo_with(&[
            ("scripts/x.sh", "mine x\n"),
            ("scripts/y.sh", "mine y\n"),
            ("scripts/z.sh", "mine z\n"),
        ]);
        let plan = plan_bump(repo.path(), &new, Some(&old), false).unwrap();
        let order: Vec<(&str, bool)> = plan
            .kept
            .iter()
            .map(|k| (k.file.path.as_str(), k.file.base_changed))
            .collect();
        assert_eq!(
            order,
            [
                ("scripts/x.sh", true),
                ("scripts/z.sh", true),
                ("scripts/y.sh", false),
            ]
        );
        let x = plan.kept[0].file.base_diff.as_deref().unwrap();
        assert!(x.contains("--- base 0.25.0/scripts/x.sh"), "{x}");
        assert!(x.contains("+++ base 0.26.0/scripts/x.sh"), "{x}");
        assert!(x.contains("-v1\n+v2\n"), "{x}");
        let z = plan.kept[1].file.base_diff.as_deref().unwrap();
        assert!(z.starts_with("# new in the base since 0.25.0\n"), "{z}");
        assert!(z.contains("+added\n"), "{z}");
        assert_eq!(plan.kept[2].file.base_diff, None);

        // The plan JSON carries the marker flat on each kept override.
        let json = serde_json::to_value(&plan).unwrap();
        assert_eq!(json["kept"][0]["base_changed"], true);
        assert!(json["kept"][0]["base_diff"].is_string());
        assert!(json["kept"][2].get("base_changed").is_none(), "{json}");

        // Without the old base nothing is marked, and the order is by path.
        let plan = plan_bump(repo.path(), &new, None, false).unwrap();
        let paths: Vec<&str> = plan.kept.iter().map(|k| k.file.path.as_str()).collect();
        assert_eq!(paths, ["scripts/x.sh", "scripts/y.sh", "scripts/z.sh"]);
        assert!(plan
            .kept
            .iter()
            .all(|k| !k.file.base_changed && k.file.base_diff.is_none()));
    }

    #[test]
    fn a_script_override_in_another_language_is_kept_and_marked() {
        let cache = tempfile::tempdir().unwrap();
        let old = fetched(
            cache.path(),
            "0.25.0",
            &[("scripts/x.sh", "v1\n"), ("scripts/s.sh", "old s\n")],
        );
        let new = fetched(
            cache.path(),
            "0.26.0",
            &[("scripts/x.sh", "v2\n"), ("scripts/s.sh", "new s\n")],
        );
        let repo = repo_with(&[("scripts/x.py", "mine\n"), ("scripts/s.py", "old s\n")]);
        let plan = plan_bump(repo.path(), &new, Some(&old), false).unwrap();
        assert_eq!(plan.repo_only_count, 0);
        // s.py holds the old base's s.sh bytes: a stale copy, deleted by its own name.
        assert_eq!(plan.deleted_stale, vec!["scripts/s.py"]);
        assert_eq!(plan.kept.len(), 1);
        let x = &plan.kept[0].file;
        assert_eq!(x.path, "scripts/x.py");
        assert_eq!(x.base_path.as_deref(), Some("scripts/x.sh"));
        assert!(x.base_changed);
        let diff = x.base_diff.as_deref().unwrap();
        assert!(diff.contains("+++ base 0.26.0/scripts/x.sh"), "{diff}");
        assert!(diff.contains("-v1\n+v2\n"), "{diff}");
        let json = serde_json::to_value(&plan).unwrap();
        assert_eq!(json["kept"][0]["base_path"], "scripts/x.sh");
    }

    #[test]
    fn a_script_override_with_an_added_extension_is_kept_only_with_the_key() {
        let cache = tempfile::tempdir().unwrap();
        let new = fetched(cache.path(), "0.26.0", &[("scripts/x.sh", "v2\n")]);
        let repo = repo_with(&[("scripts/x.kts", "mine\n")]);
        let plan = plan_bump(repo.path(), &new, None, false).unwrap();
        assert_eq!((plan.kept.len(), plan.repo_only_count), (0, 1));

        write_fixture(
            repo.path(),
            ".conductor/pipeline.toml",
            "base = \"0.25.0\"\n\n[scripts]\nextensions = [\"kts\"]\n",
        );
        let plan = plan_bump(repo.path(), &new, None, false).unwrap();
        assert_eq!((plan.kept.len(), plan.repo_only_count), (1, 0));
        assert_eq!(plan.kept[0].file.path, "scripts/x.kts");
        assert_eq!(plan.kept[0].file.base_path.as_deref(), Some("scripts/x.sh"));
    }

    #[test]
    fn two_overrides_of_one_script_stop_the_plan() {
        let cache = tempfile::tempdir().unwrap();
        let new = fetched(cache.path(), "0.26.0", &[("scripts/x.sh", "v2\n")]);
        let repo = repo_with(&[("scripts/x.sh", "a\n"), ("scripts/x.py", "b\n")]);
        let err = plan_bump(repo.path(), &new, None, false)
            .unwrap_err()
            .to_string();
        assert!(err.contains(".conductor/scripts/x.py"), "{err}");
        assert!(err.contains(".conductor/scripts/x.sh"), "{err}");
    }

    #[test]
    fn a_stale_copy_kept_with_keep_stale_is_also_base_changed() {
        let cache = tempfile::tempdir().unwrap();
        let old = fetched(cache.path(), "0.25.0", &[("scripts/b.sh", "old b\n")]);
        let new = fetched(cache.path(), "0.26.0", &[("scripts/b.sh", "new b\n")]);
        let repo = repo_with(&[("scripts/b.sh", "old b\n")]);
        let plan = plan_bump(repo.path(), &new, Some(&old), true).unwrap();
        assert!(plan.kept[0].stale_copy_of_from);
        assert!(plan.kept[0].file.base_changed);
        assert!(plan.kept[0]
            .file
            .base_diff
            .as_deref()
            .unwrap()
            .contains("-old b\n+new b\n"));
    }

    #[test]
    fn github_scan_reports_file_line_and_text_of_each_hit() {
        let dir = tempfile::tempdir().unwrap();
        write_fixture(
            dir.path(),
            ".github/workflows/ci.yml",
            "name: ci\n  - run: .conductor/tests/run.sh\n  - run: ls\n",
        );
        write_fixture(
            dir.path(),
            ".github/actions/x/action.yml",
            "run: ./.conductor/tests/run.sh && .conductor/scripts/b.sh\n",
        );
        std::fs::write(dir.path().join(".github/blob.bin"), [0xff, 0xfe, 0x00]).unwrap();
        let scan = scan_github_mentions(
            dir.path(),
            &["tests/run.sh".to_string(), "scripts/b.sh".to_string()],
        );
        assert!(scan.errors.is_empty(), "non-UTF-8 is not an error");
        let hits = scan.mentions;
        let got: Vec<_> = hits
            .iter()
            .map(|h| (h.file.as_str(), h.line, h.deleted.as_str()))
            .collect();
        assert_eq!(
            got,
            vec![
                (".github/actions/x/action.yml", 1, ".conductor/scripts/b.sh"),
                (".github/actions/x/action.yml", 1, ".conductor/tests/run.sh"),
                (".github/workflows/ci.yml", 2, ".conductor/tests/run.sh"),
            ]
        );
        assert_eq!(hits[2].text, "- run: .conductor/tests/run.sh");
    }

    #[test]
    fn github_scan_without_a_github_dir_is_empty() {
        let dir = tempfile::tempdir().unwrap();
        let scan = scan_github_mentions(dir.path(), &["a.sh".to_string()]);
        assert!(scan.mentions.is_empty() && scan.errors.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn github_scan_reports_unreadable_paths() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        write_fixture(dir.path(), ".github/workflows/ci.yml", "run: x\n");
        let locked = dir.path().join(".github/workflows/locked.yml");
        std::fs::write(&locked, ".conductor/a.sh\n").unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        let scan = scan_github_mentions(dir.path(), &["a.sh".to_string()]);
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o644)).unwrap();
        if std::fs::read_to_string(&locked).is_ok() && scan.errors.is_empty() {
            return; // running as root: permissions don't apply
        }
        assert_eq!(scan.errors.len(), 1);
        assert!(scan.errors[0].starts_with(".github/workflows/locked.yml: "));
    }

    #[test]
    fn deletions_prune_empty_directories_only() {
        let repo = repo_with(&[
            ("prompts/snippets/x.md", "x\n"),
            ("prompts/keep.md", "k\n"),
            ("agents/a.md", "a\n"),
        ]);
        apply_deletions(
            repo.path(),
            &["prompts/snippets/x.md".into(), "agents/a.md".into()],
        )
        .unwrap();
        let c = repo.path().join(".conductor");
        assert!(!c.join("prompts/snippets").exists());
        assert!(!c.join("agents").exists());
        assert!(c.join("prompts/keep.md").exists());
        assert!(c.join("pipeline.toml").exists());
    }

    // -- notes ------------------------------------------------------------------------

    #[test]
    fn releases_between_orders_numerically_and_ignores_other_tags() {
        let all = vec![
            rel("v0.25.10", "ten"),
            rel("v0.25.9", "nine"),
            rel("v0.25.1", "one"),
            rel("nightly", "x"),
            rel("v0.27.0", "later"),
        ];
        let got = releases_between(&all, Some("0.25.1"), "0.25.10");
        let versions: Vec<_> = got.iter().map(|n| n.version.as_str()).collect();
        assert_eq!(versions, vec!["0.25.9", "0.25.10"]);
    }

    #[test]
    fn releases_between_without_a_from_has_only_the_target() {
        let all = vec![rel("v0.25.0", "a"), rel("v0.26.0", "b")];
        let got = releases_between(&all, None, "0.26.0");
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].version, "0.26.0");
    }

    #[test]
    fn a_missing_release_is_listed_as_unavailable() {
        let got = releases_between(&[rel("v0.25.2", "a")], Some("0.25.1"), "0.25.3");
        assert_eq!(got.len(), 2);
        assert_eq!(got[1].version, "0.25.3");
        assert_eq!(got[1].body, None);
    }

    #[test]
    fn linkify_points_refs_at_conductor_ai() {
        assert_eq!(
            linkify_notes("see #12 and (#3)\n"),
            "see devinrosen/conductor-ai#12 and (devinrosen/conductor-ai#3)\n"
        );
        assert_eq!(
            linkify_notes("owner/repo#12 abc#12 `#5`\n"),
            "owner/repo#12 abc#12 `#5`\n"
        );
        assert_eq!(linkify_notes("```\n#5\n```\n"), "```\n#5\n```\n");
        assert_eq!(linkify_notes("# Heading\n"), "# Heading\n");
    }

    #[test]
    fn linkify_defuses_closing_keywords_and_mentions() {
        assert_eq!(
            linkify_notes("Closes #12, fixes: #13\n"),
            "ref devinrosen/conductor-ai#12, ref: devinrosen/conductor-ai#13\n"
        );
        assert_eq!(
            linkify_notes("thanks @someone-1!\n"),
            "thanks `@someone-1`!\n"
        );
        assert_eq!(linkify_notes("mail a@b.com\n"), "mail a@b.com\n");
    }

    #[test]
    fn linkify_handles_non_ascii_before_refs() {
        assert_eq!(
            linkify_notes("(#3625–#3630)\n"),
            "(devinrosen/conductor-ai#3625–devinrosen/conductor-ai#3630)\n"
        );
        assert_eq!(
            linkify_notes("a —#5 →#5 🎉#5\n"),
            "a —devinrosen/conductor-ai#5 →devinrosen/conductor-ai#5 🎉devinrosen/conductor-ai#5\n"
        );
    }

    #[test]
    fn linkify_defuses_closing_keyword_after_non_ascii() {
        assert_eq!(
            linkify_notes("–Closes #12 —fixes #3 →resolves: #4 🎉closes #5\n"),
            "–ref devinrosen/conductor-ai#12 —ref devinrosen/conductor-ai#3 \
             →ref: devinrosen/conductor-ai#4 🎉ref devinrosen/conductor-ai#5\n"
        );
    }

    // -- body -------------------------------------------------------------------------

    fn report() -> BumpReport {
        BumpReport {
            repo: "alpha".into(),
            from: Some("0.25.0".into()),
            to: "0.26.0".into(),
            base_branch: "main".into(),
            dry_run: false,
            worktree_path: Some("/w".into()),
            branch: Some("chore/pipeline-base-0-26-0".into()),
            plan: BumpPlan {
                deleted: vec!["scripts/a.sh".into()],
                deleted_stale: vec!["scripts/c.sh".into()],
                kept: vec![KeptOverride {
                    file: Override {
                        path: "scripts/b.sh".into(),
                        added: 3,
                        removed: 1,
                        binary: false,
                        ..Default::default()
                    },
                    stale_copy_of_from: true,
                }],
                repo_only_count: 2,
            },
            validate: Some(ValidateOutcome {
                passed: true,
                detail: "ok".into(),
            }),
            smokes: vec![
                pass("review-pr", "R2"),
                SmokeOutcome {
                    workflow: "ticket-to-pr".into(),
                    status: CheckStatus::Skip,
                    run_id: None,
                    error: None,
                    missing_inputs: vec!["ticket_id".into()],
                    warnings: vec![],
                    note: None,
                },
            ],
            smoke_ticket: None,
            release_notes: vec![ReleaseNote {
                version: "0.26.0".into(),
                body: Some("Fixes #99 by @bob\n".into()),
            }],
            release_notes_error: None,
            old_base_error: None,
            keep_stale: true,
            github_mentions: vec![GithubMention {
                deleted: ".conductor/scripts/c.sh".into(),
                file: ".github/workflows/ci.yml".into(),
                line: 12,
                text: "run: .conductor/scripts/c.sh".into(),
            }],
            github_scan_errors: vec![],
            commit: None,
            pr_url: None,
            stopped: None,
        }
    }

    #[test]
    fn body_has_every_section_in_order() {
        let body = render_pr_body(&report(), Some("7"));
        let at = |h: &str| body.find(h).unwrap_or_else(|| panic!("no {h}: {body}"));
        let order = [
            "## Summary",
            "## Deleted",
            "## Deleted: unchanged copies of `0.25.0`",
            "## Referenced outside conductor",
            "## Overrides kept",
            "## Checks",
            "## Smokes",
            "## Base release notes",
        ];
        for w in order.windows(2) {
            assert!(at(w[0]) < at(w[1]), "{} before {}", w[0], w[1]);
        }
        assert!(body.contains("- `.conductor/scripts/a.sh`"));
        assert!(body.contains("`.conductor/scripts/b.sh` (+3 -1) — kept with --keep-stale"));
        assert!(body.contains("- `.conductor/scripts/c.sh`"));
        assert!(body.contains("Restore one if something outside conductor"));
        assert!(body.contains("- `.github/workflows/ci.yml:12`: ` run: .conductor/scripts/c.sh `"));
        assert!(body.contains("1 unchanged copie(s) of the old base deleted"));
        assert!(body.contains("- `review-pr`: pass, run `R2`"));
        assert!(
            body.contains("- `ticket-to-pr`: skipped, required input without a value: ticket_id")
        );
        assert!(body.contains("<summary>0.26.0</summary>"));
        assert!(body.contains("ref devinrosen/conductor-ai#99 by `@bob`"));
        assert!(body.ends_with("Closes #7\n"));
    }

    #[test]
    fn body_has_no_closes_without_a_ticket() {
        assert!(!render_pr_body(&report(), None).contains("Closes"));
    }

    #[test]
    fn body_lists_github_scan_errors_only_when_there_are_some() {
        let mut r = report();
        assert!(!render_pr_body(&r, None).contains("not fully scanned"));
        r.github_scan_errors = vec![".github/workflows: permission denied".into()];
        let body = render_pr_body(&r, None);
        assert!(body.contains("## `.github/` not fully scanned"), "{body}");
        assert!(
            body.contains("- .github/workflows: permission denied"),
            "{body}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn github_scan_reports_an_unreadable_directory_relative_to_the_root() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        write_fixture(dir.path(), ".github/workflows/ci.yml", "run: x\n");
        let locked = dir.path().join(".github/workflows/locked");
        std::fs::create_dir(&locked).unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        let scan = scan_github_mentions(dir.path(), &["a.sh".to_string()]);
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        if scan.errors.is_empty() {
            return; // running as root: permissions don't apply
        }
        assert_eq!(scan.errors.len(), 1);
        assert!(
            scan.errors[0].starts_with(".github/workflows/locked: "),
            "{:?}",
            scan.errors
        );
        assert!(!scan.errors[0].contains(dir.path().to_str().unwrap()));
    }

    #[test]
    fn a_huge_body_falls_back_to_release_links() {
        let mut r = report();
        r.release_notes = (0..20)
            .map(|i| ReleaseNote {
                version: format!("0.26.{i}"),
                body: Some("x".repeat(7000)),
            })
            .collect();
        let body = render_pr_body(&r, None);
        assert!(body.chars().count() < MAX_BODY_CHARS, "{}", body.len());
        assert!(body.contains("releases/tag/v0.26.19"));
    }

    /// `report()` with a base-changed override ahead of the unmarked one.
    fn report_with_base_change(diff: Option<&str>) -> BumpReport {
        let mut r = report();
        r.plan.kept.insert(
            0,
            KeptOverride {
                file: Override {
                    path: "scripts/x.sh".into(),
                    added: 1,
                    removed: 1,
                    binary: diff.is_none(),
                    base_changed: true,
                    base_diff: diff.map(str::to_string),
                    base_path: None,
                },
                stale_copy_of_from: false,
            },
        );
        r.plan.kept[1].stale_copy_of_from = false;
        r
    }

    #[test]
    fn body_marks_base_changed_overrides_first_with_the_base_diff() {
        let diff =
            "--- base 0.25.0/scripts/x.sh\n+++ base 0.26.0/scripts/x.sh\n@@ -1 +1 @@\n-v1\n+v2\n";
        let body = render_pr_body(&report_with_base_change(Some(diff)), None);
        assert!(
            body.contains("2 override(s) kept, 1 of them changed in the base since `0.25.0`."),
            "{body}"
        );
        assert!(
            body.contains("1 override(s) marked **base changed since your pin**"),
            "{body}"
        );
        let marked = body
            .find("- `.conductor/scripts/x.sh` (+1 -1) — **base changed since your pin** (`0.25.0` → `0.26.0`)\n")
            .unwrap_or_else(|| panic!("{body}"));
        let unmarked = body
            .find("- `.conductor/scripts/b.sh` (+3 -1)\n")
            .unwrap_or_else(|| panic!("{body}"));
        assert!(marked < unmarked, "{body}");
        let details = body
            .find("  <details><summary>Base diff 0.25.0 → 0.26.0</summary>\n\n  ```diff\n  --- base 0.25.0/scripts/x.sh\n")
            .unwrap_or_else(|| panic!("{body}"));
        assert!(marked < details && details < unmarked, "{body}");
        assert!(
            body.contains("  -v1\n  +v2\n  ```\n\n  </details>\n"),
            "{body}"
        );
        // Only the marked override has a diff block.
        assert_eq!(body.matches("<summary>Base diff").count(), 1);
    }

    #[test]
    fn a_base_diff_with_backticks_gets_a_longer_fence() {
        let diff = "@@ -1 +1 @@\n-echo `a`\n+echo ```b```\n";
        let body = render_pr_body(&report_with_base_change(Some(diff)), None);
        assert!(body.contains("  ````diff\n"), "{body}");
        assert!(body.contains("\n  ````\n"), "{body}");
        assert_eq!(longest_backtick_run(diff), 3);
        assert_eq!(longest_backtick_run("none"), 0);
    }

    #[test]
    fn a_binary_base_change_says_there_is_no_diff() {
        let body = render_pr_body(&report_with_base_change(None), None);
        assert!(body.contains("**base changed since your pin**"), "{body}");
        assert!(body.contains("  Binary file; no diff.\n"), "{body}");
    }

    #[test]
    fn without_marks_the_body_has_no_marker_or_count() {
        let body = render_pr_body(&report(), None);
        assert!(!body.contains("base changed since your pin"), "{body}");
        assert!(!body.contains("of them changed in the base"), "{body}");
        assert!(!body.contains("<summary>Base diff"), "{body}");
    }

    #[test]
    fn an_unfetched_old_base_says_overrides_are_not_marked() {
        let mut r = report();
        r.old_base_error = Some("base 0.25.0: 404".into());
        let body = render_pr_body(&r, None);
        assert!(
            body.contains("can't tell whether the base changed an override's file since the old pin, so none is marked"),
            "{body}"
        );
    }

    #[test]
    fn a_huge_body_drops_the_base_diffs_after_the_notes() {
        let diff: String = (0..80)
            .map(|i| format!("+{}\n", "x".repeat(48 + i % 2)))
            .collect();
        let mut r = report_with_base_change(Some(diff.as_str()));
        let template = r.plan.kept[0].clone();
        r.plan.kept = (0..30)
            .map(|i| {
                let mut k = template.clone();
                k.file.path = format!("scripts/x{i:02}.sh");
                k
            })
            .collect();
        let body = render_pr_body(&r, None);
        assert!(body.chars().count() < MAX_BODY_CHARS, "{}", body.len());
        assert!(!body.contains("<summary>Base diff"), "{body}");
        assert!(
            body.contains(
                "Base diffs omitted for size; run `conductor pipeline drift --since 0.25.0`"
            ),
            "{body}"
        );
        assert!(body.contains("**base changed since your pin**"));
        // The release notes went to links first.
        assert!(!body.contains("ref devinrosen/conductor-ai#99"), "{body}");
    }

    #[test]
    fn strip_drops_release_pr_only_text_and_keeps_the_notes() {
        let body = "Intro paragraph.\n\n> **Merge with \"Rebase and merge\", not squash.** The branch\n> carries 9 commits.\n\n## Included\n- a (#1)\n\n🤖 Generated with [Claude Code](https://claude.com/claude-code)\n\nhttps://claude.ai/code/session_abc\n\n**Full Changelog**: https://x/compare/a...b\n";
        let out = strip_release_pr_only(body);
        assert_eq!(
            out,
            "Intro paragraph.\n\n## Included\n- a (#1)\n\n**Full Changelog**: https://x/compare/a...b"
        );
    }

    #[test]
    fn strip_drops_a_marked_section_and_an_unclosed_one_drops_the_rest() {
        let marked = "before\n<!-- release-pr-only -->\nsecret\n<!-- /release-pr-only -->\nafter\n";
        assert_eq!(strip_release_pr_only(marked), "before\nafter");
        let open = "before\n<!-- release-pr-only -->\nsecret\nmore\n";
        assert_eq!(strip_release_pr_only(open), "before");
    }

    #[test]
    fn strip_keeps_fenced_text_and_ordinary_blockquotes() {
        let body = "```\n> **Merge with x**\n```\n\n> Note: keep me\n";
        assert_eq!(strip_release_pr_only(body), body.trim_end());
    }

    #[test]
    fn a_bump_pr_body_has_no_release_pr_only_text() {
        let mut r = report();
        r.release_notes = vec![ReleaseNote {
            version: "0.26.0".into(),
            body: Some("Notes here.\n\n> **Merge with \"Rebase and merge\", not squash.** 9 commits.\n\n🤖 Generated with Claude\nhttps://claude.ai/code/session_x\n\n**Full Changelog**: https://x\n".into()),
        }];
        let body = render_pr_body(&r, None);
        assert!(!body.contains("Merge with"));
        assert!(!body.contains("Generated with"));
        assert!(!body.contains("claude.ai/code/session"));
        assert!(body.contains("Notes here."));
        assert!(body.contains("**Full Changelog**"));
    }

    #[test]
    fn a_release_body_of_only_release_pr_text_links_the_release() {
        let mut r = report();
        r.release_notes = vec![ReleaseNote {
            version: "0.26.0".into(),
            body: Some("> **Merge with \"Rebase and merge\", not squash.** 9 commits.\n\n🤖 Generated with [Claude Code](https://claude.com/claude-code)\n".into()),
        }];
        let body = render_pr_body(&r, None);
        assert!(!body.contains("Merge with"));
        assert!(!body.contains("Generated with"));
        assert!(body.contains("<summary>0.26.0</summary>\n\nRelease notes: https://github.com/"));
        assert!(body.contains("releases/tag/v0.26.0"));
    }

    #[test]
    fn a_failed_notes_lookup_links_the_releases_page() {
        let mut r = report();
        r.release_notes.clear();
        r.release_notes_error = Some("gh not found".into());
        let body = render_pr_body(&r, None);
        assert!(body.contains("Could not fetch them (gh not found)"));
    }

    #[test]
    fn title_names_the_ticket() {
        assert_eq!(
            pr_title("0.26.0", Some("12")),
            "chore(pipeline): move to pipeline base 0.26.0 (#12)"
        );
    }

    #[test]
    fn check_failure_names_the_first_problem() {
        assert_eq!(all_pass().failure(), None);
        let mut c = all_pass();
        c.smokes[1].status = CheckStatus::Fail;
        c.smokes[1].error = Some("boom".into());
        assert!(c.failure().unwrap().contains("`review-pr`"));
        c.validate.passed = false;
        assert!(c.failure().unwrap().contains("validate --all"));
    }

    #[test]
    fn release_lines_parse() {
        let got = parse_release_lines(
            "{\"tag\":\"v0.1.0\",\"body\":\"a\"}\n\n{\"tag\":\"v0.2.0\",\"body\":null}\n",
        )
        .unwrap();
        assert_eq!(got.len(), 2);
        assert_eq!(got[1].body, None);
        assert!(parse_release_lines("nope").is_err());
    }

    // -- bump_in_worktree ---------------------------------------------------------------

    struct Fixture {
        _root: tempfile::TempDir,
        wt: PathBuf,
        cache: PathBuf,
    }

    /// A git repo (standing in for a worktree) pinned to 0.25.0 with one file identical to
    /// base 0.26.0 and one override; bases 0.25.0 and 0.26.0 sit in a cache.
    fn fixture() -> Fixture {
        let root = tempfile::tempdir().unwrap();
        let wt = root.path().join("wt");
        std::fs::create_dir_all(&wt).unwrap();
        git_fixture(&wt, &["init", "-q", "-b", "main"]);
        git_fixture(&wt, &["config", "user.name", "t"]);
        git_fixture(&wt, &["config", "user.email", "t@example.com"]);
        git_fixture(&wt, &["config", "commit.gpgsign", "false"]);
        write_fixture(&wt, "src/lib.rs", "// code\n");
        write_fixture(
            &wt,
            ".conductor/pipeline.toml",
            "# pin\nbase = \"0.25.0\"\n",
        );
        write_fixture(&wt, ".conductor/scripts/a.sh", "same\n");
        write_fixture(&wt, ".conductor/scripts/b.sh", "mine\n");
        write_fixture(&wt, ".conductor/scripts/own.sh", "own\n");
        write_fixture(&wt, ".conductor/scripts/c.sh", "old c\n");
        write_fixture(
            &wt,
            ".github/workflows/ci.yml",
            "jobs:\n  t:\n    run: .conductor/scripts/c.sh\n",
        );
        git_fixture(&wt, &["add", "-A"]);
        git_fixture(&wt, &["commit", "-q", "-m", "init"]);
        git_fixture(&wt, &["checkout", "-q", "-b", "chore/pipeline-base-0-26-0"]);
        let cache = root.path().join("cache");
        install_fixture_base(
            &cache,
            "0.25.0",
            &[
                ("scripts/a.sh", "old a\n"),
                ("scripts/b.sh", "old b\n"),
                ("scripts/c.sh", "old c\n"),
            ],
        );
        install_fixture_base(
            &cache,
            "0.26.0",
            &[
                ("scripts/a.sh", "same\n"),
                ("scripts/b.sh", "new b\n"),
                ("scripts/c.sh", "new c\n"),
            ],
        );
        Fixture {
            _root: root,
            wt,
            cache,
        }
    }

    struct Calls {
        published: RefCell<Vec<PublishRequest>>,
        checks: Cell<usize>,
        /// The ticket ID each checker call got.
        smoke_tickets: RefCell<Vec<Option<String>>>,
    }

    fn run(f: &Fixture, results: CheckResults, calls: &Calls) -> Result<BumpReport> {
        run_with_ticket(f, results, calls, None)
    }

    fn run_with_ticket(
        f: &Fixture,
        results: CheckResults,
        calls: &Calls,
        smoke_ticket: Option<&SmokeTicket>,
    ) -> Result<BumpReport> {
        let lister = || Ok(vec![rel("v0.26.0", "Closes #5")]);
        let checker = |_: &Path, ticket: Option<&str>| {
            calls.checks.set(calls.checks.get() + 1);
            calls
                .smoke_tickets
                .borrow_mut()
                .push(ticket.map(str::to_string));
            Ok(results.clone())
        };
        let publisher = |req: &PublishRequest| {
            calls.published.borrow_mut().push(req.clone());
            Ok("https://github.com/o/r/pull/1".to_string())
        };
        let deps = BumpDeps {
            download: &no_download,
            cache_root: f.cache.clone(),
            release_url: "http://unused".into(),
            release_lister: &lister,
            checker: &checker,
            publisher: &publisher,
        };
        bump_in_worktree(
            &WorktreeBump {
                repo: "alpha",
                owner: "o",
                repo_name: "r",
                worktree_path: &f.wt,
                branch: "chore/pipeline-base-0-26-0",
                base_branch: "main",
                from: Some("0.25.0"),
                to: "0.26.0",
                ticket_number: Some("7"),
                smoke_ticket,
                keep_stale: false,
            },
            &deps,
        )
    }

    fn calls() -> Calls {
        Calls {
            published: RefCell::new(vec![]),
            checks: Cell::new(0),
            smoke_tickets: RefCell::new(vec![]),
        }
    }

    fn fallback_ticket() -> SmokeTicket {
        SmokeTicket {
            id: "01TICKET".into(),
            source_id: "42".into(),
            source_type: "github".into(),
            title: "Some open issue".into(),
            given: false,
            same_repo_github: true,
        }
    }

    fn ticket_skip() -> SmokeOutcome {
        SmokeOutcome {
            workflow: "ticket-to-pr".into(),
            status: CheckStatus::Skip,
            run_id: None,
            error: None,
            missing_inputs: vec!["ticket_id".into()],
            warnings: vec![],
            note: None,
        }
    }

    #[test]
    fn the_fallback_ticket_reaches_the_checker_and_the_body_names_it() {
        let f = fixture();
        let c = calls();
        let t = fallback_ticket();
        let report = run_with_ticket(&f, all_pass(), &c, Some(&t)).unwrap();
        assert_eq!(
            *c.smoke_tickets.borrow(),
            vec![Some("01TICKET".to_string())]
        );
        assert_eq!(report.smoke_ticket, Some(t));
        let published = c.published.borrow();
        let body = &published[0].body;
        assert!(
            body.contains("Smoked with ticket #42 (` Some open issue `)"),
            "{body}"
        );
        // The fallback ticket is never closed; the Closes line stays the --ticket one.
        assert!(!body.contains("Closes #42"), "{body}");
    }

    /// The `Smoked with ticket` line of the PR body a fallback ticket titled `title` produces.
    fn smoked_line_for_title(title: &str) -> String {
        let f = fixture();
        let c = calls();
        let t = SmokeTicket {
            title: title.into(),
            ..fallback_ticket()
        };
        run_with_ticket(&f, all_pass(), &c, Some(&t)).unwrap();
        let published = c.published.borrow();
        let body = published[0].body.clone();
        body.lines()
            .find(|l| l.starts_with("Smoked with ticket"))
            .unwrap_or_else(|| panic!("no Smoked line in {body}"))
            .to_string()
    }

    #[test]
    fn a_title_with_backticks_is_fenced_longer_than_its_longest_run() {
        for title in ["a `` b", "a ``` b", "`lead", "trail`", "``` ``"] {
            let line = smoked_line_for_title(title);
            let fence = "`".repeat(longest_backtick_run(title) + 1);
            let expected = format!("({fence} {title} {fence})");
            assert!(line.contains(&expected), "{title:?}: {line}");
            // Nothing outside the span's own fences is as long as the fence.
            assert!(
                longest_backtick_run(&line.replace(&expected, "")) < fence.len(),
                "{title:?}: {line}"
            );
        }
    }

    #[test]
    fn a_title_loses_newlines_and_control_characters() {
        let line = smoked_line_for_title("one\ntwo\r\n@someone\t\u{7}three\u{1b}[0m");
        assert!(
            line.contains("(` onetwo@someonethree[0m `)"),
            "single line without controls: {line}"
        );
        assert!(!line.chars().any(|c| c.is_control()), "{line:?}");
    }

    #[test]
    fn is_repo_github_issue_needs_the_same_repo_and_a_github_source() {
        let ticket = |repo_id: &str, source_type: &str| crate::tickets::Ticket {
            id: "01T".into(),
            repo_id: repo_id.into(),
            source_type: source_type.into(),
            source_id: "1".into(),
            title: "t".into(),
            body: String::new(),
            state: "open".into(),
            labels: String::new(),
            assignee: None,
            priority: None,
            url: String::new(),
            synced_at: String::new(),
            raw_json: String::new(),
            workflow: None,
            agent_map: None,
        };
        assert!(is_repo_github_issue(&ticket("r1", "github"), "r1"));
        assert!(!is_repo_github_issue(&ticket("r2", "github"), "r1"));
        assert!(!is_repo_github_issue(&ticket("r1", "jira"), "r1"));
    }

    #[test]
    fn a_given_ticket_is_not_passed_to_the_checker_or_named_as_a_fallback() {
        let f = fixture();
        let c = calls();
        let t = SmokeTicket {
            given: true,
            ..fallback_ticket()
        };
        run_with_ticket(&f, all_pass(), &c, Some(&t)).unwrap();
        assert_eq!(*c.smoke_tickets.borrow(), vec![None]);
        assert!(!c.published.borrow()[0].body.contains("Smoked with ticket"));
    }

    #[test]
    fn without_any_ticket_a_ticket_skip_says_the_repo_has_none() {
        let f = fixture();
        let mut results = all_pass();
        results.smokes[0] = ticket_skip();
        let c = calls();
        let report = run_with_ticket(&f, results, &c, None).unwrap();
        assert_eq!(*c.smoke_tickets.borrow(), vec![None]);
        assert_eq!(report.smokes[0].note.as_deref(), Some(NO_TICKETS_NOTE));
        // Other smokes get no note.
        assert_eq!(report.smokes[1].note, None);
        let published = c.published.borrow();
        let body = &published[0].body;
        assert!(
            body.contains(
                "- `ticket-to-pr`: skipped, required input without a value: ticket_id; \
                 the repo has no tickets conductor knows"
            ),
            "{body}"
        );
    }

    #[test]
    fn with_a_ticket_a_ticket_skip_gets_no_note() {
        let f = fixture();
        let mut results = all_pass();
        results.smokes[0] = ticket_skip();
        let c = calls();
        let t = fallback_ticket();
        let report = run_with_ticket(&f, results, &c, Some(&t)).unwrap();
        assert_eq!(report.smokes[0].note, None);
    }

    fn ticket_row(conn: &Connection, repo_id: &str, source_id: &str, state: &str, ts: &str) {
        let mut input = crate::test_helpers::make_ticket(source_id, &format!("Issue {source_id}"));
        input.state = state.to_string();
        crate::tickets::TicketSyncer::new(conn)
            .upsert_tickets(repo_id, &[input])
            .unwrap();
        conn.execute(
            "UPDATE tickets SET synced_at = ?1 WHERE repo_id = ?2 AND source_id = ?3",
            rusqlite::params![ts, repo_id, source_id],
        )
        .unwrap();
    }

    #[test]
    fn is_base_repo_matches_only_conductor_ai() {
        assert!(is_base_repo("git@github.com:devinrosen/conductor-ai.git"));
        assert!(is_base_repo("https://github.com/devinrosen/conductor-ai"));
        assert!(!is_base_repo("https://github.com/example/ios-app"));
        assert!(!is_base_repo("/local/path"));
    }

    #[test]
    fn resolve_smoke_ticket_without_tickets_is_none() {
        let conn = crate::test_helpers::create_test_conn();
        crate::test_helpers::insert_test_repo(&conn, "r1", "alpha", "/tmp/alpha");
        assert_eq!(resolve_smoke_ticket(&conn, "r1", None).unwrap(), None);
    }

    #[test]
    fn resolve_smoke_ticket_falls_back_to_the_most_recent_open_ticket() {
        let conn = crate::test_helpers::create_test_conn();
        crate::test_helpers::insert_test_repo(&conn, "r1", "alpha", "/tmp/alpha");
        ticket_row(&conn, "r1", "1", "open", "2026-01-01T00:00:00Z");
        ticket_row(&conn, "r1", "2", "open", "2026-02-01T00:00:00Z");
        ticket_row(&conn, "r1", "3", "closed", "2026-03-01T00:00:00Z");
        let t = resolve_smoke_ticket(&conn, "r1", None).unwrap().unwrap();
        assert_eq!(t.source_id, "2");
        assert!(!t.given);
        assert!(t.same_repo_github);
        assert_eq!(t.label(), "#2");
    }

    #[test]
    fn resolve_smoke_ticket_prefers_the_given_ticket() {
        let conn = crate::test_helpers::create_test_conn();
        crate::test_helpers::insert_test_repo(&conn, "r1", "alpha", "/tmp/alpha");
        ticket_row(&conn, "r1", "1", "open", "2026-01-01T00:00:00Z");
        ticket_row(&conn, "r1", "2", "closed", "2020-01-01T00:00:00Z");
        let given = crate::tickets::TicketSyncer::new(&conn)
            .get_by_source_id("r1", "2")
            .unwrap();
        let t = resolve_smoke_ticket(&conn, "r1", Some(&given))
            .unwrap()
            .unwrap();
        assert_eq!(t.id, given.id);
        assert!(t.given);
    }

    fn commit_count(wt: &Path) -> usize {
        let out = check_output(git_in(wt).args(["rev-list", "--count", "HEAD"])).unwrap();
        String::from_utf8_lossy(&out.stdout).trim().parse().unwrap()
    }

    /// The `#:schema` line (#4425) of `name`'s schema at version `v`.
    fn schema_line(name: &str, v: &str) -> String {
        format!(
            "#:schema https://raw.githubusercontent.com/{BASE_OWNER}/{BASE_REPO}/v{v}/docs/schemas/{name}.json"
        )
    }

    #[test]
    fn bump_moves_the_schema_line_of_pipeline_toml_and_verify_toml() {
        let f = fixture();
        let pin = |v: &str| format!("{}\n# pin\nbase = \"{v}\"\n", schema_line("pipeline", v));
        let verify = |v: &str| format!("{}\r\ncrates = [\"a\"]\r\n", schema_line("verify", v));
        write_fixture(&f.wt, PIN_FILE, pin("0.25.0"));
        write_fixture(&f.wt, VERIFY_CONFIG_PATH, verify("0.25.0"));
        git_fixture(&f.wt, &["add", "-A"]);
        git_fixture(&f.wt, &["commit", "-q", "-m", "schema lines"]);

        let report = run(&f, all_pass(), &calls()).unwrap();

        assert_eq!(report.stopped, None);
        let read = |file: &str| std::fs::read_to_string(f.wt.join(file)).unwrap();
        assert_eq!(read(PIN_FILE), pin("0.26.0"));
        assert_eq!(read(VERIFY_CONFIG_PATH), verify("0.26.0"));
        // The bump's commit has both.
        let files =
            check_output(git_in(&f.wt).args(["show", "--name-only", "--format=", "HEAD"])).unwrap();
        let files = String::from_utf8_lossy(&files.stdout).to_string();
        assert!(files.contains(PIN_FILE), "{files}");
        assert!(files.contains(VERIFY_CONFIG_PATH), "{files}");
    }

    #[test]
    fn bump_adds_no_schema_line_to_a_file_without_one() {
        let f = fixture();
        let verify = "crates = [\"a\"]\n";
        write_fixture(&f.wt, VERIFY_CONFIG_PATH, verify);
        git_fixture(&f.wt, &["add", "-A"]);
        git_fixture(&f.wt, &["commit", "-q", "-m", "verify"]);

        let report = run(&f, all_pass(), &calls()).unwrap();

        assert_eq!(report.stopped, None);
        // Only `base` changed.
        assert_eq!(
            std::fs::read_to_string(f.wt.join(PIN_FILE)).unwrap(),
            "# pin\nbase = \"0.26.0\"\n"
        );
        assert_eq!(
            std::fs::read_to_string(f.wt.join(VERIFY_CONFIG_PATH)).unwrap(),
            verify
        );
        let files =
            check_output(git_in(&f.wt).args(["show", "--name-only", "--format=", "HEAD"])).unwrap();
        let files = String::from_utf8_lossy(&files.stdout).to_string();
        assert!(!files.contains(VERIFY_CONFIG_PATH), "{files}");
    }

    #[test]
    fn all_checks_passing_commits_only_conductor_and_opens_the_pr() {
        let f = fixture();
        write_fixture(&f.wt, "src/unrelated.rs", "// stray\n");
        let c = calls();
        let report = run(&f, all_pass(), &c).unwrap();

        assert_eq!(report.stopped, None);
        assert_eq!(
            report.pr_url.as_deref(),
            Some("https://github.com/o/r/pull/1")
        );
        assert_eq!(report.plan.deleted, vec!["scripts/a.sh"]);
        assert_eq!(report.plan.kept[0].file.path, "scripts/b.sh");
        assert_eq!(report.plan.deleted_stale, vec!["scripts/c.sh"]);
        assert_eq!(report.github_mentions.len(), 1);
        assert_eq!(report.github_mentions[0].file, ".github/workflows/ci.yml");
        assert_eq!(report.github_mentions[0].line, 3);

        // One new commit with the pin and the deletion, not the stray file.
        assert_eq!(commit_count(&f.wt), 2);
        let files =
            check_output(git_in(&f.wt).args(["show", "--name-only", "--format=", "HEAD"])).unwrap();
        let files = String::from_utf8_lossy(&files.stdout).to_string();
        assert!(files.contains(".conductor/pipeline.toml"), "{files}");
        assert!(files.contains(".conductor/scripts/a.sh"), "{files}");
        assert!(files.contains(".conductor/scripts/c.sh"), "{files}");
        assert!(!f.wt.join(".conductor/scripts/c.sh").exists());
        assert!(!files.contains("unrelated"), "{files}");
        assert!(!f.wt.join(".conductor/scripts/a.sh").exists());
        assert!(f.wt.join(".conductor/scripts/b.sh").exists());
        assert_eq!(
            std::fs::read_to_string(f.wt.join(".conductor/pipeline.toml")).unwrap(),
            "# pin\nbase = \"0.26.0\"\n"
        );

        let published = c.published.borrow();
        assert_eq!(published.len(), 1);
        let req = &published[0];
        assert_eq!(
            req.title,
            "chore(pipeline): move to pipeline base 0.26.0 (#7)"
        );
        assert_eq!(req.base_branch, "main");
        assert!(req.body.contains("`.conductor/scripts/a.sh`"));
        assert!(req.body.contains("`.conductor/scripts/b.sh`"));
        assert!(req
            .body
            .contains("## Deleted: unchanged copies of `0.25.0`"));
        assert!(req.body.contains("- `.conductor/scripts/c.sh`"));
        assert!(req.body.contains("## Referenced outside conductor"));
        assert!(req.body.contains("`.github/workflows/ci.yml:3`"));
        assert!(req.body.contains("run `R1`"));
        assert!(req.body.contains("ref devinrosen/conductor-ai#5"));
    }

    #[test]
    fn a_failed_validate_stops_before_commit_and_pr() {
        let f = fixture();
        let mut results = all_pass();
        results.validate = ValidateOutcome {
            passed: false,
            detail: "1 workflow failed".into(),
        };
        let c = calls();
        let report = run(&f, results, &c).unwrap();
        assert!(report.stopped.unwrap().contains("validate --all"));
        assert_eq!(report.pr_url, None);
        assert!(c.published.borrow().is_empty());
        assert_eq!(commit_count(&f.wt), 1, "nothing committed");
    }

    #[test]
    fn a_failed_smoke_stops_before_commit_and_pr() {
        let f = fixture();
        let mut results = all_pass();
        results.smokes[0].status = CheckStatus::Fail;
        results.smokes[0].error = Some("bad".into());
        let c = calls();
        let report = run(&f, results, &c).unwrap();
        assert!(report.stopped.unwrap().contains("`ticket-to-pr`"));
        assert!(c.published.borrow().is_empty());
        assert_eq!(commit_count(&f.wt), 1);
    }

    #[test]
    fn a_skipped_smoke_does_not_block() {
        let f = fixture();
        let mut results = all_pass();
        results.smokes[0] = SmokeOutcome {
            workflow: "ticket-to-pr".into(),
            status: CheckStatus::Skip,
            run_id: None,
            error: None,
            missing_inputs: vec!["ticket_id".into()],
            warnings: vec![],
            note: None,
        };
        let c = calls();
        let report = run(&f, results, &c).unwrap();
        assert_eq!(report.stopped, None);
        assert_eq!(c.published.borrow().len(), 1);
        assert_eq!(c.checks.get(), 1);
    }

    #[test]
    fn a_rerun_with_the_commit_already_made_still_publishes() {
        let f = fixture();
        let c = calls();
        run(&f, all_pass(), &c).unwrap();
        let again = run(&f, all_pass(), &c).unwrap();
        assert_eq!(again.stopped, None);
        assert_eq!(commit_count(&f.wt), 2, "no second commit");
        assert_eq!(c.published.borrow().len(), 2);
    }

    #[test]
    fn a_rerun_after_a_failed_smoke_reports_the_earlier_deletions() {
        let clean = fixture();
        let want = run(&clean, all_pass(), &calls()).unwrap();
        assert_eq!(want.plan.deleted, ["scripts/a.sh"]);
        assert_eq!(want.plan.deleted_stale, ["scripts/c.sh"]);

        let f = fixture();
        let c = calls();
        let mut failing = all_pass();
        failing.smokes[0].status = CheckStatus::Fail;
        failing.smokes[0].error = Some("bad".into());
        let first = run(&f, failing, &c).unwrap();
        assert!(first.stopped.is_some());
        let again = run(&f, all_pass(), &c).unwrap();
        assert_eq!(again.stopped, None);
        assert_eq!(again.plan, want.plan);
        assert_eq!(again.github_mentions, want.github_mentions);
        assert!(!again.github_mentions.is_empty());
        let body = &c.published.borrow()[0].body;
        assert!(body.contains("`.conductor/scripts/a.sh`"), "{body}");
        assert!(body.contains("`.conductor/scripts/c.sh`"), "{body}");
    }

    #[test]
    fn a_committed_rerun_keeps_the_deletion_lists() {
        let f = fixture();
        let c = calls();
        run(&f, all_pass(), &c).unwrap();
        let again = run(&f, all_pass(), &c).unwrap();
        assert_eq!(again.plan.deleted, ["scripts/a.sh"]);
        assert_eq!(again.plan.deleted_stale, ["scripts/c.sh"]);
    }

    #[test]
    fn a_file_the_person_deleted_is_not_listed() {
        let f = fixture();
        std::fs::remove_file(f.wt.join(".conductor/scripts/b.sh")).unwrap();
        let r = run(&f, all_pass(), &calls()).unwrap();
        assert!(!r.plan.deleted.iter().any(|p| p == "scripts/b.sh"));
        assert!(!r.plan.deleted_stale.iter().any(|p| p == "scripts/b.sh"));
    }

    #[test]
    fn a_file_restored_after_a_stop_is_kept_on_the_rerun() {
        let f = fixture();
        let c = calls();
        let mut failing = all_pass();
        failing.smokes[0].status = CheckStatus::Fail;
        failing.smokes[0].error = Some("bad".into());
        run(&f, failing, &c).unwrap();
        write_fixture(&f.wt, ".conductor/scripts/a.sh", "fixed locally\n");
        let again = run(&f, all_pass(), &c).unwrap();
        assert!(!again.plan.deleted.iter().any(|p| p == "scripts/a.sh"));
        assert!(again
            .plan
            .kept
            .iter()
            .any(|k| k.file.path == "scripts/a.sh"));
        assert!(f.wt.join(".conductor/scripts/a.sh").exists());
    }

    // -- run_bump -----------------------------------------------------------------------

    /// Run `run_bump` for a repo registered at the fixture's checkout (pinned to 0.25.0).
    fn run_bump_on(f: &Fixture, version: &str, dry_run: bool) -> Result<BumpReport> {
        run_bump_with(f, version, dry_run, false)
    }

    fn run_bump_with(
        f: &Fixture,
        version: &str,
        dry_run: bool,
        keep_stale: bool,
    ) -> Result<BumpReport> {
        let conn = crate::test_helpers::create_test_conn();
        crate::test_helpers::insert_test_repo(&conn, "r1", "alpha", &f.wt.display().to_string());
        let lister = || Ok(vec![rel("v0.26.0", "notes")]);
        let checker = |_: &Path, _: Option<&str>| -> Result<CheckResults> {
            panic!("no checks in these tests")
        };
        let publisher = |_: &PublishRequest| -> Result<String> { panic!("no PR in these tests") };
        let deps = BumpDeps {
            download: &no_download,
            cache_root: f.cache.clone(),
            release_url: "http://unused".into(),
            release_lister: &lister,
            checker: &checker,
            publisher: &publisher,
        };
        run_bump(
            &conn,
            &Config::default(),
            "alpha",
            &BumpOptions {
                version: version.into(),
                from_branch: Some("main".into()),
                ticket: None,
                dry_run,
                keep_stale,
            },
            &deps,
        )
    }

    #[test]
    fn run_bump_refuses_the_version_already_pinned() {
        let f = fixture();
        let err = run_bump_on(&f, "0.25.0", false).unwrap_err().to_string();
        assert!(err.contains("already pins"), "{err}");
    }

    /// Give the fixture's checkout an `origin` (a bare clone on disk) and then move the
    /// remote's `main` to pin `pin` from a second clone, leaving the checkout's
    /// `origin/main` behind the remote.
    fn put_tracking_ref_behind(f: &Fixture, pin: &str) -> PathBuf {
        let root = f._root.path();
        let origin = root.join("origin.git");
        git_fixture(
            root,
            &[
                "clone",
                "-q",
                "--bare",
                &f.wt.display().to_string(),
                &origin.display().to_string(),
            ],
        );
        git_fixture(
            &f.wt,
            &["remote", "add", "origin", &origin.display().to_string()],
        );
        git_fixture(&f.wt, &["fetch", "-q", "origin"]);
        let other = root.join("other");
        git_fixture(
            root,
            &[
                "clone",
                "-q",
                "-b",
                "main",
                &origin.display().to_string(),
                &other.display().to_string(),
            ],
        );
        write_fixture(
            &other,
            ".conductor/pipeline.toml",
            format!("# pin\nbase = \"{pin}\"\n"),
        );
        git_fixture(&other, &["commit", "-q", "-am", "move the pin"]);
        git_fixture(&other, &["push", "-q", "origin", "main"]);
        let stale = read_pin_at_ref(&f.wt, "origin/main").unwrap();
        assert_eq!(
            stale.as_deref(),
            Some("0.25.0"),
            "the tracking ref is behind"
        );
        other
    }

    fn head_of(dir: &Path, name: &str) -> String {
        let out = check_output(git_in(dir).args(["rev-parse", name])).unwrap();
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    #[test]
    fn run_bump_reads_the_remotes_pin_when_the_tracking_ref_is_behind() {
        let f = fixture();
        install_fixture_base(&f.cache, "0.25.1", &[("scripts/c.sh", "old c\n")]);
        let other = put_tracking_ref_behind(&f, "0.25.1");
        let report = run_bump_on(&f, "0.26.0", true).unwrap();
        assert_eq!(report.from.as_deref(), Some("0.25.1"));
        assert_eq!(report.old_base_error, None);
        assert_eq!(head_of(&f.wt, "origin/main"), head_of(&other, "HEAD"));
    }

    #[test]
    fn run_bump_refuses_when_the_remote_already_pins_the_target() {
        let f = fixture();
        put_tracking_ref_behind(&f, "0.26.0");
        let err = run_bump_on(&f, "0.26.0", true).unwrap_err().to_string();
        assert!(err.contains("already pins"), "{err}");
    }

    #[test]
    fn run_bump_stops_when_origin_cannot_be_fetched() {
        let f = fixture();
        let missing = f._root.path().join("missing.git");
        git_fixture(
            &f.wt,
            &["remote", "add", "origin", &missing.display().to_string()],
        );
        let err = run_bump_on(&f, "0.26.0", true).unwrap_err().to_string();
        assert!(err.contains("could not fetch origin main"), "{err}");
    }

    #[test]
    fn run_bump_refuses_an_older_version() {
        let f = fixture();
        // The target is fetched and checked before the pin is compared.
        install_fixture_base(&f.cache, "0.24.0", &[]);
        let err = run_bump_on(&f, "0.24.0", false).unwrap_err().to_string();
        assert!(err.contains("refusing to go back"), "{err}");
    }

    #[test]
    fn run_bump_refuses_a_base_needing_a_newer_conductor_before_any_git_work() {
        let f = fixture();
        install_fixture_base_requiring(&f.cache, "0.27.0", "999.0.0", &[]);
        // An origin that can't be fetched: the refusal must come before `pin_before`.
        let missing = f._root.path().join("missing.git");
        git_fixture(
            &f.wt,
            &["remote", "add", "origin", &missing.display().to_string()],
        );
        let head_before = head_of(&f.wt, "HEAD");
        for dry_run in [true, false] {
            let err = run_bump_on(&f, "0.27.0", dry_run).unwrap_err().to_string();
            assert!(err.contains("needs conductor 999.0.0"), "{err}");
            assert!(err.contains(crate::build_info::VERSION), "{err}");
        }
        assert_eq!(head_of(&f.wt, "HEAD"), head_before);
        assert_eq!(read_pin(&f.wt).unwrap().as_deref(), Some("0.25.0"));
    }

    #[test]
    fn run_bump_dry_run_plans_without_a_worktree_or_writes() {
        let f = fixture();
        let report = run_bump_on(&f, "0.26.0", true).unwrap();
        assert!(report.dry_run);
        assert_eq!(report.worktree_path, None);
        assert_eq!(report.branch, None);
        assert_eq!(report.pr_url, None);
        assert!(report.validate.is_none() && report.smokes.is_empty());
        assert_eq!(report.plan.deleted, vec!["scripts/a.sh".to_string()]);
        assert_eq!(report.plan.kept.len(), 1);
        assert_eq!(report.plan.kept[0].file.path, "scripts/b.sh");
        assert_eq!(report.old_base_error, None);
        assert_eq!(report.plan.deleted_stale, vec!["scripts/c.sh".to_string()]);
        assert_eq!(report.github_mentions.len(), 1);
        assert_eq!(report.github_mentions[0].file, ".github/workflows/ci.yml");
        assert_eq!(report.github_mentions[0].line, 3);
        assert_eq!(
            report.github_mentions[0].text,
            "run: .conductor/scripts/c.sh"
        );
        assert!(
            f.wt.join(".conductor/scripts/a.sh").exists(),
            "nothing deleted"
        );
        assert!(f.wt.join(".conductor/scripts/c.sh").exists());
        assert_eq!(read_pin(&f.wt).unwrap().as_deref(), Some("0.25.0"));
    }

    #[test]
    fn run_bump_with_keep_stale_keeps_the_copy() {
        let f = fixture();
        let report = run_bump_with(&f, "0.26.0", true, true).unwrap();
        assert!(report.keep_stale);
        assert!(report.plan.deleted_stale.is_empty());
        let c = report
            .plan
            .kept
            .iter()
            .find(|k| k.file.path == "scripts/c.sh")
            .expect("c.sh kept");
        assert!(c.stale_copy_of_from);
        assert!(report
            .github_mentions
            .iter()
            .all(|m| m.deleted != ".conductor/scripts/c.sh"));
    }

    #[test]
    fn an_unfetchable_old_base_is_reported_not_dropped() {
        let f = fixture();
        std::fs::remove_dir_all(f.cache.join("0.25.0")).ok();
        let report = run_bump_on(&f, "0.26.0", true).unwrap();
        assert!(
            report.old_base_error.is_some(),
            "the failed fetch is in the report"
        );
        assert!(report.plan.kept.iter().all(|k| !k.stale_copy_of_from));
        assert!(report.plan.deleted_stale.is_empty());
        assert!(report
            .plan
            .kept
            .iter()
            .any(|k| k.file.path == "scripts/c.sh"));
        let mut r = report;
        r.dry_run = false;
        let body = render_pr_body(&r, None);
        assert!(body.contains("can't be identified"), "{body}");
        assert!(body.contains("are kept among the overrides"), "{body}");
    }
}
