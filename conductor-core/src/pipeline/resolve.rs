//! One pipeline resolution per run: which pinned base a run reads its pipeline files from.
//!
//! A repo pins a base in `.conductor/pipeline.toml`. A run looks each workflow, script,
//! agent, prompt snippet and schema up in the worktree, then the repo, then the pinned
//! base's cache dir (`~/.conductor/pipeline-base/<version>/`, laid out like a repo root).
//! The run resolves the base once at start ([`RunPipeline::resolve`]), records the version
//! and the base's SHA-256 on its row, and rebuilds the same roots for child runs and
//! resumes from that record ([`RunPipeline::from_recorded`]). Nothing re-reads
//! `pipeline.toml` after the start, so editing it mid-run changes nothing for the run.
//!
//! One exception: a run that started with no base (a repo's first-pin PR) may adopt the
//! base its worktree pins later, once ([`LateBase`], #3618). It records that base on its row,
//! and from then on behaves like any run that started with one.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use runkon_flow::lookup::{FallbackRoots, PipelineLayers};

use super::base::{
    base_cache_root, cached_base, default_release_url, fetch_base, http_download, Downloader,
    FetchedBase,
};
use super::pin::read_pin;
use super::read_repo_tree;
use crate::error::{ConductorError, Result};

/// A pinned base that a run resolved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedBase {
    pub version: String,
    /// SHA-256 of the base's release tarball, from the cache's checksum marker.
    pub sha256: String,
    /// The base's root, laid out like a repo root (`<path>/.conductor/...`).
    pub path: std::path::PathBuf,
}

impl From<FetchedBase> for ResolvedBase {
    fn from(f: FetchedBase) -> Self {
        Self {
            version: f.version,
            sha256: f.sha256,
            path: f.path,
        }
    }
}

/// Whether resolving may download a base that isn't cached yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FetchPolicy {
    /// Fetch the pinned version into the cache on first use (a run start, `workflow validate`).
    FetchIfMissing,
    /// Never touch the network (listings in the TUI and web).
    CacheOnly,
}

/// The pipeline a run resolves: its pinned base, the fallback roots that follow from it and
/// the repo files that shadow base files.
#[derive(Debug, Clone, Default)]
pub struct RunPipeline {
    /// `None` when the repo pins no base.
    pub base: Option<ResolvedBase>,
    /// `[base.path]`, or empty without a base.
    pub fallback: FallbackRoots,
    /// Repo files (relative to `.conductor/`) that shadow a file of the base, whether or not
    /// their content differs. Sorted.
    pub overrides: Vec<String>,
}

/// The root a pipeline lookup searches as its "repo" layer. In a separate worktree that has
/// its own `.conductor/`, that is the worktree itself: it is the repo at the run's branch, and
/// the main checkout's copy is stale for a branch that changes or deletes a file (#3568).
/// Otherwise the registered checkout.
pub fn lookup_repo_root<'a>(working_dir: &'a Path, repo_path: &'a Path) -> &'a Path {
    if repo_layer_is_worktree(working_dir, repo_path) {
        working_dir
    } else {
        repo_path
    }
}

/// Whether [`lookup_repo_root`] picks the worktree: a separate, non-empty `working_dir` with
/// its own `.conductor/`. The one place that decides it.
pub fn repo_layer_is_worktree(working_dir: &Path, repo_path: &Path) -> bool {
    !working_dir.as_os_str().is_empty()
        && working_dir != repo_path
        && working_dir.join(".conductor").is_dir()
}

/// [`lookup_repo_root`] for callers holding `&str` paths.
pub fn lookup_repo_root_str<'a>(working_dir: &'a str, repo_path: &'a str) -> &'a str {
    if repo_layer_is_worktree(Path::new(working_dir), Path::new(repo_path)) {
        working_dir
    } else {
        repo_path
    }
}

