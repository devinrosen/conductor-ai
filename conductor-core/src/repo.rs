use crate::config::{Config, RepoConfig};
use crate::db::query_collect;
use crate::error::{ConductorError, Result};
use crate::private_names::{RegisterRefresh, VisibilitySource};
pub use crate::registered_repo::Repo;
use chrono::Utc;
use rusqlite::{named_params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::path::Path;

mod add;
mod reads;
mod removal;
pub use add::{add_repo, check_add, AddCheck, AddRepoRequest, AddRules, AddedRepo};
pub use reads::{
    list_with_use, registered_id_for, GithubDirectory, GithubOwners, LiveGithub, RepoWithUse,
};
pub(crate) use removal::{queue_blockers, run_blockers, BlockerScope};
pub use removal::{
    removal, remove_repo, RemovalBlocker, RemovalCounts, RepoInUse, RepoKey, RepoRemoval,
};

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

/// Populate the computed `default_branch` and `model` fields from
/// the per-repo `.conductor/config.toml`, falling back to global config.
///
/// Loads `RepoConfig` once to resolve both fields, avoiding redundant disk reads.
fn enrich(mut repo: Repo, global_config: &Config) -> Repo {
    let repo_config = load_repo_config_or_default(&repo.slug, &repo.local_path);
    repo.default_branch = pick_default_branch(&repo_config, &global_config.defaults.default_branch);
    repo.model = repo_config.defaults.model;
    repo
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
        let existing: Option<String> = self
            .conn
            .query_row(
                "SELECT id FROM repos WHERE slug = :slug",
                named_params! { ":slug": slug },
                |row| row.get(0),
            )
            .optional()?;
        if let Some(repo_id) = existing {
            return Err(ConductorError::RepoAlreadyExists {
                slug: slug.to_string(),
                repo_id,
                remote: None,
            });
        }
        Ok(())
    }

    /// [`Self::register_checked_with`] with a clone that may ask a person, for the tests of its
    /// rules; the interfaces add a repo with [`add_repo`].
    #[cfg(test)]
    pub(crate) fn register_checked(
        &self,
        slug: Option<&str>,
        arg: &str,
        local_path: Option<&str>,
        workspace_dir: Option<&str>,
        on_clone: impl FnOnce(&str, &str),
    ) -> Result<Repo> {
        self.register_checked_with(slug, arg, local_path, workspace_dir, false, on_clone)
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
    ///   A failed clone records nothing, and removes the folders it made.
    ///
    /// The clone never waits for a person when `quiet` (`worktree::clone_repo`).
    pub(crate) fn register_checked_with(
        &self,
        slug: Option<&str>,
        arg: &str,
        local_path: Option<&str>,
        workspace_dir: Option<&str>,
        quiet: bool,
        on_clone: impl FnOnce(&str, &str),
    ) -> Result<Repo> {
        let ResolvedAdd {
            checkout,
            remote_url,
            slug,
        } = resolve_add(self, slug, arg, local_path)?;
        let remote_url = remote_url.as_str();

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
                // Only what this clone makes goes again when it fails: the checkout folder,
                // and `<workspace_root>/<slug>` when it was missing. Never a shared ancestor
                // such as the workspace root, which another add may be cloning into.
                let slug_dir = Path::new(&p).parent().map(Path::to_path_buf);
                let made_slug_dir = slug_dir.as_ref().filter(|d| !d.exists()).cloned();
                let cloned = slug_dir
                    .as_ref()
                    .map_or(Ok(()), |parent| {
                        std::fs::create_dir_all(parent).map_err(|e| {
                            ConductorError::InvalidInput(format!(
                                "failed to create {} for cloning {remote_url} into {p}: {e}",
                                parent.display()
                            ))
                        })
                    })
                    .and_then(|()| crate::worktree::clone_repo(remote_url, &p, quiet));
                if let Err(e) = cloned {
                    let made = made_slug_dir.unwrap_or_else(|| std::path::PathBuf::from(&p));
                    if made.exists() {
                        if let Err(rm) = std::fs::remove_dir_all(&made) {
                            tracing::warn!(
                                "removing {} after a failed clone: {rm}",
                                made.display()
                            );
                        }
                    }
                    return Err(e);
                }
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

        Ok(enrich(repo, self.config))
    }

    pub fn list(&self) -> Result<Vec<Repo>> {
        let repos = query_collect(
            self.conn,
            &format!("{REPO_SELECT} ORDER BY slug"),
            [],
            row_to_repo,
        )?;
        Ok(repos.into_iter().map(|r| enrich(r, self.config)).collect())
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

    /// Find the registered repo whose remote is `owner_repo` (`owner/repo`) on GitHub, ignoring
    /// case.
    pub fn find_by_github(&self, owner_repo: &str) -> Result<Option<Repo>> {
        Ok(self.list()?.into_iter().find(|repo| {
            crate::github::parse_github_remote(&repo.remote_url).is_some_and(|(owner, name)| {
                format!("{owner}/{name}").eq_ignore_ascii_case(owner_repo)
            })
        }))
    }

    pub fn get_by_id(&self, id: &str) -> Result<Repo> {
        self.conn
            .query_row(
                &format!("{REPO_SELECT} WHERE id = :id"),
                named_params! { ":id": id },
                row_to_repo,
            )
            .map(|r| enrich(r, self.config))
            .map_err(repo_not_found(id))
    }

    /// [`Self::get_by_id`] for many repos in one query: repo ID → repo. An unknown ID is absent.
    pub fn get_by_ids(&self, ids: &[&str]) -> Result<std::collections::HashMap<String, Repo>> {
        if ids.is_empty() {
            return Ok(std::collections::HashMap::new());
        }
        let placeholders = crate::db::sql_placeholders(ids.len());
        let repos = query_collect(
            self.conn,
            &format!("{REPO_SELECT} WHERE id IN ({placeholders})"),
            rusqlite::params_from_iter(ids.iter()),
            row_to_repo,
        )?;
        Ok(repos
            .into_iter()
            .map(|r| {
                let r = enrich(r, self.config);
                (r.id.clone(), r)
            })
            .collect())
    }

    pub fn get_by_slug(&self, slug: &str) -> Result<Repo> {
        self.conn
            .query_row(
                &format!("{REPO_SELECT} WHERE slug = :slug"),
                named_params! { ":slug": slug },
                row_to_repo,
            )
            .map(|r| enrich(r, self.config))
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

    /// Change a registered repo in place, keeping its `id` so its tickets, worktrees, runs
    /// and queue items stay attached (#3962). Each field of `upd` is optional; a field equal
    /// to the current value is ignored, and an update that changes nothing is refused.
    ///
    /// - `remote_url`: saved, and each GitHub issue source that pointed at the old
    ///   `owner/repo` is repointed. Refused when another registered repo has that remote.
    /// - `slug`: validated and refused when taken. Config keys that still name the old slug
    ///   are reported, not edited.
    /// - `local_path` / `workspace_dir`: the folders must already be at the new location.
    ///   The new main checkout must be the same repo. `worktrees.path` is rewritten by the
    ///   longest matching old prefix and `git worktree repair` relinks the worktrees. When
    ///   only the workspace moves and the main checkout sits inside it, the main checkout's
    ///   path follows it.
    ///
    /// `slug`, `local_path` and `workspace_dir` are refused while a workflow run or queue
    /// item of the repo is active. Every check runs before any write, and the writes happen
    /// in one transaction.
    pub fn update(&self, slug: &str, upd: &RepoUpdate) -> Result<RepoUpdateReport> {
        let repo = self.get_by_slug(slug)?;

        let new_remote = non_empty("remote_url", upd.remote_url.as_deref())?
            .filter(|u| *u != repo.remote_url)
            .map(str::to_string);
        let new_slug = non_empty("slug", upd.slug.as_deref())?
            .filter(|s| *s != repo.slug)
            .map(str::to_string);
        let mut new_local = non_empty("local_path", upd.local_path.as_deref())?
            .map(normalize_path)
            .transpose()?
            .filter(|p| *p != trim_trailing_slash(&repo.local_path));
        let new_ws = non_empty("workspace_dir", upd.workspace_dir.as_deref())?
            .map(normalize_path)
            .transpose()?
            .filter(|p| *p != trim_trailing_slash(&repo.workspace_dir));

        // The default main checkout `<ws>/main` moves with its workspace.
        let mut local_followed_ws = false;
        if let (Some(ws), None) = (&new_ws, &upd.local_path) {
            if let Ok(rel) = Path::new(&repo.local_path).strip_prefix(&repo.workspace_dir) {
                if !rel.as_os_str().is_empty() {
                    new_local = Some(Path::new(ws).join(rel).to_string_lossy().to_string());
                    local_followed_ws = true;
                }
            }
        }

        if new_remote.is_none() && new_slug.is_none() && new_local.is_none() && new_ws.is_none() {
            return Err(ConductorError::InvalidInput(format!(
                "nothing to change for repo {slug}: pass at least one of --remote-url, \
                 --slug, --local-path or --workspace with a value different from the current one"
            )));
        }

        // ── Checks: all before any write ──
        if new_slug.is_some() || new_local.is_some() || new_ws.is_some() {
            let active = active_work_for_repo(self.conn, &repo.id)?;
            if !active.is_empty() {
                return Err(ConductorError::InvalidInput(format!(
                    "repo {slug} is busy, so its slug and paths can't change now; wait for or \
                     cancel: {}. (--remote-url alone is allowed while it is busy.)",
                    active.join("; ")
                )));
            }
        }

        if let Some(s) = &new_slug {
            validate_slug(s)?;
            self.ensure_slug_free(s)?;
        }

        if let Some(url) = &new_remote {
            if let Some((owner, name)) = crate::github::parse_github_remote(url) {
                if let Some(other) = crate::tickets::find_other_repo_by_remote(
                    self.conn,
                    &owner,
                    &name,
                    Some(&repo.id),
                )? {
                    let other_slug = slug_by_id(self.conn, &other)?;
                    return Err(ConductorError::InvalidInput(format!(
                        "registered repo {other_slug} already has the remote {owner}/{name}; \
                         two repos can't share one remote"
                    )));
                }
            }
        }

        if let Some(ws) = &new_ws {
            if !Path::new(ws).is_dir() {
                return Err(ConductorError::InvalidInput(format!(
                    "--workspace {ws} is not a directory; move the workspace folder there first"
                )));
            }
        }

        let effective_remote = new_remote.as_deref().unwrap_or(&repo.remote_url);
        if let Some(lp) = &new_local {
            let flag = if local_followed_ws {
                "--local-path (the main checkout inside the moved workspace)"
            } else {
                "--local-path"
            };
            check_same_repo(flag, lp, effective_remote)?;
        }

        // ── Writes: one transaction ──
        let old_local = repo.local_path.clone();
        let old_ws = repo.workspace_dir.clone();
        let final_slug = new_slug.clone().unwrap_or_else(|| repo.slug.clone());
        let final_local = new_local.clone().unwrap_or_else(|| old_local.clone());
        let final_ws = new_ws.clone().unwrap_or_else(|| old_ws.clone());
        let final_remote = effective_remote.to_string();
        let paths_changed = new_local.is_some() || new_ws.is_some();

        let tx = self.conn.unchecked_transaction()?;
        tx.execute(
            "UPDATE repos SET slug = :slug, local_path = :local_path, remote_url = :remote_url, \
             workspace_dir = :workspace_dir WHERE id = :id",
            named_params! {
                ":slug": final_slug,
                ":local_path": final_local,
                ":remote_url": final_remote,
                ":workspace_dir": final_ws,
                ":id": repo.id,
            },
        )?;

        let mut sources_updated = 0usize;
        if new_remote.is_some() {
            if let (Some(old), Some(new)) = (
                crate::github::parse_github_remote(&repo.remote_url),
                crate::github::parse_github_remote(&final_remote),
            ) {
                sources_updated = crate::issue_source::retarget_github_sources(
                    &tx,
                    &repo.id,
                    (&old.0, &old.1),
                    (&new.0, &new.1),
                )?;
            }
        }

        // (old prefix, new prefix); unchanged ones are candidates too, so the longest
        // matching prefix decides.
        let prefixes = [
            (old_ws.as_str(), final_ws.as_str()),
            (old_local.as_str(), final_local.as_str()),
        ];
        let mut active_paths: Vec<String> = Vec::new();
        let mut worktrees_rewritten = 0usize;
        if paths_changed {
            let rows = query_collect(
                &tx,
                "SELECT id, path, status FROM worktrees WHERE repo_id = :repo_id ORDER BY created_at",
                named_params! { ":repo_id": repo.id },
                |row| {
                    Ok((
                        row.get::<_, String>("id")?,
                        row.get::<_, String>("path")?,
                        row.get::<_, String>("status")?,
                    ))
                },
            )?;
            for (id, path, status) in rows {
                let new_path =
                    rewrite_path_prefix(&path, &prefixes).unwrap_or_else(|| path.clone());
                if new_path != path {
                    tx.execute(
                        "UPDATE worktrees SET path = :path WHERE id = :id",
                        named_params! { ":path": new_path, ":id": id },
                    )?;
                    worktrees_rewritten += 1;
                }
                if status == "active" {
                    active_paths.push(new_path);
                }
            }
        }
        tx.commit()?;

        // ── After the commit: report and repair ──
        let mut missing_worktrees = Vec::new();
        let mut repair_warning = None;
        if paths_changed {
            let mut present = Vec::new();
            for p in active_paths {
                if Path::new(&p).exists() {
                    present.push(p);
                } else {
                    missing_worktrees.push(p);
                }
            }
            let mut cmd = crate::git::git_in(&final_local);
            cmd.args(["worktree", "repair"]).args(&present);
            if let Err(e) = crate::git::check_output(&mut cmd) {
                repair_warning = Some(format!(
                    "`git worktree repair` failed in {final_local}: {e}. The new paths are saved; \
                     run `git -C {final_local} worktree repair <worktree paths>` yourself."
                ));
            }
        }

        let stale_config_keys = if new_slug.is_some() {
            stale_slug_keys(self.config, &repo.slug)
        } else {
            Vec::new()
        };

        let changed = [
            (new_remote.is_some(), RepoField::RemoteUrl),
            (new_slug.is_some(), RepoField::Slug),
            (new_local.is_some(), RepoField::LocalPath),
            (new_ws.is_some(), RepoField::WorkspaceDir),
        ]
        .into_iter()
        .filter_map(|(is_changed, field)| is_changed.then_some(field))
        .collect();

        Ok(RepoUpdateReport {
            repo: self.get_by_id(&repo.id)?,
            old_slug: repo.slug,
            changed,
            sources_updated,
            worktrees_rewritten,
            missing_worktrees,
            repair_warning,
            stale_config_keys,
        })
    }
}

/// What an add of `arg` resolves to: the local checkout if `arg` is one, the remote and the name.
pub(crate) struct ResolvedAdd {
    pub checkout: Option<LocalCheckout>,
    pub remote_url: String,
    pub slug: String,
}

/// The one place the rules of an add's source and name live (`check_add` and
/// `register_checked_with` both call it): detect a local checkout, refuse `local_path` beside
/// one, derive and validate the name, and check it is free.
pub(crate) fn resolve_add(
    mgr: &RepoManager<'_>,
    slug: Option<&str>,
    arg: &str,
    local_path: Option<&str>,
) -> Result<ResolvedAdd> {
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
        .map_or_else(|| arg.to_string(), |c| c.remote_url.clone());
    let slug = slug
        .map(str::to_string)
        .unwrap_or_else(|| derive_slug_from_url(&remote_url));
    validate_slug(&slug)?;
    mgr.ensure_slug_free(&slug)?;
    Ok(ResolvedAdd {
        checkout,
        remote_url,
        slug,
    })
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

/// The fields [`RepoManager::update`] changes; `None` leaves a field as it is.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RepoUpdate {
    pub remote_url: Option<String>,
    pub slug: Option<String>,
    pub local_path: Option<String>,
    pub workspace_dir: Option<String>,
}

/// A field [`RepoManager::update`] can change.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(into = "&'static str")]
pub enum RepoField {
    RemoteUrl,
    Slug,
    LocalPath,
    WorkspaceDir,
}

impl From<RepoField> for &'static str {
    fn from(field: RepoField) -> Self {
        match field {
            RepoField::RemoteUrl => "remote_url",
            RepoField::Slug => "slug",
            RepoField::LocalPath => "local_path",
            RepoField::WorkspaceDir => "workspace_dir",
        }
    }
}

/// What [`RepoManager::update`] did.
#[derive(Debug, Clone, Serialize)]
pub struct RepoUpdateReport {
    /// The repo after the update.
    pub repo: Repo,
    pub old_slug: String,
    /// The fields that changed.
    pub changed: Vec<RepoField>,
    /// GitHub issue sources repointed at the new remote.
    pub sources_updated: usize,
    /// `worktrees.path` values rewritten to the new location.
    pub worktrees_rewritten: usize,
    /// Active worktrees whose folder isn't at its new path.
    pub missing_worktrees: Vec<String>,
    /// Why `git worktree repair` failed, when it did. The database is already updated.
    pub repair_warning: Option<String>,
    /// Keys in `~/.conductor/config.toml` that still name the old slug.
    pub stale_config_keys: Vec<String>,
}

impl RepoUpdateReport {
    /// The report as printed by `conductor repo update` and the MCP tool.
    pub fn lines(&self) -> Vec<String> {
        let names: Vec<&str> = self.changed.iter().map(|&f| f.into()).collect();
        let mut out = vec![format!(
            "Updated repo {}: {}",
            self.repo.slug,
            names.join(", ")
        )];
        if self.old_slug != self.repo.slug {
            out.push(format!("  slug: {} → {}", self.old_slug, self.repo.slug));
        }
        for &field in &self.changed {
            let value = match field {
                RepoField::RemoteUrl => redact_url_userinfo(&self.repo.remote_url),
                // Printed above, with the old value.
                RepoField::Slug => continue,
                RepoField::LocalPath => self.repo.local_path.clone(),
                RepoField::WorkspaceDir => self.repo.workspace_dir.clone(),
            };
            out.push(format!("  {}: {value}", <&str>::from(field)));
        }
        if self.changed.contains(&RepoField::RemoteUrl) {
            out.push(format!("Issue sources repointed: {}", self.sources_updated));
        }
        if self.changed.contains(&RepoField::LocalPath)
            || self.changed.contains(&RepoField::WorkspaceDir)
        {
            out.push(format!(
                "Worktree paths rewritten: {}",
                self.worktrees_rewritten
            ));
        }
        for p in &self.missing_worktrees {
            out.push(format!("Worktree folder not found at {p}"));
        }
        if let Some(w) = &self.repair_warning {
            out.push(format!("Warning: {w}"));
        }
        if self.old_slug != self.repo.slug {
            if !self.stale_config_keys.is_empty() {
                out.push(format!(
                    "These keys in ~/.conductor/config.toml still name {}; rename them yourself:",
                    self.old_slug
                ));
                for k in &self.stale_config_keys {
                    out.push(format!("  {k}"));
                }
            }
            if !self.changed.contains(&RepoField::WorkspaceDir) {
                out.push(format!(
                    "The workspace directory stays at {}; pass --workspace to move it.",
                    self.repo.workspace_dir
                ));
            }
        }
        out
    }
}

/// `value` when set; an empty or blank value is refused.
fn non_empty<'v>(field: &str, value: Option<&'v str>) -> Result<Option<&'v str>> {
    match value.map(str::trim) {
        Some("") => Err(ConductorError::InvalidInput(format!(
            "{field} can't be empty"
        ))),
        v => Ok(v),
    }
}

