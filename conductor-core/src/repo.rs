use crate::config::{Config, RepoConfig};
use crate::db::query_collect;
use crate::error::{ConductorError, Result};
use chrono::Utc;
use rusqlite::{named_params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::path::Path;

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Repo {
    pub id: String,
    pub slug: String,
    pub local_path: String,
    pub remote_url: String,
    /// Effective default branch, resolved from per-repo `.conductor/config.toml`
    /// then global config. Not stored in DB — computed on load.
    pub default_branch: String,
    pub workspace_dir: String,
    pub created_at: String,
    /// Per-repo model from `.conductor/config.toml`. Not stored in DB — computed on load.
    #[serde(default)]
    pub model: Option<String>,
    /// Whether agents are allowed to create issues in the issue tracker for this repo.
    pub allow_agent_issue_creation: bool,
    /// JSON-serialized per-repo runtime overrides (RFC 007). None means use global config.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_overrides: Option<String>,
}

const REPO_SELECT: &str = "SELECT id, slug, local_path, remote_url, workspace_dir, created_at, \
     COALESCE(allow_agent_issue_creation, 0) as allow_agent_issue_creation, \
     runtime_overrides FROM repos";

fn row_to_repo(row: &rusqlite::Row) -> rusqlite::Result<Repo> {
    Ok(Repo {
        id: row.get("id")?,
        slug: row.get("slug")?,
        local_path: row.get("local_path")?,
        remote_url: row.get("remote_url")?,
        default_branch: String::new(),
        workspace_dir: row.get("workspace_dir")?,
        created_at: row.get("created_at")?,
        model: None,
        allow_agent_issue_creation: row
            .get::<_, i64>("allow_agent_issue_creation")
            .map(|v| v != 0)?,
        runtime_overrides: row.get("runtime_overrides")?,
    })
}

fn repo_not_found(slug: impl Into<String>) -> impl FnOnce(rusqlite::Error) -> ConductorError {
    let slug = slug.into();
    move |e| match e {
        rusqlite::Error::QueryReturnedNoRows => ConductorError::RepoNotFound { slug },
        _ => ConductorError::Database(e),
    }
}

/// The slug of the repo with this id, for callers that have no [`Config`].
pub(crate) fn slug_by_id(conn: &Connection, id: &str) -> Result<String> {
    conn.query_row(
        "SELECT slug FROM repos WHERE id = :id",
        named_params! { ":id": id },
        |row| row.get(0),
    )
    .map_err(repo_not_found(id))
}

/// Replace a repo's saved remote URL, for callers that have no [`Config`].
pub(crate) fn set_remote_url(conn: &Connection, repo_id: &str, remote_url: &str) -> Result<()> {
    let affected = conn.execute(
        "UPDATE repos SET remote_url = :url WHERE id = :id",
        named_params! { ":url": remote_url, ":id": repo_id },
    )?;
    if affected == 0 {
        return Err(ConductorError::RepoNotFound {
            slug: repo_id.to_string(),
        });
    }
    Ok(())
}

pub struct RepoManager<'a> {
    conn: &'a Connection,
    config: &'a Config,
}

impl Repo {
    /// Populate the computed `default_branch` and `model` fields from
    /// the per-repo `.conductor/config.toml`, falling back to global config.
    ///
    /// Loads `RepoConfig` once to resolve both fields, avoiding redundant disk reads.
    fn enrich(mut self, global_config: &Config) -> Self {
        let repo_config = load_repo_config_or_default(&self.slug, &self.local_path);
        self.default_branch =
            pick_default_branch(&repo_config, &global_config.defaults.default_branch);
        self.model = repo_config.defaults.model;
        self
    }
}

/// The checkout's `.conductor/config.toml`, or the defaults (with a warning) when it can't
/// be loaded.
fn load_repo_config_or_default(slug: &str, local_path: &str) -> RepoConfig {
    RepoConfig::load(Path::new(local_path)).unwrap_or_else(|e| {
        tracing::warn!(
            repo = %slug,
            path = %local_path,
            "failed to load .conductor/config.toml, using defaults: {e}"
        );
        RepoConfig::default()
    })
}

/// The one default-branch rule: the repo config's `[defaults] default_branch`, else the
/// global default.
fn pick_default_branch(repo_config: &RepoConfig, global_default: &str) -> String {
    repo_config
        .defaults
        .default_branch
        .clone()
        .unwrap_or_else(|| global_default.to_string())
}