/// The layers a lookup in `working_dir` searches: the worktree, its repo layer chosen by
/// [`lookup_repo_root`], then `fallback`. Every lookup builds its layers here, so none can
/// forget the rule.
pub fn worktree_layers<'a>(
    working_dir: &'a Path,
    repo_path: &'a Path,
    fallback: &'a FallbackRoots,
) -> PipelineLayers<'a> {
    PipelineLayers::new(
        working_dir,
        lookup_repo_root(working_dir, repo_path),
        fallback,
    )
}

impl RunPipeline {
    /// No pin: nothing resolves from a base, the run behaves as before.
    pub fn none() -> Self {
        Self::default()
    }

    /// The version a run in `working_dir` pins: the worktree's `pipeline.toml`, else the
    /// repo's. An invalid file is an error, never a silent fallback.
    pub fn pinned_version(working_dir: &Path, repo_path: &Path) -> Result<Option<String>> {
        // An empty path means "none" here, not the current directory.
        if !working_dir.as_os_str().is_empty() {
            if let Some(v) = read_pin(working_dir)? {
                return Ok(Some(v));
            }
        }
        if repo_path != working_dir
            && !repo_path.as_os_str().is_empty()
            && !repo_layer_is_worktree(working_dir, repo_path)
        {
            return read_pin(repo_path);
        }
        Ok(None)
    }

    /// Resolve the pin at a run's start (the real cache, release URL and downloader).
    pub fn resolve(working_dir: &Path, repo_path: &Path, policy: FetchPolicy) -> Result<Self> {
        Self::resolve_in(
            working_dir,
            repo_path,
            policy,
            &base_cache_root(),
            &default_release_url(),
            &http_download,
        )
    }

    /// [`resolve`](Self::resolve) with an explicit cache root, release URL and downloader.
    pub fn resolve_in(
        working_dir: &Path,
        repo_path: &Path,
        policy: FetchPolicy,
        cache_root: &Path,
        release_url: &str,
        download: Downloader<'_>,
    ) -> Result<Self> {
        match Self::pinned_version(working_dir, repo_path)? {
            Some(version) => {
                let base = locate(&version, policy, cache_root, release_url, download)?;
                Self::build(base, working_dir, repo_path)
            }
            None => Ok(Self::none()),
        }
    }

    /// Rebuild the pipeline a run recorded, for a child run or a resume. `version = None` (a
    /// run from before layered resolution, or a repo without a pin) gives no base.
    ///
    /// Uses the cached base, fetches that exact version again when the cache was deleted
    /// (with [`FetchPolicy::FetchIfMissing`]), and refuses a base whose checksum differs from
    /// the recorded one.
    pub fn from_recorded(
        version: Option<&str>,
        sha256: Option<&str>,
        working_dir: &Path,
        repo_path: &Path,
        policy: FetchPolicy,
    ) -> Result<Self> {
        Self::from_recorded_in(
            version,
            sha256,
            working_dir,
            repo_path,
            policy,
            &base_cache_root(),
            &default_release_url(),
            &http_download,
        )
    }

    /// [`from_recorded`](Self::from_recorded) for a run's recorded row (see
    /// `get_workflow_run_pipeline`), `None` for a run that recorded no base. The one place
    /// that maps a row to the version and checksum the rebuild checks, shared by resumes and
    /// child runs. Read the row under a short database lock and call this after releasing it:
    /// a deleted cache downloads the base.
    pub fn from_recorded_row(
        recorded: Option<&crate::workflow::RecordedPipeline>,
        working_dir: &Path,
        repo_path: &Path,
        policy: FetchPolicy,
    ) -> Result<Self> {
        Self::from_recorded(
            recorded.map(|r| r.base_version.as_str()),
            recorded.map(|r| r.base_sha256.as_str()),
            working_dir,
            repo_path,
            policy,
        )
    }