fn trim_trailing_slash(p: &str) -> String {
    let t = p.trim_end_matches('/');
    if t.is_empty() && p.starts_with('/') {
        "/".to_string()
    } else {
        t.to_string()
    }
}

/// Expand a leading `~`, make the path absolute against the cwd, and strip a trailing `/`.
/// Symlinks are kept, so the stored path is what the person typed.
fn normalize_path(p: &str) -> Result<String> {
    let expanded = crate::text_util::expand_tilde(p).map_err(ConductorError::InvalidInput)?;
    let abs = std::path::absolute(&expanded).map_err(|e| {
        ConductorError::InvalidInput(format!("can't make {p} an absolute path: {e}"))
    })?;
    Ok(trim_trailing_slash(&abs.to_string_lossy()))
}

/// Canonical form for comparing paths (macOS `/var` vs `/private/var`); the path itself
/// when it can't be canonicalized.
fn canonical(p: &Path) -> std::path::PathBuf {
    p.canonicalize().unwrap_or_else(|_| p.to_path_buf())
}

/// Refuse `path` unless it is the top level of a git checkout whose `origin` is `remote`.
fn check_same_repo(flag: &str, path: &str, remote: &str) -> Result<()> {
    let refuse = |why: String| ConductorError::InvalidInput(format!("{flag} {path}: {why}"));
    if !Path::new(path).is_dir() {
        return Err(refuse(
            "not a directory; move the checkout there first".to_string(),
        ));
    }
    let top = git_stdout(path, &["rev-parse", "--show-toplevel"])
        .map_err(|e| refuse(format!("not a git checkout ({e})")))?;
    if canonical(Path::new(&top)) != canonical(Path::new(path)) {
        return Err(refuse(format!(
            "not the top of a git checkout (its top level is {top})"
        )));
    }
    let origin = git_stdout(path, &["remote", "get-url", "origin"])
        .map_err(|e| refuse(format!("no `origin` remote ({e})")))?;
    if !same_remote(&origin, remote) {
        return Err(refuse(format!(
            "its origin is {}, but the repo's remote is {}; not the same repo",
            redact_url_userinfo(&origin),
            redact_url_userinfo(remote)
        )));
    }
    Ok(())
}

