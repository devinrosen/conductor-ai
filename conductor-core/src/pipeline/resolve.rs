//! One pipeline resolution per run: which pinned base a run reads its pipeline files from.
//!
//! A repo pins a base in `.conductor/pipeline.toml`. A run looks each workflow, script,
//! agent, prompt snippet and schema up in the worktree, then the repo, then the pinned
//! base's cache dir (`~/.conductor/pipeline-base/<version>/`, laid out like a repo root).
//! The run resolves the base once at start ([`RunPipeline::resolve`]), records the version
//! and the base's SHA-256 on its row, and rebuilds the same roots for child runs and
//! resumes from that record ([`RunPipeline::from_recorded`]).
//!
//! A run follows its own worktree's pin forward ([`PinFollower`]): a run that started with
//! no base (a repo's first-pin PR) adopts the base its worktree pins later (#3618), and a run
//! with a base moves to a newer one its worktree pins (a pin-bump PR, #3663). It records the
//! new base on its row, so child runs and resumes rebuild from it. An older pin, or a pin
//! change in the registered checkout, changes nothing for a run that has a base.
//!
//! [`BASE_DIR_ENV`] (`CONDUCTOR_PIPELINE_BASE_DIR`) replaces the pinned base with an unpacked,
//! unreleased one, whatever version the repo pins (#3594). A repo without a pin is unaffected.
//! Its checksum is a hash of the unpacked tree, so a resume needs the same, unchanged directory.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use runkon_flow::dsl::ScriptExtensions;
use runkon_flow::lookup::{FallbackRoots, PipelineLayers};

use super::base::{
    base_cache_root, base_dir_override, cached_base, check_local_base, check_min_conductor,
    default_release_url, fetch_base, http_download, local_base, Downloader, FetchedBase,
    BASE_DIR_ENV,
};
use super::pin::{compare_versions, read_pin};
use super::script_extensions::script_extensions;
use super::{read_repo_tree, script_override_candidates};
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
    /// The script endings the run finds scripts by: the default list plus the repo's `[scripts]
    /// extensions` (#4162), read when the run, child run or resume starts. Set with or without
    /// a base; not recorded on the run.
    pub script_extensions: ScriptExtensions,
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
/// its own `.conductor/`. The one place that decides it; [`lookup_paths`] applies it together
/// with the empty-path rule.
pub fn repo_layer_is_worktree(working_dir: &Path, repo_path: &Path) -> bool {
    !working_dir.as_os_str().is_empty()
        && working_dir != repo_path
        && working_dir.join(".conductor").is_dir()
}

/// The setting a `pipeline.toml` read yields for `working_dir`, layered: the worktree's file
/// when it exists (it shadows the repo's file as a whole, so `read` returning `Some` stops the
/// search even when the setting itself is absent), else the repo's, unless the worktree is the
/// repo layer. `None` when no file applies. An empty path means "none", not the current
/// directory. `read` reads one root's `pipeline.toml`: `Ok(None)` when it has no file.
pub fn layered_pipeline_setting<T>(
    working_dir: &Path,
    repo_path: &Path,
    read: impl Fn(&Path) -> Result<Option<T>>,
) -> Result<Option<T>> {
    if !working_dir.as_os_str().is_empty() {
        if let Some(found) = read(working_dir)? {
            return Ok(Some(found));
        }
    }
    if repo_path != working_dir
        && !repo_path.as_os_str().is_empty()
        && !repo_layer_is_worktree(working_dir, repo_path)
    {
        return read(repo_path);
    }
    Ok(None)
}

/// The `(worktree, repo layer)` roots a lookup in `working_dir` searches. The one place that
/// picks both: an empty path stands for the other one, never the current directory, and the
/// repo layer is the one [`lookup_repo_root`] chooses.
pub fn lookup_paths<'a>(working_dir: &'a Path, repo_path: &'a Path) -> (&'a Path, &'a Path) {
    if working_dir.as_os_str().is_empty() {
        (repo_path, repo_path)
    } else if repo_path.as_os_str().is_empty() {
        (working_dir, working_dir)
    } else {
        (working_dir, lookup_repo_root(working_dir, repo_path))
    }
}

/// The layers a lookup in `working_dir` searches: the worktree and repo layer chosen by
/// [`lookup_paths`], then `fallback`. Every lookup builds its layers here, so none can
/// forget the rule.
pub fn worktree_layers<'a>(
    working_dir: &'a Path,
    repo_path: &'a Path,
    fallback: &'a FallbackRoots,
) -> PipelineLayers<'a> {
    let (wd, repo) = lookup_paths(working_dir, repo_path);
    PipelineLayers::new(wd, repo, fallback)
}

/// The local (non-fallback) roots a directory scan in `working_dir` searches, highest
/// priority first: the worktree, then the repo layer unless it is the same directory. Empty
/// when both paths are empty, never the current directory.
pub fn local_roots(working_dir: &Path, repo_path: &Path) -> Vec<PathBuf> {
    worktree_layers(working_dir, repo_path, FallbackRoots::empty())
        .roots()
        .into_iter()
        .map(|(root, _)| root)
        .filter(|root| !root.as_os_str().is_empty())
        .collect()
}

impl RunPipeline {
    /// No pin: nothing resolves from a base, the run behaves as before.
    pub fn none() -> Self {
        Self::default()
    }

