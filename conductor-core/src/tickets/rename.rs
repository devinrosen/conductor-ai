//! Heal a GitHub repo rename at the start of a full ticket sync (#3959).
//!
//! GitHub reports dependency links under the repo's current `owner/repo`, and
//! [`find_repo_by_remote`] matches them against the saved `repos.remote_url`. After a rename
//! the saved name is stale, so same-repo links are dropped. This looks up the current name
//! and, when it changed, rewrites the remote URL and the issue sources that pointed at the
//! old name. Nothing else about the repo changes: not its id, slug, paths or any other row.

use rusqlite::Connection;
use tracing::{debug, info, warn};

use crate::error::Result;
use crate::github::{parse_github_remote, rewrite_github_remote};
use crate::issue_source::IssueSourceManager;
use crate::repo;

use super::syncer::find_repo_by_remote;

/// What [`heal_github_rename_with`] found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RenameCheck {
    /// The remote isn't a GitHub URL, or the repo has issue sources and none is GitHub.
    NotGitHub,
    /// GitHub reports the saved name (ignoring case).
    Unchanged,
    /// The lookup failed; nothing changed.
    LookupFailed(String),
    /// Another registered repo already has the new name; nothing changed.
    Conflict {
        other_slug: String,
        new_name: String,
    },
    /// The remote URL (and `sources_updated` GitHub issue sources) now carry the new name.
    Renamed {
        old: (String, String),
        new: (String, String),
        remote_url: String,
        sources_updated: usize,
    },
}

impl RenameCheck {
    /// The repo's remote URL after the check: the new one when renamed, else `current`.
    pub fn remote_url(&self, current: &str) -> String {
        match self {
            RenameCheck::Renamed { remote_url, .. } => remote_url.clone(),
            _ => current.to_string(),
        }
    }
}

/// Look up the repo's current name with `gh api`, heal a rename, and return the remote URL
/// to sync with: the new one when renamed, else `remote_url`. A failed check is logged and
/// never stops a sync.
pub fn heal_github_rename_or_keep(
    conn: &Connection,
    repo_id: &str,
    repo_slug: &str,
    remote_url: &str,
    token: Option<&str>,
) -> String {
    let check = heal_github_rename_with(conn, repo_id, repo_slug, remote_url, |o, r| {
        crate::github::fetch_repo_full_name(o, r, token)
    });
    match check {
        Ok(check) => check.remote_url(remote_url),
        Err(e) => {
            warn!("repo {repo_slug}: rename check failed: {e}");
            remote_url.to_string()
        }
    }
}

/// The check behind [`heal_github_rename_or_keep`], with the name lookup injected so tests
/// don't call `gh`. A failed lookup is not an error: it returns [`RenameCheck::LookupFailed`].
pub fn heal_github_rename_with(
    conn: &Connection,
    repo_id: &str,
    repo_slug: &str,
    remote_url: &str,
    lookup: impl FnOnce(&str, &str) -> Result<(String, String)>,
) -> Result<RenameCheck> {
    // A repo with sources and no GitHub one (Jira-only) never syncs from GitHub.
    let sources = IssueSourceManager::new(conn).list(repo_id)?;
    if !sources.is_empty() && !sources.iter().any(|s| s.source_type == "github") {
        return Ok(RenameCheck::NotGitHub);
    }

    let Some((old_owner, old_repo)) = parse_github_remote(remote_url) else {
        return Ok(RenameCheck::NotGitHub);
    };

    let (new_owner, new_repo) = match lookup(&old_owner, &old_repo) {
        Ok(v) => v,
        Err(e) => {
            debug!("repo {repo_slug}: GitHub name lookup for {old_owner}/{old_repo} failed: {e}");
            return Ok(RenameCheck::LookupFailed(e.to_string()));
        }
    };

    if new_owner.eq_ignore_ascii_case(&old_owner) && new_repo.eq_ignore_ascii_case(&old_repo) {
        return Ok(RenameCheck::Unchanged);
    }

    let new_name = format!("{new_owner}/{new_repo}");
    // The repo itself still has the old name, so any match is another repo.
    if let Some(other_id) = find_repo_by_remote(conn, &new_owner, &new_repo)? {
        let other_slug = repo::slug_by_id(conn, &other_id)?;
        warn!(
            "repo {repo_slug} was renamed on GitHub to {new_name}, but registered repo \
             {other_slug} already has that name; changed nothing"
        );
        return Ok(RenameCheck::Conflict {
            other_slug,
            new_name,
        });
    }

    let Some(new_url) = rewrite_github_remote(remote_url, &new_owner, &new_repo) else {
        return Ok(RenameCheck::NotGitHub);
    };

    let tx = conn.unchecked_transaction()?;
    repo::set_remote_url(&tx, repo_id, &new_url)?;
    let source_mgr = IssueSourceManager::new(&tx);
    let mut sources_updated = 0usize;
    for source in sources.iter().filter(|s| s.source_type == "github") {
        let Ok(mut cfg) = serde_json::from_str::<serde_json::Value>(&source.config_json) else {
            continue;
        };
        let field = |cfg: &serde_json::Value, k: &str| {
            cfg.get(k)
                .and_then(|v| v.as_str())
                .map(str::to_string)
                .unwrap_or_default()
        };
        if !(field(&cfg, "owner").eq_ignore_ascii_case(&old_owner)
            && field(&cfg, "repo").eq_ignore_ascii_case(&old_repo))
        {
            continue;
        }
        if let Some(obj) = cfg.as_object_mut() {
            obj.insert("owner".into(), serde_json::Value::String(new_owner.clone()));
            obj.insert("repo".into(), serde_json::Value::String(new_repo.clone()));
        }
        source_mgr.update_config(&source.id, &cfg.to_string())?;
        sources_updated += 1;
    }
    tx.commit()?;

    let what = if sources_updated > 0 {
        "its remote URL and issue source"
    } else {
        "its remote URL"
    };
    info!(
        "repo {repo_slug} was renamed on GitHub: {old_owner}/{old_repo} → {new_name}; updated {what}"
    );

    Ok(RenameCheck::Renamed {
        old: (old_owner, old_repo),
        new: (new_owner, new_repo),
        remote_url: new_url,
        sources_updated,
    })
}