/// `url` without the `user:password@` of a `scheme://` URL, for messages and reports: a
/// remote can carry a token there. Other forms (`git@host:owner/repo`) are kept as they are.
fn redact_url_userinfo(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.to_string();
    };
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    match rest[..authority_end].rfind('@') {
        Some(at) => format!("{scheme}://{}", &rest[at + 1..]),
        None => url.to_string(),
    }
}

/// Two remote URLs name the same repo: the same GitHub `owner/repo` (ignoring case), or,
/// for other hosts, equal after trimming a trailing `/` and `.git`.
pub fn same_remote(a: &str, b: &str) -> bool {
    use crate::github::parse_github_remote;
    match (parse_github_remote(a), parse_github_remote(b)) {
        (Some((ao, ar)), Some((bo, br))) => {
            ao.eq_ignore_ascii_case(&bo) && ar.eq_ignore_ascii_case(&br)
        }
        _ => {
            let norm = |u: &str| {
                let u = u.trim().trim_end_matches('/');
                u.strip_suffix(".git").unwrap_or(u).to_string()
            };
            norm(a) == norm(b)
        }
    }
}

/// `path` with its longest matching old prefix (compared on path components) replaced by
/// the new one; `None` when no prefix matches.
fn rewrite_path_prefix(path: &str, prefixes: &[(&str, &str)]) -> Option<String> {
    prefixes
        .iter()
        .filter_map(|(old, new)| {
            Path::new(path)
                .strip_prefix(old)
                .ok()
                .map(|rest| (Path::new(old).components().count(), new, rest))
        })
        .max_by_key(|(len, _, _)| *len)
        .map(|(_, new, rest)| {
            if rest.as_os_str().is_empty() {
                new.to_string()
            } else {
                Path::new(new).join(rest).to_string_lossy().to_string()
            }
        })
}

