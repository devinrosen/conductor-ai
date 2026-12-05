//! Compare a repo's `.conductor/` pipeline files with conductor-ai's own copy at a git ref.
//!
//! The reference is read from git objects (never a working tree), from a registered
//! conductor-ai checkout when it has the ref, otherwise from a cached bare clone under the
//! conductor home. See `conductor pipeline drift`.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;

use rusqlite::Connection;
use serde::{Deserialize, Serialize};

use crate::config::Config;
use crate::error::{ConductorError, Result};
use crate::git::{check_output, git_in};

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
}

impl BaseSource {
    pub fn as_str(&self) -> &'static str {
        match self {
            BaseSource::Checkout => "checkout",
            BaseSource::Cache => "cache",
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DriftReport {
    pub repo_path: String,
    pub base_ref: String,
    pub base_commit: String,
    pub base_source: BaseSource,
    pub unchanged: Vec<String>,
    pub overrides: Vec<Override>,
    pub missing: Vec<String>,
    pub repo_only: Vec<String>,
    pub drift: bool,
}

impl DriftReport {
    /// Overrides and missing files count as drift; unchanged copies and repo-only files don't.
    pub fn has_drift(&self) -> bool {
        !self.overrides.is_empty() || !self.missing.is_empty()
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
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if name == ".DS_Store" {
            continue;
        }
        let path = entry.path();
        let rel_path = format!("{rel}/{name}");
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            walk(&path, &rel_path, tree)?;
        } else if file_type.is_file() {
            tree.insert(rel_path, std::fs::read(&path)?);
        } else if file_type.is_symlink() && path.is_file() {
            // A symlinked file is read through; a symlinked directory is not followed.
            tree.insert(rel_path, std::fs::read(&path)?);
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
    let mut read_result: Result<()> = Ok(());
    for (rel, oid) in &entries {
        let mut header = String::new();
        if reader.read_line(&mut header)? == 0 {
            read_result = Err(ConductorError::InvalidInput(format!(
                "git cat-file ended early before {oid}"
            )));
            break;
        }
        let fields: Vec<&str> = header.split_whitespace().collect();
        let size = match fields.as_slice() {
            [_, "blob", size] => size.parse::<usize>().ok(),
            _ => None,
        };
        let Some(size) = size else {
            read_result = Err(ConductorError::InvalidInput(format!(
                "unexpected git cat-file header for {rel}: {}",
                header.trim()
            )));
            break;
        };
        let mut buf = vec![0u8; size];
        reader.read_exact(&mut buf)?;
        let mut nl = [0u8; 1];
        reader.read_exact(&mut nl)?;
        tree.insert(rel.clone(), buf);
    }
    let _ = writer.join();
    if read_result.is_err() {
        let _ = child.kill();
    }
    let _ = child.wait();
    read_result?;
    Ok((commit, tree))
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
    let mut report = DriftReport {
        repo_path: repo_root.display().to_string(),
        base_ref: base_ref.to_string(),
        base_commit: commit,
        base_source: source,
        unchanged,
        overrides,
        missing,
        repo_only,
        drift: false,
    };
    report.drift = report.has_drift();
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::process::Command;

    fn tree(files: &[(&str, &[u8])]) -> FileTree {
        files
            .iter()
            .map(|(p, c)| (p.to_string(), c.to_vec()))
            .collect()
    }

    /// Run git with no global config and a fixed identity.
    fn git(dir: &Path, args: &[&str]) {
        let out = Command::new("git")
            .current_dir(dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(["-c", "commit.gpgsign=false", "-c", "tag.gpgsign=false"])
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn write(root: &Path, rel: &str, content: &[u8]) {
        let p = root.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, content).unwrap();
    }

    /// A fixture "conductor-ai" repo tagged v9.9.9.
    fn fixture_base() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        git(dir.path(), &["init", "-q", "-b", "main"]);
        write(dir.path(), ".conductor/scripts/same.sh", b"echo same\n");
        write(dir.path(), ".conductor/workflows/t.wf", b"a\nb\nc\n");
        write(dir.path(), ".conductor/agents/gone.md", b"agent\n");
        write(
            dir.path(),
            ".conductor/prompts/bin.bin",
            &[0, 159, 146, 150],
        );
        write(dir.path(), ".conductor/config.toml", b"top = 1\n");
        write(dir.path(), "src/ignored.rs", b"x\n");
        git(dir.path(), &["add", "-A"]);
        git(dir.path(), &["commit", "-q", "-m", "base"]);
        git(dir.path(), &["tag", "v9.9.9"]);
        dir
    }

    fn fixture_repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), ".conductor/scripts/same.sh", b"echo same\n");
        write(dir.path(), ".conductor/workflows/t.wf", b"a\nB\nc\nd\n");
        write(dir.path(), ".conductor/prompts/bin.bin", &[0, 1, 2]);
        write(dir.path(), ".conductor/prompts/mine.md", b"mine\n");
        write(dir.path(), ".conductor/config.toml", b"top = 2\n");
        write(dir.path(), ".conductor/scripts/.DS_Store", b"junk");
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
        write(repo.path(), ".conductor/workflows/x/agents/y.md", b"y");
        write(repo.path(), ".conductor/other/skip.txt", b"s");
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
        write(same.path(), ".conductor/scripts/same.sh", b"echo same\n");
        write(same.path(), ".conductor/workflows/t.wf", b"a\nb\nc\n");
        write(same.path(), ".conductor/agents/gone.md", b"agent\n");
        write(
            same.path(),
            ".conductor/prompts/bin.bin",
            &[0, 159, 146, 150],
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
        git(other.path(), &["init", "-q", "-b", "main"]);
        let (dir, source) =
            resolve_base_source(Some(other.path()), "v9.9.9", &cache_dir, &url).unwrap();
        assert_eq!(source, BaseSource::Cache);
        assert_eq!(dir, cache_dir);

        // A tag created after the clone is fetched.
        write(base.path(), ".conductor/scripts/new.sh", b"new\n");
        git(base.path(), &["add", "-A"]);
        git(base.path(), &["commit", "-q", "-m", "more"]);
        git(base.path(), &["tag", "v9.9.10"]);
        let repo = fixture_repo();
        let report = drift(repo.path(), "v9.9.10", None, &cache_dir, &url).unwrap();
        assert_eq!(report.base_source, BaseSource::Cache);
        assert!(report.missing.contains(&"scripts/new.sh".to_string()));

        let err = drift(repo.path(), "v0.0.0-nope", None, &cache_dir, &url)
            .unwrap_err()
            .to_string();
        assert!(err.contains("v0.0.0-nope"), "{err}");
    }
}