/// The default branch of the repo at `local_path`, resolved exactly as
/// [`Repo::default_branch`] is (a config that fails to load is logged, then ignored).
pub(crate) fn resolve_default_branch(slug: &str, local_path: &str, global_default: &str) -> String {
    pick_default_branch(
        &load_repo_config_or_default(slug, local_path),
        global_default,
    )
}

impl<'a> RepoManager<'a> {
    pub fn new(conn: &'a Connection, config: &'a Config) -> Self {
        Self { conn, config }
    }

    fn ensure_slug_free(&self, slug: &str) -> Result<()> {
        let exists: bool = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM repos WHERE slug = :slug)",
            named_params! { ":slug": slug },
            |row| row.get(0),
        )?;
        if exists {
            return Err(ConductorError::RepoAlreadyExists {
                slug: slug.to_string(),
            });
        }
        Ok(())
    }

    /// Register a repo, never recording a `local_path` that doesn't exist.
    ///
    /// - `arg` that is a local non-bare git checkout with an `origin` remote is
    ///   registered as that checkout (its origin URL is the remote). A directory
    ///   without `origin`, or one that isn't a git repo, is refused with a hint
    ///   naming `--local-path`. A bare repo directory is treated as a remote URL.
    /// - An explicit `local_path` must exist.
    /// - Without `local_path`, the derived `<workspace_root>/<slug>/main` is cloned
    ///   first when missing (`on_clone(url, path)` is called before the clone).
    ///   A failed clone records nothing.
    pub fn register_checked(
        &self,
        slug: Option<&str>,
        arg: &str,
        local_path: Option<&str>,
        workspace_dir: Option<&str>,
        on_clone: impl FnOnce(&str, &str),
    ) -> Result<Repo> {
        let checkout = detect_local_checkout(arg)?;
        if checkout.is_some() && local_path.is_some() {
            return Err(ConductorError::InvalidInput(format!(
                "`{arg}` is a local checkout; don't also pass --local-path. \
                 To register a different remote at another path, pass the remote URL \
                 as the argument."
            )));
        }
        let remote_url = checkout
            .as_ref()
            .map(|c| c.remote_url.as_str())
            .unwrap_or(arg);
        let slug = slug
            .map(str::to_string)
            .unwrap_or_else(|| derive_slug_from_url(remote_url));
        validate_slug(&slug)?;
        self.ensure_slug_free(&slug)?;

        let local = if let Some(c) = &checkout {
            c.path.clone()
        } else if let Some(p) = local_path {
            if !Path::new(p).exists() {
                return Err(ConductorError::InvalidInput(format!(
                    "--local-path {p} does not exist; clone the repo there first, or omit \
                     --local-path and conductor will clone it to {}",
                    derive_local_path(self.config, &slug)
                )));
            }
            p.to_string()
        } else {
            let p = derive_local_path(self.config, &slug);
            if !Path::new(&p).exists() {
                on_clone(remote_url, &p);
                if let Some(parent) = Path::new(&p).parent() {
                    std::fs::create_dir_all(parent).map_err(|e| {
                        ConductorError::InvalidInput(format!(
                            "failed to create {} for cloning {remote_url} into {p}: {e}",
                            parent.display()
                        ))
                    })?;
                }
                crate::worktree::clone_repo(remote_url, &p)?;
            }
            p
        };

        self.register(&slug, &local, remote_url, workspace_dir)
    }

    pub fn register(
        &self,
        slug: &str,
        local_path: &str,
        remote_url: &str,
        workspace_dir: Option<&str>,
    ) -> Result<Repo> {
        self.ensure_slug_free(slug)?;

        let id = crate::new_id();
        let now = Utc::now().to_rfc3339();
        let ws_dir = workspace_dir.map(|s| s.to_string()).unwrap_or_else(|| {
            self.config
                .general
                .workspace_root
                .join(slug)
                .to_string_lossy()
                .to_string()
        });

        let repo = Repo {
            id: id.clone(),
            slug: slug.to_string(),
            local_path: local_path.to_string(),
            remote_url: remote_url.to_string(),
            default_branch: String::new(),
            workspace_dir: ws_dir,
            created_at: now,
            model: None,
            allow_agent_issue_creation: false,
            runtime_overrides: None,
        };

        self.conn.execute(
            "INSERT INTO repos (id, slug, local_path, remote_url, workspace_dir, created_at)
             VALUES (:id, :slug, :local_path, :remote_url, :workspace_dir, :created_at)",
            named_params! {
                ":id": repo.id,
                ":slug": repo.slug,
                ":local_path": repo.local_path,
                ":remote_url": repo.remote_url,
                ":workspace_dir": repo.workspace_dir,
                ":created_at": repo.created_at,
            },
        )?;

        Ok(repo.enrich(self.config))
    }

    pub fn list(&self) -> Result<Vec<Repo>> {
        let repos = query_collect(
            self.conn,
            &format!("{REPO_SELECT} ORDER BY slug"),
            [],
            row_to_repo,
        )?;
        Ok(repos.into_iter().map(|r| r.enrich(self.config)).collect())
    }

    /// Find the registered repo whose `local_path` contains `dir` (the repo's
    /// main checkout or a subdirectory of it). The longest `local_path` wins.
    ///
    /// Returns `None` when no registered repo matches.
    pub fn find_by_path(&self, dir: &Path) -> Result<Option<Repo>> {
        Ok(self
            .list()?
            .into_iter()
            .filter(|r| dir_contains(&r.local_path, dir))
            .max_by_key(|r| r.local_path.len()))
    }

    pub fn get_by_id(&self, id: &str) -> Result<Repo> {
        self.conn
            .query_row(
                &format!("{REPO_SELECT} WHERE id = :id"),
                named_params! { ":id": id },
                row_to_repo,
            )
            .map(|r| r.enrich(self.config))
            .map_err(repo_not_found(id))
    }

    pub fn get_by_slug(&self, slug: &str) -> Result<Repo> {
        self.conn
            .query_row(
                &format!("{REPO_SELECT} WHERE slug = :slug"),
                named_params! { ":slug": slug },
                row_to_repo,
            )
            .map(|r| r.enrich(self.config))
            .map_err(repo_not_found(slug))
    }

    /// Set whether agents can create issues for this repo.
    pub fn set_allow_agent_issue_creation(&self, repo_id: &str, allow: bool) -> Result<()> {
        let affected = self.conn.execute(
            "UPDATE repos SET allow_agent_issue_creation = :allow WHERE id = :id",
            named_params! { ":allow": allow as i64, ":id": repo_id },
        )?;
        if affected == 0 {
            return Err(ConductorError::RepoNotFound {
                slug: repo_id.to_string(),
            });
        }
        Ok(())
    }

    /// Set the per-repo model override in `.conductor/config.toml`.
    /// Pass `None` to clear the override.
    pub fn set_model(&self, slug: &str, model: Option<&str>) -> Result<()> {
        let repo = self.get_by_slug(slug)?;
        let repo_path = Path::new(&repo.local_path);
        let mut repo_config = RepoConfig::load(repo_path)?;
        repo_config.defaults.model = model.map(|s| s.to_string());
        repo_config.save(repo_path)?;
        Ok(())
    }

    /// Returns the `.conductor/` directory inside the repo's local path.
    /// Used to locate per-repo runtime configs (RFC 007).
    pub fn runtime_config_dir(repo: &Repo) -> std::path::PathBuf {
        std::path::PathBuf::from(&repo.local_path).join(".conductor")
    }

    /// Delete the repo with this slug, with its main-checkout session rows.
    ///
    /// `agent_runs.repo_id` has no cascade, so those rows (interactive, no worktree) would
    /// otherwise make the delete fail on the foreign key (#3763).
    pub fn unregister(&self, slug: &str) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        let repo_id: Option<String> = tx
            .query_row(
                "SELECT id FROM repos WHERE slug = :slug",
                named_params! { ":slug": slug },
                |row| row.get(0),
            )
            .optional()?;
        if let Some(repo_id) = &repo_id {
            crate::agent::AgentManager::new(&tx).delete_main_checkout_runs(repo_id)?;
        }
        let affected = tx.execute(
            "DELETE FROM repos WHERE slug = :slug",
            named_params! { ":slug": slug },
        )?;
        if affected == 0 {
            return Err(ConductorError::RepoNotFound {
                slug: slug.to_string(),
            });
        }
        tx.commit()?;
        Ok(())
    }
}