    /// [`from_recorded`](Self::from_recorded) with an explicit cache root, release URL and
    /// downloader.
    #[allow(clippy::too_many_arguments)]
    pub fn from_recorded_in(
        version: Option<&str>,
        sha256: Option<&str>,
        working_dir: &Path,
        repo_path: &Path,
        policy: FetchPolicy,
        cache_root: &Path,
        release_url: &str,
        download: Downloader<'_>,
    ) -> Result<Self> {
        let Some(version) = version else {
            return Ok(Self::none());
        };
        let base = locate(version, policy, cache_root, release_url, download)?;
        if let Some(recorded) = sha256 {
            if recorded != base.sha256 {
                return Err(ConductorError::Workflow(format!(
                    "pipeline base {version} changed since this run started: it recorded \
                     SHA-256 {recorded}, the cached base has {}. Run `conductor pipeline fetch \
                     {version}` after removing the cached copy, or start a new run",
                    base.sha256
                )));
            }
        }
        Self::build(base, working_dir, repo_path)
    }

    fn build(base: FetchedBase, working_dir: &Path, repo_path: &Path) -> Result<Self> {
        let base: ResolvedBase = base.into();
        let fallback = FallbackRoots::new([base.path.clone()])
            .map_err(|e| ConductorError::Workflow(format!("pipeline base unusable: {e}")))?;
        let overrides = overrides_of(&base.path, working_dir, repo_path)?;
        Ok(Self {
            base: Some(base),
            fallback,
            overrides,
        })
    }

    /// The layers a run searches, for the given worktree and repo.
    pub fn layers<'a>(&'a self, working_dir: &'a Path, repo_path: &'a Path) -> PipelineLayers<'a> {
        worktree_layers(working_dir, repo_path, &self.fallback)
    }

    /// The base version, for recording.
    pub fn base_version(&self) -> Option<&str> {
        self.base.as_ref().map(|b| b.version.as_str())
    }

    /// The base checksum, for recording.
    pub fn base_sha256(&self) -> Option<&str> {
        self.base.as_ref().map(|b| b.sha256.as_str())
    }
}

/// The state of a run that started without a base and may adopt one (#3618).
///
/// On a repo's first-pin PR the run starts with no pin, then its implement step adds
/// `pipeline.toml` and deletes repo overrides the base now provides. The first lookup after
/// the pin appears ([`adopt_if_pinned`](Self::adopt_if_pinned)) resolves it (fetching if
/// needed), records it on the run's row, and serves its roots from then on. The base layer is
/// searched last, so adopting it only turns a miss into a hit. A run that started with a base
/// never has a `LateBase`, so it never re-reads the pin.
/// Why each run's late adoption failed, by run id, for the lookup-miss errors of the run's
/// children. The engine's `RunContext` is a trait object with no hook to carry it, so it is
/// kept here until the run adopts successfully (#3618).
static ADOPTION_ERRORS: Mutex<Option<HashMap<String, String>>> = Mutex::new(None);

fn set_adoption_error(run_id: &str, error: Option<String>) {
    let mut guard = ADOPTION_ERRORS.lock().unwrap_or_else(|e| e.into_inner());
    let map = guard.get_or_insert_with(HashMap::new);
    match error {
        Some(e) => {
            map.insert(run_id.to_string(), e);
        }
        None => {
            map.remove(run_id);
        }
    }
}

/// The reason a run's pipeline pin, added after it started, could not be adopted, if it
/// failed. Append it to a lookup-miss error so the miss names its cause (#3618).
pub fn late_base_error(run_id: &str) -> Option<String> {
    let guard = ADOPTION_ERRORS.lock().unwrap_or_else(|e| e.into_inner());
    guard.as_ref().and_then(|m| m.get(run_id).cloned())
}

pub struct LateBase {
    working_dir: PathBuf,
    repo_path: PathBuf,
    db_path: PathBuf,
    run_id: String,
    adopted: OnceLock<FallbackRoots>,
    /// Serialises adoption; holds the last pinned version that failed to resolve, so a broken
    /// pin or failed download warns once per version, not on every lookup.
    failed: Mutex<Option<String>>,
}

impl LateBase {
    pub fn new(
        working_dir: impl Into<PathBuf>,
        repo_path: impl Into<PathBuf>,
        db_path: impl Into<PathBuf>,
        run_id: impl Into<String>,
    ) -> Self {
        Self {
            working_dir: working_dir.into(),
            repo_path: repo_path.into(),
            db_path: db_path.into(),
            run_id: run_id.into(),
            adopted: OnceLock::new(),
            failed: Mutex::new(None),
        }
    }