/// A workflow run of a repo that hasn't ended, from [`unfinished_workflow_runs`].
pub(crate) struct UnfinishedRun {
    pub id: String,
    pub workflow_name: String,
    pub status: String,
    /// Someone asked the run to pause.
    pub paused: bool,
}

/// The workflow runs in `scope` that haven't ended (`WorkflowRunStatus::active_strings()`),
/// oldest first: those of the repo or of one of its worktrees, or those of one worktree. The one
/// definition of an unfinished run for the in-flight error and for the blockers of a removal.
pub(crate) fn unfinished_workflow_runs(
    conn: &Connection,
    scope: BlockerScope<'_>,
) -> Result<Vec<UnfinishedRun>> {
    let statuses = crate::workflow::WorkflowRunStatus::active_strings();
    let numbered = (0..statuses.len())
        .map(|i| format!("?{}", i + 2))
        .collect::<Vec<_>>()
        .join(", ");
    let (filter, id) = match scope {
        BlockerScope::Repo(id) => (
            "(repo_id = ?1 OR worktree_id IN (SELECT id FROM worktrees WHERE repo_id = ?1))",
            id,
        ),
        BlockerScope::Worktree(id) => ("worktree_id = ?1", id),
    };
    let mut params: Vec<&str> = vec![id];
    params.extend(statuses.iter().copied());
    let sql = format!(
        "SELECT id, workflow_name, status, pause_requested_by IS NOT NULL FROM workflow_runs \
         WHERE {filter} AND +status IN ({numbered}) ORDER BY started_at"
    );
    query_collect(
        conn,
        &sql,
        rusqlite::params_from_iter(params.iter()),
        |row| {
            Ok(UnfinishedRun {
                id: row.get(0)?,
                workflow_name: row.get(1)?,
                status: row.get(2)?,
                paused: row.get(3)?,
            })
        },
    )
}

/// The workflow runs and queue items of `repo_id` that are in flight, labelled for an error.
fn active_work_for_repo(conn: &Connection, repo_id: &str) -> Result<Vec<String>> {
    let mut out: Vec<String> = unfinished_workflow_runs(conn, BlockerScope::Repo(repo_id))?
        .into_iter()
        .map(|run| {
            format!(
                "workflow run {} ({}, {})",
                run.id, run.workflow_name, run.status
            )
        })
        .collect();

    out.extend(
        crate::queue::list_live_items(conn)?
            .iter()
            .filter(|item| item.repo_id == repo_id && item.state.is_active())
            .map(|item| format!("queue item {} ({})", item.label(), item.state)),
    );
    Ok(out)
}