    /// The pipeline of a run whose repo pins no base: the repo's script endings still apply.
    fn without_base(working_dir: &Path, repo_path: &Path) -> Result<Self> {
        Ok(Self {
            script_extensions: script_extensions(working_dir, repo_path)?,
            ..Self::none()
        })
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
            Some(version) => Self::resolve_version_in(
                &version,
                working_dir,
                repo_path,
                policy,
                cache_root,
                release_url,
                download,
            ),
            None => Self::without_base(working_dir, repo_path),
        }
    }

    /// Resolve an exact base `version` for `working_dir` (the real cache, release URL and
    /// downloader), whatever the pin says. A [`PinFollower`] uses it for the pin it read.
    pub fn resolve_version(
        version: &str,
        working_dir: &Path,
        repo_path: &Path,
        policy: FetchPolicy,
    ) -> Result<Self> {
        Self::resolve_version_in(
            version,
            working_dir,
            repo_path,
            policy,
            &base_cache_root(),
            &default_release_url(),
            &http_download,
        )
    }

    /// [`resolve_version`](Self::resolve_version) with an explicit cache root, release URL
    /// and downloader.
    pub fn resolve_version_in(
        version: &str,
        working_dir: &Path,
        repo_path: &Path,
        policy: FetchPolicy,
        cache_root: &Path,
        release_url: &str,
        download: Downloader<'_>,
    ) -> Result<Self> {
        let base = locate(version, policy, cache_root, release_url, download)?;
        Self::build(base, working_dir, repo_path)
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
        Self::from_recorded_with(
            base_dir_override().as_deref(),
            version,
            sha256,
            working_dir,
            repo_path,
            policy,
            cache_root,
            release_url,
            download,
        )
    }

    /// [`from_recorded_in`](Self::from_recorded_in) with the unreleased base directory passed
    /// in rather than read from [`BASE_DIR_ENV`].
    #[allow(clippy::too_many_arguments)]
    fn from_recorded_with(
        override_dir: Option<&Path>,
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
            return Self::without_base(working_dir, repo_path);
        };
        let base = locate_with(
            override_dir,
            version,
            policy,
            cache_root,
            release_url,
            download,
        )?;
        if let Some(recorded) = sha256 {
            if recorded != base.sha256 {
                let message = match override_dir {
                    Some(dir) => format!(
                        "pipeline base {version} changed since this run started: it recorded \
                         SHA-256 {recorded}, the unreleased base at {} ({BASE_DIR_ENV}) has {}. \
                         Point {BASE_DIR_ENV} at the same, unchanged directory the run started \
                         with, or start a new run",
                        dir.display(),
                        base.sha256
                    ),
                    None => format!(
                        "pipeline base {version} changed since this run started: it recorded \
                         SHA-256 {recorded}, the cached base has {}. Run `conductor pipeline \
                         fetch {version}` after removing the cached copy, or start a new run. A \
                         run started against an unreleased base needs {BASE_DIR_ENV} set to the \
                         same, unchanged directory",
                        base.sha256
                    ),
                };
                return Err(ConductorError::Workflow(message));
            }
        }
        Self::build(base, working_dir, repo_path)
    }

    /// Every run-path constructor ends here, so a base that needs a newer conductor is
    /// refused at run start, for a child run, on resume and when following a new pin, before
    /// any step runs (#3704).
    fn build(base: FetchedBase, working_dir: &Path, repo_path: &Path) -> Result<Self> {
        check_min_conductor(&base)?;
        let base: ResolvedBase = base.into();
        let fallback = FallbackRoots::new([base.path.clone()])
            .map_err(|e| ConductorError::Workflow(format!("pipeline base unusable: {e}")))?;
        let script_extensions = script_extensions(working_dir, repo_path)?;
        let overrides = overrides_of(&base.path, working_dir, repo_path, &script_extensions)?;
        Ok(Self {
            base: Some(base),
            fallback,
            overrides,
            script_extensions,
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

/// One base a [`PinFollower`] moved to, linked to the next one it moved to after it.
///
/// The chain is append-only and lives as long as the follower, so a reference to an earlier
/// node's roots (handed out by [`RunContext::fallback_roots`], which returns a reference)
/// stays valid after a later switch.
///
/// [`RunContext::fallback_roots`]: runkon_flow::traits::run_context::RunContext::fallback_roots
struct Adopted {
    version: String,
    roots: FallbackRoots,
    next: OnceLock<Box<Adopted>>,
}

/// A run's handle on its worktree's pin, so the run can move to a base pinned after it
/// started (#3618, #3663).
///
/// - **First pin** (#3618): on a repo's first-pin PR the run starts with no pin, then its
///   implement step adds `pipeline.toml` and deletes repo overrides the base now provides.
///   The first lookup after the pin appears resolves it (worktree pin, else the repo's, as at
///   a start), records it on the run's row, and serves its roots from then on.
/// - **Newer pin** (#3663): a run that has a base re-reads its worktree's own
///   `pipeline.toml` (never the registered checkout's, so a pull on main or another branch's
///   pin never moves it). When that pin names a version newer than the run's current base,
///   the run fetches it if needed, records it on its row and logs
///   `pipeline base X → Y (pinned by this branch)`. A pin that is the same, older, removed or
///   invalid leaves the run on its current base; an older one is logged once.
///
/// Each lookup asks [`follow_pin`](Self::follow_pin), so the switch takes effect at the next
/// lookup after the pin changes. A parallel step rewriting the pin can make two lookups of one
/// step straddle the switch.
pub struct PinFollower {
    working_dir: PathBuf,
    repo_path: PathBuf,
    db_path: PathBuf,
    run_id: String,
    /// The base the run started (or resumed) with; `None` for a run without one.
    start_version: Option<String>,
    /// The bases moved to since, oldest first; the tail is the current one.
    head: OnceLock<Box<Adopted>>,
    /// Serialises switches; holds the last pinned version that failed to resolve, so a broken
    /// pin or failed download warns once per version, not on every lookup.
    failed: Mutex<Option<String>>,
    /// The last older pin logged as ignored, so it is logged once per version.
    ignored: Mutex<Option<String>>,
    /// Why the last switch failed; cleared when one succeeds, or for a run without a base,
    /// when the pin is gone. Appended to lookup-miss errors through
    /// [`annotate_miss`](Self::annotate_miss).
    last_error: Mutex<Option<String>>,
}

impl PinFollower {
    pub fn new(
        working_dir: impl Into<PathBuf>,
        repo_path: impl Into<PathBuf>,
        db_path: impl Into<PathBuf>,
        run_id: impl Into<String>,
        start_version: Option<String>,
    ) -> Self {
        Self {
            working_dir: working_dir.into(),
            repo_path: repo_path.into(),
            db_path: db_path.into(),
            run_id: run_id.into(),
            start_version,
            head: OnceLock::new(),
            failed: Mutex::new(None),
            ignored: Mutex::new(None),
            last_error: Mutex::new(None),
        }
    }

    fn set_error(&self, error: Option<String>) {
        *self.last_error.lock().unwrap_or_else(|e| e.into_inner()) = error;
    }

    /// Why the base pinned after the run started could not be adopted, if it failed.
    pub fn last_error(&self) -> Option<String> {
        self.last_error
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// `message` with the adoption failure appended, for a lookup miss the failed adoption
    /// caused. `message` unchanged when there is none.
    pub fn annotate_miss(&self, message: impl std::fmt::Display) -> String {
        match self.last_error() {
            Some(cause) => format!("{message} ({cause})"),
            None => message.to_string(),
        }
    }

    fn tail(&self) -> Option<&Adopted> {
        let mut node: &Adopted = &**self.head.get()?;
        while let Some(next) = node.next.get() {
            node = &**next;
        }
        Some(node)
    }

    /// The base version the run uses now: the last one it moved to, else its start base.
    pub fn current_version(&self) -> Option<&str> {
        match self.tail() {
            Some(t) => Some(t.version.as_str()),
            None => self.start_version.as_deref(),
        }
    }

    /// The roots of the base moved to last, without any I/O. `None` while the run still
    /// uses the base it started with (or none).
    pub fn roots(&self) -> Option<&FallbackRoots> {
        self.tail().map(|t| &t.roots)
    }

    /// Append a base to the chain. Called under the `failed` lock.
    fn append(&self, version: String, roots: FallbackRoots) -> &FallbackRoots {
        let node = Box::new(Adopted {
            version,
            roots,
            next: OnceLock::new(),
        });
        let added = match self.tail() {
            Some(t) => t.next.get_or_init(|| node),
            None => self.head.get_or_init(|| node),
        };
        &added.roots
    }

    /// Drop the remembered pin failure: the pin it names no longer applies.
    fn clear_failure(&self) {
        let mut failed = self.failed.lock().unwrap_or_else(|e| e.into_inner());
        self.set_error(None);
        *failed = None;
    }

    /// The roots of the base the run moved to, moving to the worktree's pin first when it
    /// names a base the run should follow. `None` while the run still uses the base it
    /// started with (or, without one, while nothing is pinned or the pin can't be adopted).
    pub fn follow_pin(&self) -> Option<&FallbackRoots> {
        let current = self.current_version().map(str::to_owned);
        let has_base = current.is_some();
        // An unreleased base (BASE_DIR_ENV) stands in for every pinned version, so a newer pin
        // would only "switch" to the same directory.
        if has_base && base_dir_override().is_some() {
            return self.roots();
        }
        let pin = if has_base {
            // Only the worktree's own pin moves a run that has a base.
            if self.working_dir.as_os_str().is_empty() {
                return self.roots();
            }
            read_pin(&self.working_dir)
        } else {
            RunPipeline::pinned_version(&self.working_dir, &self.repo_path)
        };
        let version = match pin {
            Ok(Some(v)) => v,
            Ok(None) => {
                // The pin is gone (or never was): an earlier failure no longer applies.
                self.clear_failure();
                return self.roots();
            }
            Err(e) => {
                let mut failed = self.failed.lock().unwrap_or_else(|e| e.into_inner());
                let key = format!("invalid: {e}");
                if failed.as_deref() != Some(key.as_str()) {
                    tracing::warn!(run_id = %self.run_id, "ignoring the pipeline pin: {e}");
                    self.set_error(Some(format!(
                        "the pipeline pin changed after the run started is invalid: {e}"
                    )));
                    *failed = Some(key);
                }
                return self.roots();
            }
        };
        if let Some(cur) = &current {
            if !self.is_newer(&version, cur) {
                // The pin reads fine and asks for nothing newer: an earlier failure is stale.
                self.clear_failure();
                return self.roots();
            }
        }

        let mut failed = self.failed.lock().unwrap_or_else(|e| e.into_inner());
        // Another lookup may have moved the run while this one waited for the lock.
        let current = self.current_version().map(str::to_owned);
        if let Some(cur) = &current {
            if compare_versions(&version, cur) != std::cmp::Ordering::Greater {
                return self.roots();
            }
        }
        if failed.as_deref() == Some(version.as_str()) {
            return self.roots();
        }
        match self.resolve_and_record(&version, current.as_deref()) {
            Ok(pipeline) => {
                let Some(adopted) = pipeline.base_version().map(str::to_owned) else {
                    return self.roots();
                };
                match &current {
                    Some(old) => tracing::info!(
                        run_id = %self.run_id,
                        "pipeline base {old} → {adopted} (pinned by this branch)"
                    ),
                    None => tracing::info!(
                        run_id = %self.run_id,
                        "adopted pipeline base {adopted} that the worktree pinned after the run started"
                    ),
                }
                self.set_error(None);
                *failed = None;
                Some(self.append(adopted, pipeline.fallback))
            }
            Err(e) => {
                let what = match &current {
                    Some(old) => {
                        format!("pipeline base {version}, pinned by this branch over {old},")
                    }
                    None => format!("pipeline base {version}, pinned after the run started,"),
                };
                tracing::warn!(run_id = %self.run_id, "{what} could not be adopted: {e}");
                self.set_error(Some(format!("{what} could not be adopted: {e}")));
                *failed = Some(version);
                self.roots()
            }
        }
    }

    /// Whether `pin` is newer than `current`; logs an older pin once per version.
    fn is_newer(&self, pin: &str, current: &str) -> bool {
        match compare_versions(pin, current) {
            std::cmp::Ordering::Greater => true,
            std::cmp::Ordering::Equal => false,
            std::cmp::Ordering::Less => {
                let mut ignored = self.ignored.lock().unwrap_or_else(|e| e.into_inner());
                if ignored.as_deref() != Some(pin) {
                    tracing::info!(
                        run_id = %self.run_id,
                        "the worktree pins pipeline base {pin}, older than the run's base \
                         {current}; keeping {current}"
                    );
                    *ignored = Some(pin.to_string());
                }
                false
            }
        }
    }

    /// Resolve `version`, record it on the run's row while the row still records `expected`,
    /// and return it. When the row has already moved (a child or another lookup in the same
    /// worktree recorded first), adopt what it records if that is at least `version`.
    fn resolve_and_record(&self, version: &str, expected: Option<&str>) -> Result<RunPipeline> {
        let resolved = RunPipeline::resolve_version(
            version,
            &self.working_dir,
            &self.repo_path,
            FetchPolicy::FetchIfMissing,
        )?;
        // A fresh connection, never the run's shared one (which a caller may hold).
        let conn = crate::db::open_database(&self.db_path)?;
        if crate::workflow::record_followed_workflow_run_pipeline(
            &conn,
            &self.run_id,
            &resolved,
            expected,
        )? {
            return Ok(resolved);
        }
        // The row moved under us: it is the source of truth when it is at least as new.
        let recorded = crate::workflow::get_workflow_run_pipeline(&conn, &self.run_id)?;
        drop(conn);
        // A first pin (#3618) adopts whatever the row recorded, as before.
        match recorded.as_ref().map(|r| r.base_version.as_str()) {
            Some(v)
                if expected.is_none()
                    || compare_versions(v, version) != std::cmp::Ordering::Less =>
            {
                RunPipeline::from_recorded_row(
                    recorded.as_ref(),
                    &self.working_dir,
                    &self.repo_path,
                    FetchPolicy::FetchIfMissing,
                )
            }
            other => Err(ConductorError::Workflow(format!(
                "the run's row records pipeline base {} where {} was expected; left unchanged",
                other.unwrap_or("none"),
                expected.unwrap_or("none"),
            ))),
        }
    }
}

/// The fallback roots for `working_dir`/`repo_path` from the cache alone, never the network.
///
/// For callers that only read definitions (listings, loaders, validation after the cache was
/// filled). A missing or malformed pin, or a pinned version that isn't cached, gives no roots
/// and a warning, so a listing never fails because of the base.
///
/// With [`BASE_DIR_ENV`] set, a pinned repo gets the unreleased base's root instead.
pub fn cached_fallback_roots(working_dir: &Path, repo_path: &Path) -> FallbackRoots {
    cached_fallback_roots_with(
        base_dir_override().as_deref(),
        &base_cache_root(),
        working_dir,
        repo_path,
    )
}

/// [`cached_fallback_roots`] with the unreleased base directory and the cache root passed in.
fn cached_fallback_roots_with(
    override_dir: Option<&Path>,
    cache_root: &Path,
    working_dir: &Path,
    repo_path: &Path,
) -> FallbackRoots {
    let version = match RunPipeline::pinned_version(working_dir, repo_path) {
        Ok(Some(v)) => v,
        Ok(None) => return FallbackRoots::default(),
        Err(e) => {
            tracing::warn!("ignoring the pipeline pin: {e}");
            return FallbackRoots::default();
        }
    };
    if let Some(dir) = override_dir {
        return match check_local_base(dir) {
            Ok(_) => FallbackRoots::new([dir.to_path_buf()]).unwrap_or_else(|e| {
                tracing::warn!(
                    "unreleased pipeline base at {} unusable: {e}",
                    dir.display()
                );
                FallbackRoots::default()
            }),
            Err(e) => {
                tracing::warn!("{e}; its files are not listed");
                FallbackRoots::default()
            }
        };
    }
    match cached_base(cache_root, &version) {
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

/// The `min_conductor` of pipeline base `version` (#3819): the oldest conductor that runs it, or
/// `None` when its manifest names none. The base is found as a run start finds it ([`locate`]), so
/// a release missing from the cache is downloaded first. The queue runner asks this before it
/// starts an item, off the start path.
pub fn base_min_conductor(version: &str) -> Result<Option<String>> {
    let base = locate(
        version,
        FetchPolicy::FetchIfMissing,
        &base_cache_root(),
        &default_release_url(),
        &http_download,
    )?;
    Ok(base.min_conductor)
}

fn locate(
    version: &str,
    policy: FetchPolicy,
    cache_root: &Path,
    release_url: &str,
    download: Downloader<'_>,
) -> Result<FetchedBase> {
    locate_with(
        base_dir_override().as_deref(),
        version,
        policy,
        cache_root,
        release_url,
        download,
    )
}

/// The base for a pinned `version`: the unreleased base at `override_dir` when one is given
/// (whatever its version, no download, no release checksum), else the cached release, fetched
/// first under [`FetchPolicy::FetchIfMissing`].
fn locate_with(
    override_dir: Option<&Path>,
    version: &str,
    policy: FetchPolicy,
    cache_root: &Path,
    release_url: &str,
    download: Downloader<'_>,
) -> Result<FetchedBase> {
    if let Some(dir) = override_dir {
        let base = local_base(dir)?;
        if base.version != version {
            tracing::info!(
                "pinned pipeline base {version}, using unreleased base {} (commit {}) from {}",
                base.version,
                base.commit,
                dir.display()
            );
        }
        return Ok(base);
    }
    match policy {
        FetchPolicy::FetchIfMissing => fetch_base(cache_root, version, release_url, false, download),
        FetchPolicy::CacheOnly => cached_base(cache_root, version).ok_or_else(|| {
            ConductorError::InvalidInput(format!(
                "pipeline base {version} is pinned but not cached; run `conductor pipeline fetch {version}`"
            ))
        }),
    }
}

/// The worktree's or repo's pipeline files that override a base file: the same path, or for a
/// base script the same name with another ending (`scripts/verify.py` for the base's
/// `scripts/verify.sh`, see [`script_override_candidates`]). Each layer is matched on its own,
/// and two files for one base script are both listed: the run's step lookup reports that when
/// a step uses the script, so a run that never does isn't stopped here.
fn overrides_of(
    base_path: &Path,
    working_dir: &Path,
    repo_path: &Path,
    extensions: &ScriptExtensions,
) -> Result<Vec<String>> {
    let base_files = keys_of(base_path)?;
    let mut layers = vec![keys_of(working_dir)?];
    if !repo_layer_is_worktree(working_dir, repo_path) {
        layers.push(keys_of(repo_path)?);
    }
    let mut found = BTreeSet::new();
    for mine in &layers {
        for key in &base_files {
            found.extend(script_override_candidates(
                key,
                &base_files,
                mine,
                extensions,
            ));
        }
    }
    Ok(found.into_iter().collect())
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
    install_fixture_base_with(cache_root, version, None, files)
}

/// [`install_fixture_base`] whose manifest asks for conductor `min_conductor` or later.
#[cfg(any(test, feature = "test-helpers"))]
pub fn install_fixture_base_requiring(
    cache_root: &Path,
    version: &str,
    min_conductor: &str,
    files: &[(&str, &str)],
) -> String {
    install_fixture_base_with(cache_root, version, Some(min_conductor), files)
}

#[cfg(any(test, feature = "test-helpers"))]
fn install_fixture_base_with(
    cache_root: &Path,
    version: &str,
    min_conductor: Option<&str>,
    files: &[(&str, &str)],
) -> String {
    let dir = cache_root.join(version);
    let write = |rel: &str, content: &str| {
        let path = dir.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    };
    let mut manifest = format!("version = \"{version}\"\ncommit = \"fixture\"\n");
    if let Some(min) = min_conductor {
        manifest.push_str(&format!("min_conductor = \"{min}\"\n"));
    }
    write(".conductor/pipeline-base.toml", &manifest);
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

/// Returns `true` if `filename` contains no path separators or `..` components.
///
/// This is a defense-in-depth check against path traversal. It does NOT resolve
/// symlinks — symlinks with safe filenames are intentionally allowed, since
/// `.conductor/workflows/` files are commonly symlinked to external sources
/// (e.g., fsm-engine).
fn filename_is_safe(filename: &str) -> bool {
    !filename.contains('/')
        && !filename.contains('\\')
        && !filename.contains("..")
        && !filename.is_empty()
}

/// Resolve a `.conductor/<subdir>` directory, preferring `worktree_path` over `repo_path`.
///
/// Returns `Some(path)` for the first existing directory found, or `None` if neither exists.
pub fn resolve_conductor_subdir(
    worktree_path: &str,
    repo_path: &str,
    subdir: &str,
) -> Option<PathBuf> {
    local_roots(Path::new(worktree_path), Path::new(repo_path))
        .into_iter()
        .map(|root| root.join(".conductor").join(subdir))
        .find(|dir| dir.is_dir())
}

/// Resolve a `.conductor/<subdir>` directory for a specific file, preferring `worktree_path`
/// over `repo_path`, but only committing to a candidate when the specific file exists there.
///
/// Unlike `resolve_conductor_subdir` (which stops at the first *directory* that exists),
/// this function gates on file existence so that a worktree that has the directory but not
/// the specific file falls through to the repo root.
///
/// Returns `Some(dir)` — the directory containing the file — or `None` if the file
/// is absent from both locations.
pub fn resolve_conductor_subdir_for_file(
    worktree_path: &str,
    repo_path: &str,
    subdir: &str,
    filename: &str,
) -> Option<PathBuf> {
    if !filename_is_safe(filename) {
        return None;
    }
    local_roots(Path::new(worktree_path), Path::new(repo_path))
        .into_iter()
        .map(|root| root.join(".conductor").join(subdir))
        .find(|dir| dir.join(filename).exists())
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
    }

    #[test]
    fn lookup_paths_applies_the_empty_path_and_worktree_rules() {
        let wt = repo(None, &[("workflows/a.wf", "x")]);
        let wt_bare = tempfile::tempdir().unwrap();
        let checkout = tempfile::tempdir().unwrap();
        let empty = Path::new("");
        assert_eq!(
            lookup_paths(empty, checkout.path()),
            (checkout.path(), checkout.path())
        );
        assert_eq!(lookup_paths(wt.path(), empty), (wt.path(), wt.path()));
        assert_eq!(
            lookup_paths(wt.path(), checkout.path()),
            (wt.path(), wt.path())
        );
        assert_eq!(
            lookup_paths(wt_bare.path(), checkout.path()),
            (wt_bare.path(), checkout.path())
        );
    }

    #[test]
    fn local_roots_are_worktree_first_and_deduplicated() {
        let wt = repo(None, &[("workflows/a.wf", "x")]);
        let wt_bare = tempfile::tempdir().unwrap();
        let checkout = tempfile::tempdir().unwrap();
        assert_eq!(
            local_roots(wt_bare.path(), checkout.path()),
            vec![wt_bare.path().to_path_buf(), checkout.path().to_path_buf()]
        );
        assert_eq!(
            local_roots(wt.path(), checkout.path()),
            vec![wt.path().to_path_buf()]
        );
        assert_eq!(
            local_roots(Path::new(""), checkout.path()),
            vec![checkout.path().to_path_buf()]
        );
        assert!(local_roots(Path::new(""), Path::new("")).is_empty());
    }

    #[test]
    fn worktree_layers_never_search_an_empty_root() {
        let checkout = tempfile::tempdir().unwrap();
        let layers = worktree_layers(Path::new(""), checkout.path(), FallbackRoots::empty());
        let roots = layers.roots();
        assert!(
            roots.iter().all(|(r, _)| !r.as_os_str().is_empty()),
            "{roots:?}"
        );
        assert_eq!(roots.len(), 1);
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
    fn a_base_needing_a_newer_conductor_refuses_the_run() {
        let cache = tempfile::tempdir().unwrap();
        install_fixture_base_requiring(
            cache.path(),
            "9.9.9",
            "999.0.0",
            &[("workflows/a.wf", "a")],
        );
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
        assert!(err.contains("needs conductor 999.0.0"), "{err}");
        assert!(err.contains(crate::build_info::VERSION), "{err}");
    }

    #[test]
    fn a_base_needing_a_newer_conductor_refuses_a_resume() {
        let cache = tempfile::tempdir().unwrap();
        let sha = install_fixture_base_requiring(
            cache.path(),
            "9.9.9",
            "999.0.0",
            &[("workflows/a.wf", "a")],
        );
        let wt = repo(None, &[]);
        let err = RunPipeline::from_recorded_with(
            None,
            Some("9.9.9"),
            Some(&sha),
            wt.path(),
            wt.path(),
            FetchPolicy::CacheOnly,
            cache.path(),
            "http://unused",
            &no_download,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("needs conductor 999.0.0"), "{err}");
    }

    #[test]
    fn a_base_needing_this_conductor_or_older_is_accepted() {
        let cache = tempfile::tempdir().unwrap();
        install_fixture_base_requiring(
            cache.path(),
            "9.9.9",
            crate::build_info::VERSION,
            &[("workflows/a.wf", "a")],
        );
        let wt = repo(Some("9.9.9"), &[]);
        let rp = RunPipeline::resolve_in(
            wt.path(),
            wt.path(),
            FetchPolicy::CacheOnly,
            cache.path(),
            "http://unused",
            &no_download,
        )
        .unwrap();
        assert_eq!(rp.base_version(), Some("9.9.9"));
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
    fn script_extensions_are_set_with_and_without_a_base() {
        let cache = tempfile::tempdir().unwrap();
        install_fixture_base(cache.path(), "9.9.9", &[("scripts/b.sh", "b")]);
        let wt = repo(None, &[("scripts/b.kts", "mine")]);
        let write_toml = |text: &str| {
            std::fs::write(wt.path().join(".conductor/pipeline.toml"), text).unwrap();
        };
        let resolve = || {
            RunPipeline::resolve_in(
                wt.path(),
                wt.path(),
                FetchPolicy::CacheOnly,
                cache.path(),
                "http://unused",
                &no_download,
            )
        };
        let recorded = |version: Option<&str>| {
            RunPipeline::from_recorded_in(
                version,
                None,
                wt.path(),
                wt.path(),
                FetchPolicy::CacheOnly,
                cache.path(),
                "http://unused",
                &no_download,
            )
        };

        write_toml("[scripts]\nextensions = [\"kts\"]\n");
        for rp in [resolve().unwrap(), recorded(None).unwrap()] {
            assert!(rp.base.is_none());
            assert_eq!(rp.script_extensions.extras(), ["kts"]);
        }

        write_toml("base = \"9.9.9\"\n[scripts]\nextensions = [\"kts\"]\n");
        for rp in [resolve().unwrap(), recorded(Some("9.9.9")).unwrap()] {
            assert_eq!(rp.script_extensions.extras(), ["kts"]);
            assert_eq!(rp.overrides, ["scripts/b.kts"]);
        }

        write_toml("base = \"9.9.9\"\n");
        assert!(resolve().unwrap().overrides.is_empty());

        // An invalid key refuses a start, a child run and a resume.
        write_toml("base = \"9.9.9\"\n[scripts]\nextensions = [\"*\"]\n");
        for result in [resolve(), recorded(None), recorded(Some("9.9.9"))] {
            let err = result.unwrap_err().to_string();
            assert!(err.contains("[scripts] extensions"), "{err}");
        }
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
    fn an_unreleased_base_dir_wins_over_a_cached_base_of_another_version() {
        let cache = tempfile::tempdir().unwrap();
        install_fixture_base(cache.path(), "9.9.9", &[("workflows/a.wf", "cached")]);
        let unpacked =
            super::super::base::tests::unpacked_base("1.0.0", &[("workflows/a.wf", "new")]);
        for policy in [FetchPolicy::FetchIfMissing, FetchPolicy::CacheOnly] {
            let got = locate_with(
                Some(unpacked.path()),
                "9.9.9",
                policy,
                cache.path(),
                "http://unused",
                &no_download,
            )
            .unwrap();
            assert_eq!(got.path, unpacked.path());
            assert_eq!(got.version, "1.0.0");
            assert_eq!(got.commit, "deadbeef");
        }
        // A pin with nothing cached and no network still resolves through the override.
        let empty = tempfile::tempdir().unwrap();
        assert!(locate_with(
            Some(unpacked.path()),
            "8.8.8",
            FetchPolicy::FetchIfMissing,
            empty.path(),
            "http://unused",
            &no_download,
        )
        .is_ok());
    }

    #[test]
    fn an_unreleased_base_dir_without_a_manifest_is_an_error() {
        let cache = tempfile::tempdir().unwrap();
        install_fixture_base(cache.path(), "9.9.9", &[]);
        let bad = tempfile::tempdir().unwrap();
        let err = locate_with(
            Some(bad.path()),
            "9.9.9",
            FetchPolicy::CacheOnly,
            cache.path(),
            "http://unused",
            &no_download,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains(BASE_DIR_ENV), "{err}");
    }

    #[test]
    fn from_recorded_against_an_unreleased_base_checks_its_tree_hash() {
        let cache = tempfile::tempdir().unwrap();
        let unpacked =
            super::super::base::tests::unpacked_base("1.0.0", &[("workflows/a.wf", "a")]);
        let sha = local_base(unpacked.path()).unwrap().sha256;
        let wt = repo(Some("9.9.9"), &[]);
        let rebuild = |sha: &str| {
            RunPipeline::from_recorded_with(
                Some(unpacked.path()),
                Some("1.0.0"),
                Some(sha),
                wt.path(),
                wt.path(),
                FetchPolicy::CacheOnly,
                cache.path(),
                "http://unused",
                &no_download,
            )
        };
        let rp = rebuild(&sha).unwrap();
        assert_eq!(rp.base_sha256(), Some(sha.as_str()));
        std::fs::write(unpacked.path().join(".conductor/workflows/a.wf"), "edited").unwrap();
        let err = rebuild(&sha).unwrap_err().to_string();
        assert!(err.contains("changed since this run started"), "{err}");
        assert!(err.contains(BASE_DIR_ENV), "{err}");
    }

    #[test]
    fn cached_fallback_roots_use_the_unreleased_base_only_for_a_pinned_repo() {
        let cache = tempfile::tempdir().unwrap();
        install_fixture_base(cache.path(), "9.9.9", &[("workflows/a.wf", "a")]);
        let unpacked = super::super::base::tests::unpacked_base("1.0.0", &[]);
        let pinned = repo(Some("9.9.9"), &[]);
        let roots = cached_fallback_roots_with(
            Some(unpacked.path()),
            cache.path(),
            pinned.path(),
            pinned.path(),
        );
        assert_eq!(roots, FallbackRoots::new([unpacked.path()]).unwrap());
        // Without the override, the cached release.
        let roots = cached_fallback_roots_with(None, cache.path(), pinned.path(), pinned.path());
        assert_eq!(
            roots,
            FallbackRoots::new([cache.path().join("9.9.9")]).unwrap()
        );
        // No pin, no base, even with the override.
        let unpinned = repo(None, &[]);
        assert!(cached_fallback_roots_with(
            Some(unpacked.path()),
            cache.path(),
            unpinned.path(),
            unpinned.path(),
        )
        .is_empty());
        // A broken override lists nothing rather than the cached release.
        let bad = tempfile::tempdir().unwrap();
        assert!(cached_fallback_roots_with(
            Some(bad.path()),
            cache.path(),
            pinned.path(),
            pinned.path()
        )
        .is_empty());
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
        let (report, _) = super::super::drift_against_base(bare.path(), &fetched).unwrap();
        assert!(!report.drift, "{report:?}");
        assert_eq!(report.missing, ["scripts/b.sh", "workflows/a.wf"]);

        // A repo file that differs from the base's is an override, and drift.
        let mine = repo(Some("9.9.9"), &[("scripts/b.sh", "mine\n")]);
        let (report, _) = super::super::drift_against_base(mine.path(), &fetched).unwrap();
        assert!(report.drift, "{report:?}");
        assert_eq!(report.overrides.len(), 1);
        assert_eq!(report.overrides[0].path, "scripts/b.sh");
        assert_eq!(report.missing, ["workflows/a.wf"]);
    }
}

#[cfg(test)]
mod pin_follower_tests {
    use super::*;

    fn ws_pinned(pin: &str) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".conductor")).unwrap();
        std::fs::write(
            dir.path().join(".conductor/pipeline.toml"),
            format!("base = \"{pin}\"\n"),
        )
        .unwrap();
        dir
    }

    #[test]
    fn successive_switches_keep_earlier_roots_valid() {
        let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let f = PinFollower::new("", "", "/no/db", "r", Some("1.0.0".to_string()));
        assert_eq!(f.current_version(), Some("1.0.0"));
        assert!(f.roots().is_none());

        let (ra, rb) = (
            FallbackRoots::new([a.path()]).unwrap(),
            FallbackRoots::new([b.path()]).unwrap(),
        );
        let first = f.append("1.1.0".to_string(), ra.clone());
        assert_eq!(f.current_version(), Some("1.1.0"));
        let second = f.append("1.2.0".to_string(), rb.clone());
        // The reference handed out before the second switch still reads the first base.
        assert_eq!(first, &ra);
        assert_eq!(second, &rb);
        assert_eq!(f.current_version(), Some("1.2.0"));
        assert_eq!(f.roots(), Some(&rb));
    }

    #[test]
    fn a_same_or_older_pin_keeps_the_start_base_without_touching_the_database() {
        for pin in ["2.0.0", "1.9.9"] {
            let ws = ws_pinned(pin);
            let f = PinFollower::new(ws.path(), ws.path(), "/no/db", "r", Some("2.0.0".into()));
            assert!(f.follow_pin().is_none(), "{pin}");
            assert_eq!(f.current_version(), Some("2.0.0"));
            assert_eq!(f.last_error(), None);
        }
    }

    #[test]
    fn an_invalid_pin_keeps_the_base_and_names_the_cause_once() {
        let ws = ws_pinned("not a version!");
        let f = PinFollower::new(ws.path(), ws.path(), "/no/db", "r", Some("2.0.0".into()));
        assert!(f.follow_pin().is_none());
        assert_eq!(f.current_version(), Some("2.0.0"));
        let cause = f.last_error().expect("a recorded cause");
        assert!(cause.contains("pin"), "{cause}");
        // Memoised: a second lookup keeps the base and the same cause.
        assert!(f.follow_pin().is_none());
        assert_eq!(f.last_error().as_deref(), Some(cause.as_str()));
    }

    #[test]
    fn a_recorded_pin_failure_clears_once_the_pin_is_fine_for_a_run_with_a_base() {
        let write_pin = |ws: &tempfile::TempDir, pin: &str| {
            std::fs::write(
                ws.path().join(".conductor/pipeline.toml"),
                format!("base = \"{pin}\"\n"),
            )
            .unwrap();
        };
        let fail = |f: &PinFollower| {
            assert!(f.follow_pin().is_none());
            assert!(f.last_error().is_some());
        };

        // A same or older pin clears the cause (the `!is_newer` branch).
        for fixed in ["2.0.0", "1.9.9"] {
            let ws = ws_pinned("not a version!");
            let f = PinFollower::new(ws.path(), ws.path(), "/no/db", "r", Some("2.0.0".into()));
            fail(&f);
            write_pin(&ws, fixed);
            assert!(f.follow_pin().is_none(), "{fixed}");
            assert_eq!(f.last_error(), None, "{fixed}");
        }

        // A removed pin clears it too (the `Ok(None)` arm).
        let ws = ws_pinned("not a version!");
        let f = PinFollower::new(ws.path(), ws.path(), "/no/db", "r", Some("2.0.0".into()));
        fail(&f);
        std::fs::remove_file(ws.path().join(".conductor/pipeline.toml")).unwrap();
        assert!(f.follow_pin().is_none());
        assert_eq!(f.last_error(), None);
    }
}

#[cfg(test)]
mod worktree_layer_tests {
    use super::*;

    /// [`overrides_of`] with the default script endings.
    fn default_overrides_of(base: &Path, working_dir: &Path, repo_path: &Path) -> Vec<String> {
        overrides_of(base, working_dir, repo_path, &ScriptExtensions::default()).unwrap()
    }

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
    fn overrides_record_a_script_in_another_language() {
        let cache = tempfile::tempdir().unwrap();
        install_fixture_base(
            cache.path(),
            "9.9.9",
            &[
                ("scripts/a.sh", "a"),
                ("scripts/b.sh", "b"),
                ("scripts/lib-c.sh", "c"),
            ],
        );
        let base = cache.path().join("9.9.9");
        let checkout = tree(None, &[]);
        let wt = tree(
            None,
            &[
                ("scripts/b.py", "mine"),
                ("scripts/lib-c.py", "not a library override"),
            ],
        );
        assert_eq!(
            default_overrides_of(&base, wt.path(), checkout.path()),
            vec!["scripts/b.py".to_string()]
        );
        // Two files for one script are both recorded, not an error.
        let two = tree(None, &[("scripts/b.py", "mine"), ("scripts/b.sh", "mine")]);
        assert_eq!(
            default_overrides_of(&base, two.path(), checkout.path()),
            vec!["scripts/b.py".to_string(), "scripts/b.sh".to_string()]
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
            default_overrides_of(&base, wt.path(), checkout.path()),
            vec!["scripts/b.sh".to_string()]
        );
        // Without a `.conductor/` of its own, the checkout's files count.
        let bare = tempfile::tempdir().unwrap();
        assert_eq!(
            default_overrides_of(&base, bare.path(), checkout.path()),
            vec!["scripts/a.sh".to_string(), "scripts/b.sh".to_string()]
        );
    }
}

#[cfg(test)]
mod conductor_subdir_tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    #[test]
    fn test_resolve_conductor_subdir_empty_worktree_path() {
        let repo_dir = TempDir::new().unwrap();
        let workflows = repo_dir.path().join(".conductor").join("workflows");
        fs::create_dir_all(&workflows).unwrap();

        // Empty worktree_path must not be resolved; repo_path should be used instead.
        let result = resolve_conductor_subdir("", repo_dir.path().to_str().unwrap(), "workflows");
        assert_eq!(result, Some(workflows));
    }

    #[test]
    fn test_resolve_conductor_subdir_nonempty_worktree_path_preferred() {
        let repo_dir = TempDir::new().unwrap();
        let wt_dir = TempDir::new().unwrap();
        let repo_workflows = repo_dir.path().join(".conductor").join("workflows");
        let wt_workflows = wt_dir.path().join(".conductor").join("workflows");
        fs::create_dir_all(&repo_workflows).unwrap();
        fs::create_dir_all(&wt_workflows).unwrap();

        // When both exist, worktree_path should be preferred.
        let result = resolve_conductor_subdir(
            wt_dir.path().to_str().unwrap(),
            repo_dir.path().to_str().unwrap(),
            "workflows",
        );
        assert_eq!(result, Some(wt_workflows));
    }

    #[test]
    fn test_resolve_for_file_file_in_worktree() {
        let wt = TempDir::new().unwrap();
        let repo = TempDir::new().unwrap();
        let wt_dir = wt.path().join(".conductor").join("workflows");
        fs::create_dir_all(&wt_dir).unwrap();
        fs::write(wt_dir.join("deploy.wf"), "content").unwrap();

        let result = resolve_conductor_subdir_for_file(
            wt.path().to_str().unwrap(),
            repo.path().to_str().unwrap(),
            "workflows",
            "deploy.wf",
        );
        assert_eq!(result, Some(wt_dir));
    }

    #[test]
    fn test_resolve_for_file_dir_in_worktree_file_only_in_repo() {
        // The worktree has its own .conductor/, so it is the repo layer and the
        // checkout's copy of the file is not searched (#3568).
        let wt = TempDir::new().unwrap();
        let repo = TempDir::new().unwrap();
        // Create directory in worktree but NOT the file.
        fs::create_dir_all(wt.path().join(".conductor").join("workflows")).unwrap();
        // Create file only in repo.
        let repo_dir = repo.path().join(".conductor").join("workflows");
        fs::create_dir_all(&repo_dir).unwrap();
        fs::write(repo_dir.join("deploy.wf"), "content").unwrap();

        let result = resolve_conductor_subdir_for_file(
            wt.path().to_str().unwrap(),
            repo.path().to_str().unwrap(),
            "workflows",
            "deploy.wf",
        );
        assert_eq!(result, None);
    }

    #[test]
    fn test_resolve_for_file_both_have_file_worktree_wins() {
        let wt = TempDir::new().unwrap();
        let repo = TempDir::new().unwrap();
        let wt_dir = wt.path().join(".conductor").join("workflows");
        let repo_dir = repo.path().join(".conductor").join("workflows");
        fs::create_dir_all(&wt_dir).unwrap();
        fs::create_dir_all(&repo_dir).unwrap();
        fs::write(wt_dir.join("deploy.wf"), "wt content").unwrap();
        fs::write(repo_dir.join("deploy.wf"), "repo content").unwrap();

        let result = resolve_conductor_subdir_for_file(
            wt.path().to_str().unwrap(),
            repo.path().to_str().unwrap(),
            "workflows",
            "deploy.wf",
        );
        assert_eq!(result, Some(wt_dir));
    }

    #[test]
    fn test_resolve_for_file_absent_from_both_returns_none() {
        let wt = TempDir::new().unwrap();
        let repo = TempDir::new().unwrap();
        let result = resolve_conductor_subdir_for_file(
            wt.path().to_str().unwrap(),
            repo.path().to_str().unwrap(),
            "workflows",
            "deploy.wf",
        );
        assert_eq!(result, None);
    }

    #[test]
    fn test_resolve_for_file_empty_worktree_uses_repo() {
        let repo = TempDir::new().unwrap();
        let repo_dir = repo.path().join(".conductor").join("workflows");
        fs::create_dir_all(&repo_dir).unwrap();
        fs::write(repo_dir.join("deploy.wf"), "content").unwrap();

        let result = resolve_conductor_subdir_for_file(
            "",
            repo.path().to_str().unwrap(),
            "workflows",
            "deploy.wf",
        );
        assert_eq!(result, Some(repo_dir));
    }

    #[test]
    fn test_resolve_for_file_rejects_path_traversal_via_worktree() {
        let wt = TempDir::new().unwrap();
        let repo = TempDir::new().unwrap();
        let wf_dir = wt.path().join(".conductor").join("workflows");
        fs::create_dir_all(&wf_dir).unwrap();
        // Create a file outside the workflows directory that traversal would reach.
        fs::write(wt.path().join(".conductor").join("secret.txt"), "secret").unwrap();

        let result = resolve_conductor_subdir_for_file(
            wt.path().to_str().unwrap(),
            repo.path().to_str().unwrap(),
            "workflows",
            "../secret.txt",
        );
        assert_eq!(
            result, None,
            "path traversal via ../ in worktree branch must be rejected"
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_resolve_for_file_allows_symlink_to_external_target_via_worktree() {
        let wt = TempDir::new().unwrap();
        let repo = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        let wf_dir = wt.path().join(".conductor").join("workflows");
        fs::create_dir_all(&wf_dir).unwrap();
        // Create a target file outside the worktree.
        fs::write(outside.path().join("plan.wf"), "content").unwrap();
        // Symlink from inside worktree workflows/ to outside (standard BSG setup).
        std::os::unix::fs::symlink(outside.path().join("plan.wf"), wf_dir.join("plan.wf")).unwrap();

        let result = resolve_conductor_subdir_for_file(
            wt.path().to_str().unwrap(),
            repo.path().to_str().unwrap(),
            "workflows",
            "plan.wf",
        );
        assert_eq!(
            result,
            Some(wf_dir),
            "symlink with safe filename to external target must be allowed"
        );
    }

    #[test]
    fn test_resolve_for_file_rejects_path_traversal() {
        let repo = TempDir::new().unwrap();
        let wf_dir = repo.path().join(".conductor").join("workflows");
        fs::create_dir_all(&wf_dir).unwrap();
        // Create a file outside the workflows directory that traversal would reach.
        fs::write(repo.path().join(".conductor").join("secret.txt"), "secret").unwrap();

        let result = resolve_conductor_subdir_for_file(
            "",
            repo.path().to_str().unwrap(),
            "workflows",
            "../secret.txt",
        );
        assert_eq!(result, None, "path traversal via ../ must be rejected");
    }

    #[cfg(unix)]
    #[test]
    fn test_resolve_for_file_allows_symlink_to_external_target() {
        let repo = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        let wf_dir = repo.path().join(".conductor").join("workflows");
        fs::create_dir_all(&wf_dir).unwrap();
        // Create a target file outside the repo.
        fs::write(outside.path().join("deploy.wf"), "content").unwrap();
        // Symlink from inside workflows/ to outside (standard BSG setup).
        std::os::unix::fs::symlink(outside.path().join("deploy.wf"), wf_dir.join("deploy.wf"))
            .unwrap();

        let result = resolve_conductor_subdir_for_file(
            "",
            repo.path().to_str().unwrap(),
            "workflows",
            "deploy.wf",
        );
        assert_eq!(
            result,
            Some(wf_dir),
            "symlink with safe filename to external target must be allowed"
        );
    }

    #[test]
    fn worktree_with_its_own_conductor_dir_hides_the_checkouts_files() {
        let checkout = TempDir::new().unwrap();
        let wt = TempDir::new().unwrap();
        fs::create_dir_all(checkout.path().join(".conductor/workflows")).unwrap();
        fs::write(checkout.path().join(".conductor/workflows/foo.md"), "x").unwrap();
        fs::create_dir_all(wt.path().join(".conductor/scripts")).unwrap();
        let (w, c) = (
            wt.path().to_str().unwrap(),
            checkout.path().to_str().unwrap(),
        );
        assert_eq!(
            resolve_conductor_subdir_for_file(w, c, "workflows", "foo.md"),
            None
        );
        assert_eq!(resolve_conductor_subdir(w, c, "workflows"), None);
        // Without a `.conductor/` in the worktree the checkout still answers.
        let bare = TempDir::new().unwrap();
        let b = bare.path().to_str().unwrap();
        assert!(resolve_conductor_subdir_for_file(b, c, "workflows", "foo.md").is_some());
    }
}