/// True when `dir` is `stored` or inside it. Compares the raw paths first, then
/// canonicalized ones (macOS `/var` vs `/private/var`, symlinked homes). A path
/// that can't be canonicalized only matches on the raw comparison.
pub(crate) fn dir_contains(stored: &str, dir: &Path) -> bool {
    let stored = Path::new(stored);
    if dir.starts_with(stored) {
        return true;
    }
    match (stored.canonicalize(), dir.canonicalize()) {
        (Ok(s), Ok(d)) => d.starts_with(s),
        _ => false,
    }
}

/// Derive a repo slug from a remote URL (e.g. "https://github.com/org/repo.git" → "repo").
pub fn derive_slug_from_url(remote_url: &str) -> String {
    let last = remote_url.rsplit('/').next().unwrap_or("repo");
    last.strip_suffix(".git").unwrap_or(last).to_string()
}

/// A local git work tree given where a remote URL was expected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalCheckout {
    /// Top level of the work tree.
    pub path: String,
    /// URL of its `origin` remote.
    pub remote_url: String,
}

fn git_stdout(dir: &str, args: &[&str]) -> Result<String> {
    let out = crate::git::check_output(crate::git::git_in(dir).args(args))?;
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// If `arg` is an existing directory that is a non-bare git work tree with an
/// `origin` remote, return it. `Ok(None)` when `arg` isn't a directory (a URL) or
/// is a bare repo (a valid remote). Other directories are refused with a hint
/// naming `--local-path`, followed by what git reported.
pub fn detect_local_checkout(arg: &str) -> Result<Option<LocalCheckout>> {
    if !Path::new(arg).is_dir() {
        return Ok(None);
    }
    let refuse = |cause: &dyn std::fmt::Display| {
        ConductorError::InvalidInput(format!(
            "`{arg}` is a local directory, not a remote URL, and it is not a git checkout \
             with an `origin` remote ({cause}). \
             Run `conductor repo register <remote-url> --local-path {arg}`."
        ))
    };
    match git_stdout(arg, &["rev-parse", "--is-bare-repository"]) {
        Ok(v) if v == "true" => return Ok(None),
        Ok(_) => {}
        Err(e) => return Err(refuse(&e)),
    }
    let top = git_stdout(arg, &["rev-parse", "--show-toplevel"]).map_err(|e| refuse(&e))?;
    let url = git_stdout(arg, &["remote", "get-url", "origin"]).map_err(|e| refuse(&e))?;
    if top.is_empty() || url.is_empty() {
        return Err(refuse(&"git returned an empty path or URL"));
    }
    Ok(Some(LocalCheckout {
        path: top,
        remote_url: url,
    }))
}

/// Reject a slug that could make `<workspace_root>/<slug>/...` leave the workspace:
/// only `[A-Za-z0-9._-]`, and not `.` or `..`.
fn validate_slug(slug: &str) -> Result<()> {
    let ok = !slug.is_empty()
        && slug != "."
        && slug != ".."
        && slug
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    if ok {
        Ok(())
    } else {
        Err(ConductorError::InvalidInput(format!(
            "invalid repo slug `{slug}`: use only letters, digits, `.`, `_` and `-` \
             (and not `.` or `..`); pass --slug to choose one"
        )))
    }
}

/// Derive a default local path for a repo from the config workspace root and slug.
pub fn derive_local_path(config: &Config, slug: &str) -> String {
    config
        .general
        .workspace_root
        .join(slug)
        .join("main")
        .to_string_lossy()
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;

    fn setup_db() -> Connection {
        crate::test_helpers::create_test_conn_fk_off()
    }

    use crate::test_helpers::{bare_remote_with_commit, checkout_with_origin, git_fixture};

    fn config_in(root: &Path) -> Config {
        let mut config = Config::default();
        config.general.workspace_root = root.join("ws");
        config
    }

    #[test]
    fn detect_checkout_with_origin_from_subdir() {
        let dir = tempfile::tempdir().unwrap();
        checkout_with_origin(dir.path(), "https://example.com/acme/qtest.git");
        let sub = dir.path().join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        let c = detect_local_checkout(sub.to_str().unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(c.remote_url, "https://example.com/acme/qtest.git");
        assert_eq!(
            std::fs::canonicalize(&c.path).unwrap(),
            std::fs::canonicalize(dir.path()).unwrap()
        );
    }

    #[test]
    fn detect_checkout_bare_and_url_are_none() {
        let dir = tempfile::tempdir().unwrap();
        let bare = bare_remote_with_commit(dir.path(), "remote");
        assert_eq!(detect_local_checkout(&bare).unwrap(), None);
        assert_eq!(
            detect_local_checkout("https://github.com/acme/x.git").unwrap(),
            None
        );
    }

    #[test]
    fn detect_checkout_without_origin_or_non_git_refuses() {
        let dir = tempfile::tempdir().unwrap();
        let plain = dir.path().join("plain");
        std::fs::create_dir_all(&plain).unwrap();
        let e = detect_local_checkout(plain.to_str().unwrap()).unwrap_err();
        assert!(e.to_string().contains("--local-path"), "{e}");

        let wt = dir.path().join("wt");
        std::fs::create_dir_all(&wt).unwrap();
        git_fixture(&wt, &["init", "-q"]);
        let e = detect_local_checkout(wt.to_str().unwrap()).unwrap_err();
        assert!(e.to_string().contains("--local-path"), "{e}");
    }

    #[test]
    fn register_checked_rejects_slugs_that_escape_the_workspace() {
        let dir = tempfile::tempdir().unwrap();
        let config = config_in(dir.path());
        let conn = setup_db();
        let mgr = RepoManager::new(&conn, &config);
        for (slug, url) in [
            (None, "https://example.com/acme/.."),
            (Some("../x"), "https://example.com/acme/x.git"),
            (Some("a/b"), "https://example.com/acme/x.git"),
        ] {
            let e = mgr
                .register_checked(slug, url, None, None, |_, _| panic!("must not clone"))
                .unwrap_err();
            assert!(e.to_string().contains("invalid repo slug"), "{e}");
        }
        assert!(!dir.path().join("main").exists());
    }

    #[test]
    fn register_checked_clones_into_derived_path() {
        let dir = tempfile::tempdir().unwrap();
        let remote = bare_remote_with_commit(dir.path(), "remote");
        let conn = setup_db();
        let config = config_in(dir.path());
        let mgr = RepoManager::new(&conn, &config);
        let mut cloned = false;
        let repo = mgr
            .register_checked(Some("proj"), &remote, None, None, |_, _| cloned = true)
            .unwrap();
        assert!(cloned);
        assert!(Path::new(&repo.local_path).join(".git").exists());
        assert_eq!(repo.local_path, derive_local_path(&config, "proj"));
    }

    #[test]
    fn register_checked_clone_failure_records_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("nope.git");
        let conn = setup_db();
        let config = config_in(dir.path());
        let mgr = RepoManager::new(&conn, &config);
        let res = mgr.register_checked(
            Some("proj"),
            missing.to_str().unwrap(),
            None,
            None,
            |_, _| {},
        );
        assert!(res.is_err());
        assert!(mgr.list().unwrap().is_empty());
    }

    #[test]
    fn register_checked_duplicate_slug_does_not_clone() {
        let dir = tempfile::tempdir().unwrap();
        let remote = bare_remote_with_commit(dir.path(), "remote");
        let conn = setup_db();
        let config = config_in(dir.path());
        let mgr = RepoManager::new(&conn, &config);
        mgr.register("proj", dir.path().to_str().unwrap(), &remote, None)
            .unwrap();
        let mut cloned = false;
        let res = mgr.register_checked(Some("proj"), &remote, None, None, |_, _| cloned = true);
        assert!(matches!(res, Err(ConductorError::RepoAlreadyExists { .. })));
        assert!(!cloned);
        assert!(!derive_local_path_exists(&config, "proj"));
    }

    fn derive_local_path_exists(config: &Config, slug: &str) -> bool {
        Path::new(&derive_local_path(config, slug)).exists()
    }

    #[test]
    fn register_checked_missing_explicit_local_path_refuses() {
        let dir = tempfile::tempdir().unwrap();
        let conn = setup_db();
        let config = config_in(dir.path());
        let mgr = RepoManager::new(&conn, &config);
        let missing = dir.path().join("absent");
        let e = mgr
            .register_checked(
                Some("proj"),
                "https://example.com/acme/proj.git",
                Some(missing.to_str().unwrap()),
                None,
                |_, _| {},
            )
            .unwrap_err();
        assert!(e.to_string().contains("--local-path"), "{e}");
        assert!(mgr.list().unwrap().is_empty());
    }

    #[test]
    fn register_checked_checkout_uses_it_as_local_path() {
        let dir = tempfile::tempdir().unwrap();
        let wt = dir.path().join("co");
        std::fs::create_dir_all(&wt).unwrap();
        checkout_with_origin(&wt, "https://example.com/acme/qtest.git");
        let conn = setup_db();
        let config = config_in(dir.path());
        let mgr = RepoManager::new(&conn, &config);
        let repo = mgr
            .register_checked(None, wt.to_str().unwrap(), None, None, |_, _| {})
            .unwrap();
        assert_eq!(repo.slug, "qtest");
        assert_eq!(repo.remote_url, "https://example.com/acme/qtest.git");
        assert_eq!(
            std::fs::canonicalize(&repo.local_path).unwrap(),
            std::fs::canonicalize(&wt).unwrap()
        );
    }

    #[test]
    fn test_set_model_writes_repo_config() {
        let dir = tempfile::tempdir().unwrap();
        let conn = setup_db();
        let config = Config::default();
        let mgr = RepoManager::new(&conn, &config);

        // Register a repo pointing at the temp dir
        mgr.register(
            "test-repo",
            dir.path().to_str().unwrap(),
            "https://example.com/repo.git",
            None,
        )
        .unwrap();

        // Set model
        mgr.set_model("test-repo", Some("opus")).unwrap();
        let rc = RepoConfig::load(dir.path()).unwrap();
        assert_eq!(rc.defaults.model.as_deref(), Some("opus"));

        // Clear model
        mgr.set_model("test-repo", None).unwrap();
        let rc = RepoConfig::load(dir.path()).unwrap();
        assert!(rc.defaults.model.is_none(), "model should be cleared");
    }

    #[test]
    fn test_set_model_not_found() {
        let conn = setup_db();
        let config = Config::default();
        let mgr = RepoManager::new(&conn, &config);

        let result = mgr.set_model("nonexistent", Some("opus"));
        assert!(result.is_err());
    }

    // ── register ──────────────────────────────────────────────────────

    #[test]
    fn test_register_happy_path() {
        let dir = tempfile::tempdir().unwrap();
        let conn = setup_db();
        let config = Config::default();
        let mgr = RepoManager::new(&conn, &config);

        let repo = mgr
            .register(
                "my-repo",
                dir.path().to_str().unwrap(),
                "https://github.com/org/my-repo.git",
                None,
            )
            .unwrap();

        assert_eq!(repo.slug, "my-repo");
        assert_eq!(repo.local_path, dir.path().to_str().unwrap());
        assert_eq!(repo.remote_url, "https://github.com/org/my-repo.git");
        assert!(!repo.id.is_empty());
        assert!(!repo.created_at.is_empty());
    }

    #[test]
    fn test_register_duplicate_slug_error() {
        let conn = setup_db();
        let config = Config::default();
        let mgr = RepoManager::new(&conn, &config);

        mgr.register("dup-repo", "/tmp/a", "https://github.com/org/a.git", None)
            .unwrap();
        let err = mgr
            .register("dup-repo", "/tmp/b", "https://github.com/org/b.git", None)
            .unwrap_err();
        assert!(matches!(err, ConductorError::RepoAlreadyExists { slug } if slug == "dup-repo"));
    }

    #[test]
    fn test_register_default_workspace_dir() {
        let conn = setup_db();
        let config = Config::default();
        let mgr = RepoManager::new(&conn, &config);

        let repo = mgr
            .register("ws-repo", "/tmp/ws", "https://github.com/org/ws.git", None)
            .unwrap();

        let expected = config
            .general
            .workspace_root
            .join("ws-repo")
            .to_string_lossy()
            .to_string();
        assert_eq!(repo.workspace_dir, expected);
    }

    #[test]
    fn test_register_explicit_workspace_dir() {
        let conn = setup_db();
        let config = Config::default();
        let mgr = RepoManager::new(&conn, &config);

        let repo = mgr
            .register(
                "custom-repo",
                "/tmp/custom",
                "https://github.com/org/custom.git",
                Some("/custom/workspace"),
            )
            .unwrap();

        assert_eq!(repo.workspace_dir, "/custom/workspace");
    }

    // ── list ──────────────────────────────────────────────────────────

    #[test]
    fn test_list_empty() {
        let conn = setup_db();
        let config = Config::default();
        let mgr = RepoManager::new(&conn, &config);

        let repos = mgr.list().unwrap();
        assert!(repos.is_empty());
    }

    #[test]
    fn test_list_returns_repos_sorted_by_slug() {
        let conn = setup_db();
        let config = Config::default();
        let mgr = RepoManager::new(&conn, &config);

        mgr.register("b-repo", "/tmp/b", "https://github.com/org/b.git", None)
            .unwrap();
        mgr.register("a-repo", "/tmp/a", "https://github.com/org/a.git", None)
            .unwrap();

        let repos = mgr.list().unwrap();
        assert_eq!(repos.len(), 2);
        assert_eq!(repos[0].slug, "a-repo");
        assert_eq!(repos[1].slug, "b-repo");
    }

    // ── get_by_id ─────────────────────────────────────────────────────

    #[test]
    fn test_get_by_id_happy_path() {
        let dir = tempfile::tempdir().unwrap();
        let conn = setup_db();
        let config = Config::default();
        let mgr = RepoManager::new(&conn, &config);

        let registered = mgr
            .register(
                "id-repo",
                dir.path().to_str().unwrap(),
                "https://github.com/org/id-repo.git",
                None,
            )
            .unwrap();

        let fetched = mgr.get_by_id(&registered.id).unwrap();
        assert_eq!(fetched.id, registered.id);
        assert_eq!(fetched.slug, "id-repo");
    }

    #[test]
    fn test_get_by_id_not_found() {
        let conn = setup_db();
        let config = Config::default();
        let mgr = RepoManager::new(&conn, &config);

        let err = mgr.get_by_id("nonexistent-id").unwrap_err();
        assert!(matches!(err, ConductorError::RepoNotFound { .. }));
    }

    // ── get_by_slug ───────────────────────────────────────────────────

    #[test]
    fn test_get_by_slug_happy_path() {
        let dir = tempfile::tempdir().unwrap();
        let conn = setup_db();
        let config = Config::default();
        let mgr = RepoManager::new(&conn, &config);

        let registered = mgr
            .register(
                "slug-repo",
                dir.path().to_str().unwrap(),
                "https://github.com/org/slug-repo.git",
                None,
            )
            .unwrap();

        let fetched = mgr.get_by_slug("slug-repo").unwrap();
        assert_eq!(fetched.id, registered.id);
        assert_eq!(fetched.slug, "slug-repo");
    }

    #[test]
    fn test_get_by_slug_not_found() {
        let conn = setup_db();
        let config = Config::default();
        let mgr = RepoManager::new(&conn, &config);

        let err = mgr.get_by_slug("no-such-slug").unwrap_err();
        assert!(matches!(err, ConductorError::RepoNotFound { .. }));
    }

    // ── unregister ────────────────────────────────────────────────────

    #[test]
    fn test_unregister_happy_path() {
        let conn = setup_db();
        let config = Config::default();
        let mgr = RepoManager::new(&conn, &config);

        mgr.register(
            "del-repo",
            "/tmp/del",
            "https://github.com/org/del.git",
            None,
        )
        .unwrap();

        mgr.unregister("del-repo").unwrap();
        let err = mgr.get_by_slug("del-repo").unwrap_err();
        assert!(matches!(err, ConductorError::RepoNotFound { .. }));
    }

    #[test]
    fn test_unregister_not_found() {
        let conn = setup_db();
        let config = Config::default();
        let mgr = RepoManager::new(&conn, &config);

        let err = mgr.unregister("ghost").unwrap_err();
        assert!(matches!(err, ConductorError::RepoNotFound { .. }));
    }

    #[test]
    fn test_unregister_removes_main_checkout_sessions() {
        use crate::test_helpers::{
            create_test_conn, insert_test_agent_run_with, insert_test_repo, TestAgentRun,
        };
        // Foreign keys on: without the cleanup the repo delete fails.
        let conn = create_test_conn();
        insert_test_repo(&conn, "r1", "my-repo", "/tmp/my-repo");
        insert_test_agent_run_with(
            &conn,
            &TestAgentRun {
                id: "main",
                worktree_id: None,
                session_id: Some("s1"),
                status: "waiting_for_feedback",
                runtime: crate::agent::INTERACTIVE_RUNTIME,
                parent_run_id: None,
                started_at: "2024-01-01T00:00:00Z",
            },
        );
        crate::agent::AgentManager::new(&conn)
            .create_event("main", "prompt", "hi", "2024-01-01T00:00:00Z", None)
            .unwrap();
        conn.execute(
            "INSERT INTO feedback_requests (id, run_id, prompt, status, created_at) \
             VALUES ('f1', 'main', 'ok?', 'pending', '2024-01-01T00:00:00Z')",
            [],
        )
        .unwrap();

        let config = Config::default();
        RepoManager::new(&conn, &config)
            .unregister("my-repo")
            .unwrap();
        for table in [
            "repos",
            "agent_runs",
            "agent_run_events",
            "feedback_requests",
        ] {
            let n: i64 = conn
                .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
                .unwrap();
            assert_eq!(n, 0, "{table}");
        }
    }

    // ── set_allow_agent_issue_creation ─────────────────────────────────

    #[test]
    fn test_set_allow_agent_issue_creation_toggle() {
        let dir = tempfile::tempdir().unwrap();
        let conn = setup_db();
        let config = Config::default();
        let mgr = RepoManager::new(&conn, &config);

        let repo = mgr
            .register(
                "issue-repo",
                dir.path().to_str().unwrap(),
                "https://github.com/org/issue-repo.git",
                None,
            )
            .unwrap();

        // Default is false
        assert!(!repo.allow_agent_issue_creation);

        // Set to true
        mgr.set_allow_agent_issue_creation(&repo.id, true).unwrap();
        let updated = mgr.get_by_id(&repo.id).unwrap();
        assert!(updated.allow_agent_issue_creation);

        // Set back to false
        mgr.set_allow_agent_issue_creation(&repo.id, false).unwrap();
        let updated = mgr.get_by_id(&repo.id).unwrap();
        assert!(!updated.allow_agent_issue_creation);
    }

    #[test]
    fn test_set_allow_agent_issue_creation_not_found() {
        let conn = setup_db();
        let config = Config::default();
        let mgr = RepoManager::new(&conn, &config);

        let err = mgr
            .set_allow_agent_issue_creation("fake-repo-id", true)
            .unwrap_err();
        assert!(matches!(err, ConductorError::RepoNotFound { .. }));
    }

    // ── set_remote_url / slug_by_id ────────────────────────────────────

    #[test]
    fn test_set_remote_url_and_slug_by_id() {
        let conn = crate::test_helpers::setup_db();
        let config = Config::default();

        set_remote_url(&conn, "r1", "https://github.com/new/apple.git").unwrap();

        let repo = RepoManager::new(&conn, &config).get_by_id("r1").unwrap();
        assert_eq!(repo.remote_url, "https://github.com/new/apple.git");
        assert_eq!(slug_by_id(&conn, "r1").unwrap(), "test-repo");
    }

    #[test]
    fn test_set_remote_url_and_slug_by_id_not_found() {
        let conn = setup_db();

        for err in [
            set_remote_url(&conn, "nope", "url").unwrap_err(),
            slug_by_id(&conn, "nope").unwrap_err(),
        ] {
            assert!(matches!(err, ConductorError::RepoNotFound { .. }));
        }
    }

    // ── derive_slug_from_url ──────────────────────────────────────────

    #[test]
    fn test_derive_slug_from_url_various_formats() {
        assert_eq!(
            derive_slug_from_url("https://github.com/org/repo.git"),
            "repo"
        );
        assert_eq!(derive_slug_from_url("https://github.com/org/repo"), "repo");
        assert_eq!(derive_slug_from_url("git@github.com:org/repo.git"), "repo");
        // No slash — returns the whole string stripped of .git
        assert_eq!(derive_slug_from_url("repo.git"), "repo");
        // Empty string
        assert_eq!(derive_slug_from_url(""), "");
    }

    // ── derive_local_path ─────────────────────────────────────────────

    #[test]
    fn test_derive_local_path() {
        let config = Config::default();
        let result = derive_local_path(&config, "my-repo");
        let expected = config
            .general
            .workspace_root
            .join("my-repo")
            .join("main")
            .to_string_lossy()
            .to_string();
        assert_eq!(result, expected);
    }

    fn register_at(mgr: &RepoManager, slug: &str, path: &str) {
        mgr.register(slug, path, &format!("https://example.com/{slug}.git"), None)
            .unwrap();
    }

    #[test]
    fn test_find_by_path_exact_subdir_none_and_longest() {
        let conn = setup_db();
        let config = Config::default();
        let mgr = RepoManager::new(&conn, &config);
        register_at(&mgr, "outer", "/tmp/nonexistent-3382/outer");
        register_at(&mgr, "inner", "/tmp/nonexistent-3382/outer/inner");

        let find = |p: &str| mgr.find_by_path(Path::new(p)).unwrap().map(|r| r.slug);
        assert_eq!(
            find("/tmp/nonexistent-3382/outer").as_deref(),
            Some("outer")
        );
        assert_eq!(
            find("/tmp/nonexistent-3382/outer/src/lib").as_deref(),
            Some("outer")
        );
        assert_eq!(
            find("/tmp/nonexistent-3382/outer/inner/src").as_deref(),
            Some("inner")
        );
        assert_eq!(find("/tmp/nonexistent-3382/other"), None);
    }

    #[cfg(unix)]
    #[test]
    fn test_find_by_path_matches_through_a_symlink() {
        let real = tempfile::tempdir().unwrap();
        let link_parent = tempfile::tempdir().unwrap();
        let link = link_parent.path().join("link");
        std::os::unix::fs::symlink(real.path(), &link).unwrap();

        let conn = setup_db();
        let config = Config::default();
        let mgr = RepoManager::new(&conn, &config);
        register_at(&mgr, "linked", link.to_str().unwrap());

        let found = mgr.find_by_path(real.path()).unwrap();
        assert_eq!(found.map(|r| r.slug).as_deref(), Some("linked"));
    }
}