/// The `~/.conductor/config.toml` keys that name the repo slug `old`: `[repos.<old>]` and
/// each `[[notify.hooks]]` filtered on `repo = "<old>"`.
fn stale_slug_keys(config: &Config, old: &str) -> Vec<String> {
    let mut keys = Vec::new();
    if config.repos.contains_key(old) {
        keys.push(format!("[repos.{old}]"));
    }
    for hook in &config.notify.hooks {
        if hook.repo.as_deref() == Some(old) {
            keys.push(format!(
                "[[notify.hooks]] on = \"{}\" repo = \"{old}\"",
                hook.on
            ));
        }
    }
    keys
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

/// Read the newly registered repo `slug`'s visibility through `source` and cache it (`repo
/// register`, CLI and MCP alike). Production passes
/// [`GhVisibility::default_cache`](crate::private_names::GhVisibility::default_cache); tests pass
/// [`FixedVisibility`](crate::private_names::FixedVisibility). Best effort for the caller: an
/// unread visibility is fetched at the next check.
pub(crate) fn refresh_on_register(
    conn: &Connection,
    config: &Config,
    slug: &str,
    source: &dyn VisibilitySource,
) -> Result<RegisterRefresh> {
    let repo = RepoManager::new(conn, config).get_by_slug(slug)?;
    let Some((owner, name)) = crate::github::parse_github_remote(&repo.remote_url) else {
        return Ok(RegisterRefresh::NoGithubRemote);
    };
    Ok(RegisterRefresh::Refreshed(source.refresh(&owner, &name)))
}

/// The line to show a person after `repo register` (CLI and MCP alike), or `None` when the
/// visibility was read. A failed refresh is reported too, with the `note: ` prefix included, so
/// the two callers print the same text.
pub(crate) fn register_visibility_note(
    conn: &Connection,
    config: &Config,
    slug: &str,
    source: &dyn VisibilitySource,
) -> Option<String> {
    let note = match refresh_on_register(conn, config, slug, source) {
        Ok(r) => r.note(slug)?,
        Err(e) => format!("could not read {slug}'s visibility: {e}"),
    };
    Some(format!("note: {note}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::private_names::{FixedVisibility, RepoVisibility};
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
        assert!(
            matches!(err, ConductorError::RepoAlreadyExists { slug, remote: None, .. } if slug == "dup-repo")
        );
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

        remove_repo(&conn, "del-repo", &FixedVisibility::default()).unwrap();
        let err = mgr.get_by_slug("del-repo").unwrap_err();
        assert!(matches!(err, ConductorError::RepoNotFound { .. }));
    }

    /// Unregistering refuses while a ticket of the repo is queued (#4586); a finished item goes
    /// with the repo. The queue has its own tables, so the repo's items don't go with its tickets
    /// by themselves.
    #[test]
    fn unregistering_refuses_while_a_ticket_is_queued_and_takes_a_finished_item_with_it() {
        use runkon_queue::QueueStore as _;

        let conn = crate::test_helpers::create_test_conn();
        let queued = crate::queue::insert_item(&conn, "r1", "1");
        let kept = crate::queue::insert_item(&conn, "r2", "2");
        let store_ids = || -> Vec<String> {
            let stores = crate::queue::store::Stores::on(&conn).unwrap();
            let mut ids: Vec<String> = stores
                .queue
                .list()
                .unwrap()
                .iter()
                .map(|i| i.id.to_string())
                .collect();
            ids.sort();
            ids
        };
        let mut both = vec![queued.clone(), kept.clone()];
        both.sort();

        let e = remove_repo(&conn, "repo-r1", &FixedVisibility::default()).unwrap_err();
        assert!(matches!(e, ConductorError::RepoInUse(_)), "{e}");
        assert_eq!(store_ids(), both);

        crate::queue::edit_item(&conn, &queued, |i| {
            i.state = crate::queue::QueueState::Merged;
        })
        .unwrap();
        remove_repo(&conn, "repo-r1", &FixedVisibility::default()).unwrap();

        // From the store: the queue leaves out an item whose ticket is gone.
        assert_eq!(store_ids(), [kept]);
    }

    #[test]
    fn a_failed_queue_cleanup_does_not_fail_the_unregister() {
        let conn = crate::test_helpers::create_test_conn();
        let item = crate::queue::insert_item(&conn, "r1", "1");
        // A finished item, which doesn't keep the repo from going.
        crate::queue::edit_item(&conn, &item, |i| {
            i.state = crate::queue::QueueState::Merged;
        })
        .unwrap();
        conn.execute_batch(
            "CREATE TRIGGER keep_items BEFORE DELETE ON runkon_queue_items \
             BEGIN SELECT RAISE(ABORT, 'kept'); END",
        )
        .unwrap();
        let config = Config::default();
        let mgr = RepoManager::new(&conn, &config);

        remove_repo(&conn, "repo-r1", &FixedVisibility::default()).unwrap();

        assert!(matches!(
            mgr.get_by_slug("repo-r1"),
            Err(ConductorError::RepoNotFound { .. })
        ));
    }

    #[test]
    fn a_repo_is_removed_by_its_id_as_by_its_slug() {
        let conn = setup_db();
        let config = Config::default();
        let repo = RepoManager::new(&conn, &config)
            .register(
                "by-id",
                "/tmp/by-id",
                "https://example.com/a/by-id.git",
                None,
            )
            .unwrap();
        let removed =
            remove_repo(&conn, RepoKey::Id(&repo.id), &FixedVisibility::default()).unwrap();
        assert_eq!(
            (removed.repo_id, removed.slug),
            (repo.id.clone(), repo.slug)
        );
        let err =
            remove_repo(&conn, RepoKey::Id(&repo.id), &FixedVisibility::default()).unwrap_err();
        assert!(matches!(err, ConductorError::RepoNotFound { .. }));
    }

    #[test]
    fn test_unregister_not_found() {
        let conn = setup_db();
        let err = remove_repo(&conn, "ghost", &FixedVisibility::default()).unwrap_err();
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
                // An ended session: one that hasn't ended keeps the repo (#4586).
                status: "completed",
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

        remove_repo(&conn, "my-repo", &FixedVisibility::default()).unwrap();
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
    fn test_find_by_github_ignores_case_and_url_form() {
        let conn = crate::test_helpers::create_test_conn();
        let config = Config::default();
        crate::test_helpers::insert_test_repo(&conn, "r1", "alpha", "/tmp/alpha");
        conn.execute(
            "UPDATE repos SET remote_url = 'git@github.com:Acme/Alpha.git' WHERE id = 'r1'",
            [],
        )
        .unwrap();
        let mgr = RepoManager::new(&conn, &config);
        let find = |name: &str| mgr.find_by_github(name).unwrap().map(|r| r.id);
        assert_eq!(find("acme/alpha").as_deref(), Some("r1"));
        assert_eq!(find("acme/other"), None);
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

    // ── update (#3962) ────────────────────────────────────────────────

    fn upd() -> RepoUpdate {
        RepoUpdate::default()
    }

    fn add_github_source(conn: &Connection, id: &str, repo_id: &str, owner: &str, name: &str) {
        conn.execute(
            "INSERT INTO repo_issue_sources (id, repo_id, source_type, config_json) \
             VALUES (?1, ?2, 'github', ?3)",
            rusqlite::params![
                id,
                repo_id,
                serde_json::json!({ "owner": owner, "repo": name }).to_string()
            ],
        )
        .unwrap();
    }

    fn source_config(conn: &Connection, id: &str) -> serde_json::Value {
        let json: String = conn
            .query_row(
                "SELECT config_json FROM repo_issue_sources WHERE id = ?1",
                [id],
                |r| r.get(0),
            )
            .unwrap();
        serde_json::from_str(&json).unwrap()
    }

    fn count_for_repo(conn: &Connection, table: &str, repo_id: &str) -> i64 {
        conn.query_row(
            &format!("SELECT COUNT(*) FROM {table} WHERE repo_id = ?1"),
            [repo_id],
            |r| r.get(0),
        )
        .unwrap()
    }

    #[test]
    fn update_remote_url_keeps_id_and_retargets_matching_github_source() {
        let conn = crate::test_helpers::setup_db();
        crate::test_helpers::insert_test_repo(&conn, "r2", "other", "/tmp/other");
        conn.execute(
            "UPDATE repos SET remote_url = 'https://github.com/acme/other.git' WHERE id = 'r2'",
            [],
        )
        .unwrap();
        add_github_source(&conn, "s1", "r1", "Test", "Repo");
        add_github_source(&conn, "s2", "r2", "test", "repo");
        let config = Config::default();
        let mgr = RepoManager::new(&conn, &config);

        let report = mgr
            .update(
                "test-repo",
                &RepoUpdate {
                    remote_url: Some("https://github.com/test/renamed.git".into()),
                    ..upd()
                },
            )
            .unwrap();

        assert_eq!(report.repo.id, "r1");
        assert_eq!(
            report.repo.remote_url,
            "https://github.com/test/renamed.git"
        );
        assert_eq!(report.changed, vec![RepoField::RemoteUrl]);
        assert_eq!(report.sources_updated, 1);
        assert_eq!(source_config(&conn, "s1")["repo"], "renamed");
        assert_eq!(source_config(&conn, "s1")["owner"], "test");
        assert_eq!(
            source_config(&conn, "s2")["repo"],
            "repo",
            "other repo's source"
        );
        assert!(report.stale_config_keys.is_empty());
    }

    #[test]
    fn update_remote_url_refused_when_another_repo_has_it() {
        let conn = crate::test_helpers::setup_db();
        crate::test_helpers::insert_test_repo(&conn, "r2", "other", "/tmp/other");
        conn.execute(
            "UPDATE repos SET remote_url = 'https://github.com/acme/other.git' WHERE id = 'r2'",
            [],
        )
        .unwrap();
        let config = Config::default();
        let e = RepoManager::new(&conn, &config)
            .update(
                "test-repo",
                &RepoUpdate {
                    remote_url: Some("git@github.com:Acme/Other.git".into()),
                    ..upd()
                },
            )
            .unwrap_err();
        assert!(e.to_string().contains("other already has"), "{e}");
        assert_eq!(slug_by_id(&conn, "r1").unwrap(), "test-repo");
    }

    #[test]
    fn update_slug_keeps_children_attached() {
        let conn = crate::test_helpers::setup_db();
        let syncer = crate::tickets::TicketSyncer::new(&conn);
        syncer
            .upsert_tickets("r1", &[crate::test_helpers::make_ticket("7", "t")])
            .unwrap();
        crate::test_helpers::insert_test_wf_run(&conn, "run1", "ticket-to-pr", "completed", None);
        conn.execute(
            "UPDATE workflow_runs SET repo_id = 'r1', worktree_id = 'w1' WHERE id = 'run1'",
            [],
        )
        .unwrap();
        let config = Config::default();
        let mgr = RepoManager::new(&conn, &config);
        let repo = mgr.get_by_id("r1").unwrap();
        let ticket = syncer.get_by_source_id("r1", "7").unwrap();
        crate::queue::add_items(&conn, &repo, &[ticket], "main", "ticket-to-pr").unwrap();

        let report = mgr
            .update(
                "test-repo",
                &RepoUpdate {
                    slug: Some("renamed".into()),
                    ..upd()
                },
            )
            .unwrap();

        assert_eq!(report.old_slug, "test-repo");
        assert_eq!(mgr.get_by_slug("renamed").unwrap().id, "r1");
        assert!(mgr.get_by_slug("test-repo").is_err());
        for table in ["tickets", "worktrees", "workflow_runs"] {
            assert_eq!(count_for_repo(&conn, table, "r1"), 1, "{table}");
        }
        let items = crate::queue::list_items(&conn).unwrap();
        assert_eq!(items.iter().filter(|i| i.repo_id == "r1").count(), 1);
        let lines = report.lines().join("\n");
        assert!(lines.contains("test-repo → renamed"), "{lines}");
        assert!(lines.contains("workspace directory stays"), "{lines}");
    }

    #[test]
    fn update_slug_refused_when_taken_or_invalid() {
        let conn = crate::test_helpers::setup_db();
        crate::test_helpers::insert_test_repo(&conn, "r2", "other", "/tmp/other");
        let config = Config::default();
        let mgr = RepoManager::new(&conn, &config);
        let slug = |s: &str| RepoUpdate {
            slug: Some(s.into()),
            ..upd()
        };

        let e = mgr.update("test-repo", &slug("other")).unwrap_err();
        assert!(matches!(e, ConductorError::RepoAlreadyExists { .. }), "{e}");
        let e = mgr.update("test-repo", &slug("a/b")).unwrap_err();
        assert!(e.to_string().contains("invalid repo slug"), "{e}");
        assert_eq!(slug_by_id(&conn, "r1").unwrap(), "test-repo");
    }

    #[test]
    fn update_slug_lists_stale_config_keys() {
        let conn = crate::test_helpers::setup_db();
        let mut config = Config::default();
        config.repos.insert(
            "test-repo".into(),
            crate::config::RepoUserSettings::default(),
        );
        config.repos.insert(
            "unrelated".into(),
            crate::config::RepoUserSettings::default(),
        );
        config.notify.hooks.push(crate::config::HookConfig {
            on: "*".into(),
            repo: Some("test-repo".into()),
            ..Default::default()
        });
        config.notify.hooks.push(crate::config::HookConfig {
            on: "gate.waiting".into(),
            repo: Some("unrelated".into()),
            ..Default::default()
        });

        let report = RepoManager::new(&conn, &config)
            .update(
                "test-repo",
                &RepoUpdate {
                    slug: Some("renamed".into()),
                    ..upd()
                },
            )
            .unwrap();
        assert_eq!(
            report.stale_config_keys,
            vec![
                "[repos.test-repo]".to_string(),
                "[[notify.hooks]] on = \"*\" repo = \"test-repo\"".to_string(),
            ]
        );
        let lines = report.lines().join("\n");
        assert!(lines.contains("still name test-repo"), "{lines}");
    }

    #[test]
    fn update_refused_while_workflow_run_active() {
        let conn = crate::test_helpers::setup_db();
        crate::test_helpers::insert_test_wf_run(&conn, "run1", "ticket-to-pr", "running", None);
        // Linked only through the repo's worktree.
        conn.execute(
            "UPDATE workflow_runs SET worktree_id = 'w1' WHERE id = 'run1'",
            [],
        )
        .unwrap();
        let config = Config::default();
        let mgr = RepoManager::new(&conn, &config);

        for u in [
            RepoUpdate {
                slug: Some("renamed".into()),
                ..upd()
            },
            RepoUpdate {
                workspace_dir: Some("/tmp/nonexistent-3962-ws".into()),
                ..upd()
            },
        ] {
            let e = mgr.update("test-repo", &u).unwrap_err();
            assert!(
                e.to_string()
                    .contains("workflow run run1 (ticket-to-pr, running)"),
                "{e}"
            );
        }
        assert_eq!(slug_by_id(&conn, "r1").unwrap(), "test-repo");

        // --remote-url alone is allowed while busy.
        mgr.update(
            "test-repo",
            &RepoUpdate {
                remote_url: Some("https://github.com/test/renamed.git".into()),
                ..upd()
            },
        )
        .unwrap();
    }

    #[test]
    fn update_refused_while_queue_item_active() {
        let conn = crate::test_helpers::setup_db();
        crate::test_helpers::insert_test_wf_run(&conn, "done", "ticket-to-pr", "completed", None);
        crate::test_helpers::seed_full_queue(&conn, "r1", "done");
        let config = Config::default();
        let e = RepoManager::new(&conn, &config)
            .update(
                "test-repo",
                &RepoUpdate {
                    slug: Some("renamed".into()),
                    ..upd()
                },
            )
            .unwrap_err();
        let msg = e.to_string();
        assert!(msg.contains("queue item test-repo#901 (gated)"), "{msg}");
        assert!(msg.contains("queue item test-repo#902 (running)"), "{msg}");
        assert!(!msg.contains("workflow run done"), "{msg}");
    }

    #[test]
    fn update_nothing_to_change_errors() {
        let conn = crate::test_helpers::setup_db();
        let config = Config::default();
        let mgr = RepoManager::new(&conn, &config);
        for u in [
            upd(),
            RepoUpdate {
                slug: Some("test-repo".into()),
                local_path: Some("/tmp/repo/".into()),
                ..upd()
            },
        ] {
            let e = mgr.update("test-repo", &u).unwrap_err();
            assert!(e.to_string().contains("nothing to change"), "{e}");
        }
        let e = mgr
            .update(
                "test-repo",
                &RepoUpdate {
                    slug: Some("  ".into()),
                    ..upd()
                },
            )
            .unwrap_err();
        assert!(e.to_string().contains("can't be empty"), "{e}");
    }

    #[test]
    fn rewrite_path_prefix_longest_component_match_wins() {
        let prefixes = [
            ("/ws/proj", "/new/proj"),
            ("/ws/proj/main", "/elsewhere/main"),
        ];
        assert_eq!(
            rewrite_path_prefix("/ws/proj/feat-a", &prefixes).as_deref(),
            Some("/new/proj/feat-a")
        );
        assert_eq!(
            rewrite_path_prefix("/ws/proj/main/sub", &prefixes).as_deref(),
            Some("/elsewhere/main/sub")
        );
        assert_eq!(
            rewrite_path_prefix("/ws/proj", &prefixes).as_deref(),
            Some("/new/proj")
        );
        // A string prefix that isn't a path-component prefix doesn't match.
        assert_eq!(rewrite_path_prefix("/ws/project-b/x", &prefixes), None);
    }

    const MOVE_URL: &str = "https://github.com/acme/proj.git";

    /// `<tmp>/old/main` (a checkout of MOVE_URL with one commit) with linked worktrees
    /// `<tmp>/old/<name>`, registered as `proj` (workspace `<tmp>/old`) with a worktree row
    /// per name. Returns the canonical temp root.
    fn moved_repo_fixture(
        dir: &tempfile::TempDir,
        conn: &Connection,
        config: &Config,
        worktrees: &[&str],
    ) -> std::path::PathBuf {
        let tmp = dir.path().canonicalize().unwrap();
        let old = tmp.join("old");
        let main = old.join("main");
        std::fs::create_dir_all(&main).unwrap();
        checkout_with_origin(&main, MOVE_URL);
        git_fixture(&main, &["commit", "-q", "--allow-empty", "-m", "init"]);
        let repo = RepoManager::new(conn, config)
            .register(
                "proj",
                main.to_str().unwrap(),
                MOVE_URL,
                Some(old.to_str().unwrap()),
            )
            .unwrap();
        for name in worktrees {
            let wt = old.join(name);
            git_fixture(
                &main,
                &["worktree", "add", "-q", "-b", name, wt.to_str().unwrap()],
            );
            crate::test_helpers::insert_test_worktree(
                conn,
                &format!("wt-{name}"),
                &repo.id,
                name,
                wt.to_str().unwrap(),
            );
        }
        tmp
    }

    fn worktree_path(conn: &Connection, id: &str) -> String {
        conn.query_row("SELECT path FROM worktrees WHERE id = ?1", [id], |r| {
            r.get(0)
        })
        .unwrap()
    }

    #[test]
    fn update_moves_checkout_and_workspace_with_worktree() {
        let dir = tempfile::tempdir().unwrap();
        let conn = setup_db();
        let config = config_in(dir.path());
        let tmp = moved_repo_fixture(&dir, &conn, &config, &["a"]);
        let new = tmp.join("new");
        std::fs::rename(tmp.join("old"), &new).unwrap();

        let report = RepoManager::new(&conn, &config)
            .update(
                "proj",
                &RepoUpdate {
                    local_path: Some(new.join("main").to_string_lossy().to_string()),
                    workspace_dir: Some(format!("{}/", new.display())),
                    ..upd()
                },
            )
            .unwrap();

        let new_a = new.join("a");
        assert_eq!(report.repo.local_path, new.join("main").to_str().unwrap());
        assert_eq!(report.repo.workspace_dir, new.to_str().unwrap());
        assert_eq!(report.worktrees_rewritten, 1);
        assert_eq!(worktree_path(&conn, "wt-a"), new_a.to_str().unwrap());
        assert!(report.missing_worktrees.is_empty());
        assert_eq!(report.repair_warning, None);

        // The links are repaired in both directions.
        git_fixture(&new_a, &["status", "-s"]);
        let list = git_stdout(
            new.join("main").to_str().unwrap(),
            &["worktree", "list", "--porcelain"],
        )
        .unwrap();
        assert!(
            list.contains(&format!("worktree {}", new_a.display())),
            "{list}"
        );
        assert!(!list.contains("prunable"), "{list}");
    }

    #[test]
    fn update_workspace_only_moves_main_and_reports_missing_worktree() {
        let dir = tempfile::tempdir().unwrap();
        let conn = setup_db();
        let config = config_in(dir.path());
        let tmp = moved_repo_fixture(&dir, &conn, &config, &["a", "b"]);
        let new = tmp.join("new");
        std::fs::rename(tmp.join("old"), &new).unwrap();
        std::fs::rename(new.join("b"), tmp.join("b-elsewhere")).unwrap();

        let report = RepoManager::new(&conn, &config)
            .update(
                "proj",
                &RepoUpdate {
                    workspace_dir: Some(new.to_string_lossy().to_string()),
                    ..upd()
                },
            )
            .unwrap();

        assert_eq!(
            report.changed,
            vec![RepoField::LocalPath, RepoField::WorkspaceDir]
        );
        assert_eq!(report.repo.local_path, new.join("main").to_str().unwrap());
        assert_eq!(report.worktrees_rewritten, 2);
        assert_eq!(
            report.missing_worktrees,
            vec![new.join("b").to_string_lossy().to_string()]
        );
        let lines = report.lines().join("\n");
        assert!(lines.contains("Worktree folder not found at"), "{lines}");
        git_fixture(&new.join("a"), &["status", "-s"]);
    }

    #[test]
    fn update_local_path_refuses_other_repo_or_subdir() {
        let dir = tempfile::tempdir().unwrap();
        let conn = setup_db();
        let config = config_in(dir.path());
        let tmp = moved_repo_fixture(&dir, &conn, &config, &[]);
        let mgr = RepoManager::new(&conn, &config);
        let local = |p: &Path| RepoUpdate {
            local_path: Some(p.to_string_lossy().to_string()),
            ..upd()
        };

        let other = tmp.join("other");
        std::fs::create_dir_all(&other).unwrap();
        checkout_with_origin(&other, "https://github.com/acme/different.git");
        let e = mgr.update("proj", &local(&other)).unwrap_err();
        assert!(e.to_string().contains("not the same repo"), "{e}");

        let sub = tmp.join("old/main/sub");
        std::fs::create_dir_all(&sub).unwrap();
        let e = mgr.update("proj", &local(&sub)).unwrap_err();
        assert!(e.to_string().contains("not the top"), "{e}");

        let e = mgr.update("proj", &local(&tmp.join("absent"))).unwrap_err();
        assert!(e.to_string().contains("not a directory"), "{e}");

        let repo = mgr.get_by_slug("proj").unwrap();
        assert_eq!(repo.local_path, tmp.join("old/main").to_str().unwrap());
    }

    #[test]
    fn update_local_path_alone_relinks_worktrees() {
        let dir = tempfile::tempdir().unwrap();
        let conn = setup_db();
        let config = config_in(dir.path());
        let tmp = moved_repo_fixture(&dir, &conn, &config, &["a"]);
        let new_main = tmp.join("moved-main");
        std::fs::rename(tmp.join("old/main"), &new_main).unwrap();

        let report = RepoManager::new(&conn, &config)
            .update(
                "proj",
                &RepoUpdate {
                    local_path: Some(new_main.to_string_lossy().to_string()),
                    ..upd()
                },
            )
            .unwrap();

        let a = tmp.join("old/a");
        assert_eq!(report.changed, vec![RepoField::LocalPath]);
        assert_eq!(report.repo.local_path, new_main.to_str().unwrap());
        assert_eq!(report.repo.workspace_dir, tmp.join("old").to_str().unwrap());
        assert_eq!(report.worktrees_rewritten, 0);
        assert_eq!(worktree_path(&conn, "wt-a"), a.to_str().unwrap());
        assert!(report.missing_worktrees.is_empty());
        assert_eq!(report.repair_warning, None);
        git_fixture(&a, &["status", "-s"]);
    }

    #[test]
    fn update_remote_url_and_local_path_checks_origin_against_new_remote() {
        let dir = tempfile::tempdir().unwrap();
        let conn = setup_db();
        let config = config_in(dir.path());
        let tmp = moved_repo_fixture(&dir, &conn, &config, &[]);
        let new_main = tmp.join("moved-main");
        std::fs::rename(tmp.join("old/main"), &new_main).unwrap();
        let new_url = "https://github.com/acme/renamed.git";
        git_fixture(&new_main, &["remote", "set-url", "origin", new_url]);

        let report = RepoManager::new(&conn, &config)
            .update(
                "proj",
                &RepoUpdate {
                    remote_url: Some(new_url.into()),
                    local_path: Some(new_main.to_string_lossy().to_string()),
                    ..upd()
                },
            )
            .unwrap();

        assert_eq!(
            report.changed,
            vec![RepoField::RemoteUrl, RepoField::LocalPath]
        );
        assert_eq!(report.repo.remote_url, new_url);
        assert_eq!(report.repo.local_path, new_main.to_str().unwrap());
    }

    #[test]
    fn same_remote_non_github_ignores_only_git_suffix_and_trailing_slash() {
        let base = "https://example.com/acme/proj";
        for other in [
            "https://example.com/acme/proj.git",
            "https://example.com/acme/proj/",
            "https://example.com/acme/proj.git/",
        ] {
            assert!(same_remote(base, other), "{other}");
        }
        assert!(!same_remote(base, "https://example.com/acme/other.git"));
    }

    #[test]
    fn redact_url_userinfo_strips_only_scheme_url_credentials() {
        for (url, want) in [
            (
                "https://x-access-token:tok@github.com/o/r.git",
                "https://github.com/o/r.git",
            ),
            ("https://tok@example.com", "https://example.com"),
            ("https://u:p@ss@example.com/o/r", "https://example.com/o/r"),
            ("https://example.com/o/r@v1", "https://example.com/o/r@v1"),
            ("git@github.com:o/r.git", "git@github.com:o/r.git"),
        ] {
            assert_eq!(redact_url_userinfo(url), want, "{url}");
        }
    }

    #[test]
    fn update_never_echoes_url_credentials() {
        let dir = tempfile::tempdir().unwrap();
        let conn = setup_db();
        let config = config_in(dir.path());
        let tmp = moved_repo_fixture(&dir, &conn, &config, &[]);
        let mgr = RepoManager::new(&conn, &config);
        let other = tmp.join("other");
        std::fs::create_dir_all(&other).unwrap();
        checkout_with_origin(
            &other,
            "https://x-access-token:origin-secret@github.com/acme/different.git",
        );
        let remote = "https://x-access-token:remote-secret@github.com/acme/renamed.git";

        let e = mgr
            .update(
                "proj",
                &RepoUpdate {
                    remote_url: Some(remote.into()),
                    local_path: Some(other.to_string_lossy().to_string()),
                    ..upd()
                },
            )
            .unwrap_err()
            .to_string();
        assert!(e.contains("https://github.com/acme/different.git"), "{e}");
        assert!(e.contains("https://github.com/acme/renamed.git"), "{e}");
        assert!(!e.contains("secret"), "{e}");

        let lines = mgr
            .update(
                "proj",
                &RepoUpdate {
                    remote_url: Some(remote.into()),
                    ..upd()
                },
            )
            .unwrap()
            .lines()
            .join("\n");
        assert!(
            lines.contains("remote_url: https://github.com/acme/renamed.git"),
            "{lines}"
        );
        assert!(!lines.contains("secret"), "{lines}");
    }

    #[test]
    fn refresh_on_register_reads_through_the_source() {
        let conn = crate::test_helpers::create_test_conn();
        let config = Config::default();
        RepoManager::new(&conn, &config)
            .register("sec", "/tmp/s", "https://github.com/acme/sec.git", None)
            .unwrap();
        let src = FixedVisibility::default().with("acme/sec", RepoVisibility::Private);
        let got = refresh_on_register(&conn, &config, "sec", &src).unwrap();
        assert_eq!(got, RegisterRefresh::Refreshed(RepoVisibility::Private));
        assert_eq!(got.note("sec"), None);
        let unknown = refresh_on_register(&conn, &config, "sec", &FixedVisibility::default());
        let note = unknown.unwrap().note("sec").unwrap();
        assert!(note.contains("sec"), "{note}");
    }

    #[test]
    fn register_visibility_note_reports_unknown_and_errors() {
        let conn = crate::test_helpers::create_test_conn();
        let config = Config::default();
        RepoManager::new(&conn, &config)
            .register("sec", "/tmp/s", "https://github.com/acme/sec.git", None)
            .unwrap();
        let known = FixedVisibility::default().with("acme/sec", RepoVisibility::Private);
        assert_eq!(
            register_visibility_note(&conn, &config, "sec", &known),
            None
        );
        let note =
            register_visibility_note(&conn, &config, "sec", &FixedVisibility::default()).unwrap();
        assert!(note.starts_with("note: ") && note.contains("sec"), "{note}");
        let err =
            register_visibility_note(&conn, &config, "nope", &FixedVisibility::default()).unwrap();
        assert!(
            err.starts_with("note: could not read nope's visibility"),
            "{err}"
        );
    }

    #[test]
    fn refresh_on_register_non_github_remote() {
        let conn = crate::test_helpers::create_test_conn();
        let config = Config::default();
        RepoManager::new(&conn, &config)
            .register("local", "/tmp/l", "https://example.com/x/y.git", None)
            .unwrap();
        assert_eq!(
            refresh_on_register(&conn, &config, "local", &FixedVisibility::default()).unwrap(),
            RegisterRefresh::NoGithubRemote
        );
    }
}
