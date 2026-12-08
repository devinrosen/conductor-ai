//! Compare a repo's `.conductor/` pipeline files with conductor-ai's own copy at a git ref.
//!
//! The reference is read from git objects (never a working tree), from a registered
//! conductor-ai checkout when it has the ref, otherwise from a cached bare clone under the
//! conductor home. See `conductor pipeline drift`.

pub mod base;
pub mod bump;
pub mod models;
pub mod pin;
pub mod resolve;

pub use base::{
    asset_name, base_cache_root, cached_base, default_release_url, ensure_base, fetch_base,
    http_download, FetchedBase, RELEASE_URL_ENV,
};
pub use bump::{
    bump_in_worktree, run_bump, BumpDeps, BumpOptions, BumpReport, CheckResults, CheckStatus,
    ReleaseInfo, SmokeOutcome, ValidateOutcome, SMOKE_WORKFLOWS,
};
pub use models::{
    active_model_overrides, agent_model_override, effective_step_model, model_override_warnings,
    model_overrides, resolve_step_model, user_model_overrides, ModelOverride, OverrideSource,
    StepModel,
};
pub use pin::{
    compare_versions, parse_pipeline_toml, pin_path, read_model_overrides, read_pin,
    read_pin_at_ref, read_pipeline_toml, rewrite_pin, validate_version, PipelineToml,
};
pub use resolve::{
    cached_fallback_roots, lookup_repo_root, lookup_repo_root_str, repo_layer_is_worktree,
    worktree_layers, FetchPolicy, LateBase, ResolvedBase, RunPipeline,
};

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;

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
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Override {
    pub path: String,
    /// Lines added going from the reference to the repo's copy.
    pub added: usize,
    /// Lines removed going from the reference to the repo's copy.
    pub removed: usize,
    /// Non-UTF-8 content: no line counts.
    pub binary: bool,
}

impl Override {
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
        (unchanged, overrides, missing, repo_only): (
            Vec<String>,
            Vec<Override>,
            Vec<String>,
            Vec<String>,
        ),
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

/// Categorize files. Returns `(unchanged, overrides, missing, repo_only)`, each sorted.
pub fn compare(
    reference: &FileTree,
    repo: &FileTree,
) -> (Vec<String>, Vec<Override>, Vec<String>, Vec<String>) {
    let mut unchanged = Vec::new();
    let mut overrides = Vec::new();
    let mut missing = Vec::new();
    let mut repo_only = Vec::new();
    for (path, base) in reference {
        match repo.get(path) {
            None => missing.push(path.clone()),
            Some(mine) if mine == base => unchanged.push(path.clone()),
            Some(mine) => overrides.push(diff_stat(path, base, mine)),
        }
    }
    for path in repo.keys() {
        if !reference.contains_key(path) {
            repo_only.push(path.clone());
        }
    }
    (unchanged, overrides, missing, repo_only)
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
            }
        }
        _ => Override {
            path: path.to_string(),
            added: 0,
            removed: 0,
            binary: true,
        },
    }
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
/// is used and the cached clone is read.
pub fn drift_for_repo(
    conn: Option<&Connection>,
    config: &Config,
    repo_root: &Path,
    base: Option<&str>,
) -> Result<DriftReport> {
    drift_for_repo_with(conn, config, repo_root, base, &http_download)
}

/// [`drift_for_repo`] with an injectable downloader for the pinned base's release assets.
pub fn drift_for_repo_with(
    conn: Option<&Connection>,
    config: &Config,
    repo_root: &Path,
    base: Option<&str>,
    download: base::Downloader<'_>,
) -> Result<DriftReport> {
    let mut report = drift_files_for_repo(conn, config, repo_root, base, download)?;
    report.model_overrides = repo_model_overrides(conn, config, repo_root)?;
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
        Some(conn) => crate::repo::RepoManager::new(conn, config)
            .find_by_path(repo_root)?
            .map(|r| r.slug),
        None => None,
    };
    Ok(active_model_overrides(
        &repo,
        user_model_overrides(config, slug.as_deref()),
    ))
}

/// [`drift_for_repo_with`] without the model overrides.
fn drift_files_for_repo(
    conn: Option<&Connection>,
    config: &Config,
    repo_root: &Path,
    base: Option<&str>,
    download: base::Downloader<'_>,
) -> Result<DriftReport> {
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

/// Compare `repo_root`'s pipeline files with a fetched pipeline base.
pub fn drift_against_base(repo_root: &Path, fetched: &FetchedBase) -> Result<DriftReport> {
    let repo_tree = read_repo_tree(repo_root)?;
    let base_tree = read_repo_tree(&fetched.path)?;
    let (unchanged, overrides, missing, repo_only) = compare(&base_tree, &repo_tree);
    Ok(DriftReport::from_comparison(
        repo_root,
        fetched.version.clone(),
        fetched.commit.clone(),
        BaseSource::Pinned,
        Some(fetched.sha256.clone()),
        (unchanged, overrides, missing, repo_only),
    ))
}

/// Compare `repo_root`'s pipeline files with conductor-ai's at `base_ref`.
pub fn drift(
    repo_root: &Path,
    base_ref: &str,
    source_checkout: Option<&Path>,
    cache_dir: &Path,
    clone_url: &str,
) -> Result<DriftReport> {
    let repo_tree = read_repo_tree(repo_root)?;
    let (git_dir, source) = resolve_base_source(source_checkout, base_ref, cache_dir, clone_url)?;
    let (commit, ref_tree) = read_ref_tree(&git_dir, base_ref)?;
    let (unchanged, overrides, missing, repo_only) = compare(&ref_tree, &repo_tree);
    Ok(DriftReport::from_comparison(
        repo_root,
        base_ref.to_string(),
        commit,
        source,
        None,
        (unchanged, overrides, missing, repo_only),
    ))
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
        let (unchanged, overrides, missing, repo_only) = compare(&reference, &repo);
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
                    binary: false
                },
                Override {
                    path: "d".into(),
                    added: 0,
                    removed: 0,
                    binary: true
                },
            ]
        );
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
        let report = drift(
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
        let report = drift(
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
        let report = drift(repo.path(), "v9.9.10", None, &cache_dir, &url).unwrap();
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
        let report = drift_against_base(repo.path(), &fetched).unwrap();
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
            drift_for_repo_with(None, &Config::default(), repo.path(), None, &never).unwrap();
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
        let err = drift_for_repo_with(None, &config, repo.path(), None, &never)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("bogus") && err.contains("pipeline.toml"),
            "{err}"
        );
        // With --base the pin is not consulted: the git path runs (and fails on this ref).
        let url = base.path().to_string_lossy().into_owned();
        std::env::set_var(BASE_URL_ENV, &url);
        let err = drift_for_repo_with(None, &config, repo.path(), Some("v0.0.0-nope"), &never)
            .unwrap_err()
            .to_string();
        std::env::remove_var(BASE_URL_ENV);
        assert!(err.contains("v0.0.0-nope"), "{err}");
    }
}