    /// The adopted roots, without any I/O.
    pub fn roots(&self) -> Option<&FallbackRoots> {
        self.adopted.get()
    }

    /// The adopted roots, adopting the worktree's pin first if one has appeared. `None` while
    /// nothing is pinned or the pin can't be resolved or recorded.
    pub fn adopt_if_pinned(&self) -> Option<&FallbackRoots> {
        if let Some(r) = self.adopted.get() {
            return Some(r);
        }
        let mut failed = self.failed.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(r) = self.adopted.get() {
            return Some(r);
        }
        let version = match RunPipeline::pinned_version(&self.working_dir, &self.repo_path) {
            Ok(Some(v)) => v,
            Ok(None) => return None,
            Err(e) => {
                let key = format!("invalid: {e}");
                if failed.as_deref() != Some(key.as_str()) {
                    tracing::warn!(run_id = %self.run_id, "ignoring the pipeline pin: {e}");
                    set_adoption_error(
                        &self.run_id,
                        Some(format!(
                            "the pipeline pin added after the run started is invalid: {e}"
                        )),
                    );
                    *failed = Some(key);
                }
                return None;
            }
        };
        if failed.as_deref() == Some(version.as_str()) {
            return None;
        }
        match self.resolve_and_record() {
            Ok(pipeline) => {
                tracing::info!(
                    run_id = %self.run_id,
                    "adopted pipeline base {version} that the worktree pinned after the run started"
                );
                set_adoption_error(&self.run_id, None);
                Some(self.adopted.get_or_init(|| pipeline.fallback))
            }
            Err(e) => {
                tracing::warn!(
                    run_id = %self.run_id,
                    "could not adopt pipeline base {version} pinned after the run started: {e}"
                );
                set_adoption_error(
                    &self.run_id,
                    Some(format!(
                        "pipeline base {version}, pinned after the run started, could not be adopted: {e}"
                    )),
                );
                *failed = Some(version);
                None
            }
        }
    }

    fn resolve_and_record(&self) -> Result<RunPipeline> {
        let resolved = RunPipeline::resolve(
            &self.working_dir,
            &self.repo_path,
            FetchPolicy::FetchIfMissing,
        )?;
        // A fresh connection, never the run's shared one (which a caller may hold).
        let conn = crate::db::open_database(&self.db_path)?;
        if crate::workflow::record_late_workflow_run_pipeline(&conn, &self.run_id, &resolved)? {
            return Ok(resolved);
        }
        // The row already has a base (a concurrent adopter, or a resume): it is the source
        // of truth, so adopt what it recorded.
        let recorded = crate::workflow::get_workflow_run_pipeline(&conn, &self.run_id)?;
        drop(conn);
        RunPipeline::from_recorded_row(
            recorded.as_ref(),
            &self.working_dir,
            &self.repo_path,
            FetchPolicy::FetchIfMissing,
        )
    }
}

/// The fallback roots for `working_dir`/`repo_path` from the cache alone, never the network.
///
/// For callers that only read definitions (listings, loaders, validation after the cache was
/// filled). A missing or malformed pin, or a pinned version that isn't cached, gives no roots
/// and a warning, so a listing never fails because of the base.
pub fn cached_fallback_roots(working_dir: &Path, repo_path: &Path) -> FallbackRoots {
    let version = match RunPipeline::pinned_version(working_dir, repo_path) {
        Ok(Some(v)) => v,
        Ok(None) => return FallbackRoots::default(),
        Err(e) => {
            tracing::warn!("ignoring the pipeline pin: {e}");
            return FallbackRoots::default();
        }
    };
    match cached_base(&base_cache_root(), &version) {
        Some(base) => FallbackRoots::new([base.path]).unwrap_or_else(|e| {
            tracing::warn!("pipeline base {version} unusable: {e}");
            FallbackRoots::default()
        }),
        None => {
            tracing::warn!(
                "pipeline base {version} is pinned but not cached; run `conductor pipeline \
                 fetch {version}`. Its files are not listed"
            );
            FallbackRoots::default()
        }
    }
}

fn locate(
    version: &str,
    policy: FetchPolicy,
    cache_root: &Path,
    release_url: &str,
    download: Downloader<'_>,
) -> Result<FetchedBase> {
    match policy {
        FetchPolicy::FetchIfMissing => fetch_base(cache_root, version, release_url, false, download),
        FetchPolicy::CacheOnly => cached_base(cache_root, version).ok_or_else(|| {
            ConductorError::InvalidInput(format!(
                "pipeline base {version} is pinned but not cached; run `conductor pipeline fetch {version}`"
            ))
        }),
    }
}

/// Pipeline paths present both in the base and in the worktree or repo.
fn overrides_of(base_path: &Path, working_dir: &Path, repo_path: &Path) -> Result<Vec<String>> {
    let base_files = keys_of(base_path)?;
    let mut mine = keys_of(working_dir)?;
    if !repo_layer_is_worktree(working_dir, repo_path) {
        mine.extend(keys_of(repo_path)?);
    }
    Ok(mine.intersection(&base_files).cloned().collect())
}

/// The pipeline file paths under `<root>/.conductor`; empty when the root has none.
fn keys_of(root: &Path) -> Result<BTreeSet<String>> {
    if root.as_os_str().is_empty() || !root.join(".conductor").is_dir() {
        return Ok(BTreeSet::new());
    }
    Ok(read_repo_tree(root)?.into_keys().collect())
}

/// Install a fixture base into a cache root, laid out as a fetched one, so tests never need
/// the network. `files` are `(path relative to .conductor/, content)`; files under `scripts/`
/// are executable. Returns the SHA-256 recorded in the cache's marker.
#[cfg(any(test, feature = "test-helpers"))]
pub fn install_fixture_base(cache_root: &Path, version: &str, files: &[(&str, &str)]) -> String {
    let dir = cache_root.join(version);
    let write = |rel: &str, content: &str| {
        let path = dir.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    };
    write(
        ".conductor/pipeline-base.toml",
        &format!("version = \"{version}\"\ncommit = \"fixture\"\n"),
    );
    let mut material = version.to_string();
    for (rel, content) in files {
        write(&format!(".conductor/{rel}"), content);
        #[cfg(unix)]
        if rel.starts_with("scripts/") {
            use std::os::unix::fs::PermissionsExt;
            let path = dir.join(".conductor").join(rel);
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        material.push_str(rel);
        material.push_str(content);
    }
    let sha = super::base::sha256_hex(material.as_bytes());
    write(".sha256", &format!("{sha}\n"));
    sha
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    fn no_download(_: &str) -> Result<Vec<u8>> {
        Err(ConductorError::InvalidInput("network used".into()))
    }

    /// A worktree with a pin and some files of its own.
    fn repo(pin: Option<&str>, files: &[(&str, &str)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".conductor")).unwrap();
        if let Some(v) = pin {
            std::fs::write(
                dir.path().join(".conductor/pipeline.toml"),
                format!("base = \"{v}\"\n"),
            )
            .unwrap();
        }
        for (rel, content) in files {
            let p = dir.path().join(".conductor").join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, content).unwrap();
        }
        dir
    }

    #[test]
    fn lookup_repo_root_prefers_a_worktree_with_its_own_pipeline() {
        let wt = repo(None, &[("workflows/a.wf", "x")]);
        let wt_bare = tempfile::tempdir().unwrap();
        let checkout = tempfile::tempdir().unwrap();
        assert_eq!(lookup_repo_root(wt.path(), checkout.path()), wt.path());
        assert_eq!(
            lookup_repo_root(wt_bare.path(), checkout.path()),
            checkout.path()
        );
        assert_eq!(
            lookup_repo_root(Path::new(""), checkout.path()),
            checkout.path()
        );
        assert_eq!(lookup_repo_root(wt.path(), wt.path()), wt.path());
        let (w, c) = (
            wt.path().to_str().unwrap(),
            checkout.path().to_str().unwrap(),
        );
        assert_eq!(lookup_repo_root_str(w, c), w);
        assert_eq!(lookup_repo_root_str("", c), c);
    }

    #[test]
    fn no_pin_gives_no_roots() {
        let wt = repo(None, &[]);
        let cache = tempfile::tempdir().unwrap();
        let rp = RunPipeline::resolve_in(
            wt.path(),
            wt.path(),
            FetchPolicy::FetchIfMissing,
            cache.path(),
            "http://unused",
            &no_download,
        )
        .unwrap();
        assert!(rp.base.is_none());
        assert!(rp.fallback.is_empty());
        assert!(rp.overrides.is_empty());
    }

    #[test]
    fn pin_with_cached_base_gives_one_root_and_the_override_set() {
        let cache = tempfile::tempdir().unwrap();
        let sha = install_fixture_base(
            cache.path(),
            "9.9.9",
            &[("workflows/a.wf", "a"), ("scripts/b.sh", "b")],
        );
        let wt = repo(
            Some("9.9.9"),
            &[("scripts/b.sh", "mine"), ("agents/c.md", "c")],
        );
        let rp = RunPipeline::resolve_in(
            wt.path(),
            wt.path(),
            FetchPolicy::FetchIfMissing,
            cache.path(),
            "http://unused",
            &no_download,
        )
        .unwrap();
        let base = rp.base.as_ref().unwrap();
        assert_eq!(base.version, "9.9.9");
        assert_eq!(base.sha256, sha);
        assert_eq!(rp.fallback.len(), 1);
        assert_eq!(rp.overrides, vec!["scripts/b.sh".to_string()]);
    }

    #[test]
    fn cache_only_with_an_uncached_pin_names_the_fetch_command() {
        let cache = tempfile::tempdir().unwrap();
        let wt = repo(Some("9.9.9"), &[]);
        let err = RunPipeline::resolve_in(
            wt.path(),
            wt.path(),
            FetchPolicy::CacheOnly,
            cache.path(),
            "http://unused",
            &no_download,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("conductor pipeline fetch 9.9.9"), "{err}");
    }

    #[test]
    fn pin_falls_back_to_the_repo_when_the_worktree_has_none() {
        let cache = tempfile::tempdir().unwrap();
        install_fixture_base(cache.path(), "9.9.9", &[("workflows/a.wf", "a")]);
        let wt = tempfile::tempdir().unwrap();
        let repo = repo(Some("9.9.9"), &[]);
        let rp = RunPipeline::resolve_in(
            wt.path(),
            repo.path(),
            FetchPolicy::CacheOnly,
            cache.path(),
            "http://unused",
            &no_download,
        )
        .unwrap();
        assert_eq!(rp.base_version(), Some("9.9.9"));
    }

    #[test]
    fn from_recorded_refuses_a_checksum_mismatch() {
        let cache = tempfile::tempdir().unwrap();
        install_fixture_base(cache.path(), "9.9.9", &[("workflows/a.wf", "a")]);
        let wt = repo(None, &[]);
        let err = RunPipeline::from_recorded_in(
            Some("9.9.9"),
            Some(&"0".repeat(64)),
            wt.path(),
            wt.path(),
            FetchPolicy::CacheOnly,
            cache.path(),
            "http://unused",
            &no_download,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("changed since this run started"), "{err}");
    }

    #[test]
    fn from_recorded_without_a_version_gives_no_base() {
        let cache = tempfile::tempdir().unwrap();
        let wt = repo(Some("9.9.9"), &[]);
        let rp = RunPipeline::from_recorded_in(
            None,
            None,
            wt.path(),
            wt.path(),
            FetchPolicy::FetchIfMissing,
            cache.path(),
            "http://unused",
            &no_download,
        )
        .unwrap();
        assert!(rp.base.is_none());
    }

    #[test]
    fn from_recorded_fetches_a_deleted_cache_again() {
        let cache = tempfile::tempdir().unwrap();
        let tar = super::super::base::tests::good_tarball("9.9.9");
        let sum = super::super::base::sha256_hex(&tar);
        let calls = Cell::new(0);
        let serve = super::super::base::tests::serve(&tar, sum.clone(), &calls);
        let wt = repo(None, &[]);
        let rp = RunPipeline::from_recorded_in(
            Some("9.9.9"),
            Some(&sum),
            wt.path(),
            wt.path(),
            FetchPolicy::FetchIfMissing,
            cache.path(),
            "http://example.test",
            &serve,
        )
        .unwrap();
        assert_eq!(rp.base_sha256(), Some(sum.as_str()));
        assert_eq!(calls.get(), 2, "tarball and checksum downloaded once");
    }

    #[test]
    fn drift_against_the_pinned_base_counts_overrides_but_not_base_files_the_repo_lacks() {
        let cache = tempfile::tempdir().unwrap();
        install_fixture_base(
            cache.path(),
            "9.9.9",
            &[("workflows/a.wf", "a\n"), ("scripts/b.sh", "b\n")],
        );
        let fetched = cached_base(cache.path(), "9.9.9").unwrap();

        // Only pipeline.toml: everything resolves from the base, nothing drifts.
        let bare = repo(Some("9.9.9"), &[]);
        let report = super::super::drift_against_base(bare.path(), &fetched).unwrap();
        assert!(!report.drift, "{report:?}");
        assert_eq!(report.missing, ["scripts/b.sh", "workflows/a.wf"]);

        // A repo file that differs from the base's is an override, and drift.
        let mine = repo(Some("9.9.9"), &[("scripts/b.sh", "mine\n")]);
        let report = super::super::drift_against_base(mine.path(), &fetched).unwrap();
        assert!(report.drift, "{report:?}");
        assert_eq!(report.overrides.len(), 1);
        assert_eq!(report.overrides[0].path, "scripts/b.sh");
        assert_eq!(report.missing, ["workflows/a.wf"]);
    }
}

#[cfg(test)]
mod worktree_layer_tests {
    use super::*;

    fn tree(pin: Option<&str>, files: &[(&str, &str)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".conductor")).unwrap();
        if let Some(v) = pin {
            std::fs::write(
                dir.path().join(".conductor/pipeline.toml"),
                format!("base = \"{v}\"\n"),
            )
            .unwrap();
        }
        for (rel, content) in files {
            let p = dir.path().join(".conductor").join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, content).unwrap();
        }
        dir
    }

    #[test]
    fn a_worktree_with_its_own_conductor_dir_ignores_the_checkouts_pin() {
        let checkout = tree(Some("1.2.3"), &[]);
        let wt = tree(None, &[("workflows/a.wf", "x")]);
        assert_eq!(
            RunPipeline::pinned_version(wt.path(), checkout.path()).unwrap(),
            None
        );
    }

    #[test]
    fn a_worktree_without_a_conductor_dir_still_reads_the_checkouts_pin() {
        let checkout = tree(Some("1.2.3"), &[]);
        let wt = tempfile::tempdir().unwrap();
        assert_eq!(
            RunPipeline::pinned_version(wt.path(), checkout.path()).unwrap(),
            Some("1.2.3".to_string())
        );
    }

    #[test]
    fn overrides_leave_out_files_only_the_checkout_has() {
        let cache = tempfile::tempdir().unwrap();
        install_fixture_base(
            cache.path(),
            "9.9.9",
            &[("scripts/a.sh", "a"), ("scripts/b.sh", "b")],
        );
        let base = cache.path().join("9.9.9");
        let checkout = tree(
            None,
            &[("scripts/a.sh", "stale"), ("scripts/b.sh", "stale")],
        );
        let wt = tree(None, &[("scripts/b.sh", "mine")]);
        assert_eq!(
            overrides_of(&base, wt.path(), checkout.path()).unwrap(),
            vec!["scripts/b.sh".to_string()]
        );
        // Without a `.conductor/` of its own, the checkout's files count.
        let bare = tempfile::tempdir().unwrap();
        assert_eq!(
            overrides_of(&base, bare.path(), checkout.path()).unwrap(),
            vec!["scripts/a.sh".to_string(), "scripts/b.sh".to_string()]
        );
    }
}
