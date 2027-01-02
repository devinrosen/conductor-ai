//! Reads of the repos that the API's repo screens need (#4586): the registered repos with how
//! they are used, and the GitHub repos an owner has, each with whether it is registered.

use std::collections::HashMap;
use std::path::Path;

use rusqlite::Connection;
use serde::{Deserialize, Serialize};

use super::{same_remote, Repo, RepoManager};
use crate::config::Config;
use crate::error::Result;
use crate::github::DiscoveredRepo;

/// A registered repo, with whether it has workflows and how many of its queue items aren't
/// finished.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct RepoWithUse {
    #[serde(flatten)]
    pub repo: Repo,
    /// The checkout has a `.wf` workflow in `.conductor/workflows/`, or pins a pipeline base in
    /// `.conductor/pipeline.toml`.
    pub has_workflows: bool,
    pub unfinished_queue_items: u64,
}

/// The registered repos, ordered by slug, each with how it is used.
pub fn list_with_use(conn: &Connection, config: &Config) -> Result<Vec<RepoWithUse>> {
    let mut unfinished: HashMap<String, u64> = HashMap::new();
    for item in crate::queue::list_live_items(conn)? {
        if !item.state.is_finished() {
            *unfinished.entry(item.repo_id).or_default() += 1;
        }
    }
    Ok(RepoManager::new(conn, config)
        .list()?
        .into_iter()
        .map(|repo| RepoWithUse {
            has_workflows: has_workflows(Path::new(&repo.local_path)),
            unfinished_queue_items: unfinished.get(&repo.id).copied().unwrap_or(0),
            repo,
        })
        .collect())
}

/// Whether the checkout at `checkout` has workflows: a `.wf` file in `.conductor/workflows/`,
/// or a pipeline base pinned in `.conductor/pipeline.toml`. A look at the files, not a parse.
fn has_workflows(checkout: &Path) -> bool {
    let conductor = checkout.join(".conductor");
    if conductor.join("pipeline.toml").is_file() {
        return true;
    }
    std::fs::read_dir(conductor.join("workflows")).is_ok_and(|entries| {
        entries
            .filter_map(|e| e.ok())
            .any(|e| e.path().extension().is_some_and(|ext| ext == "wf"))
    })
}

/// The id of the repo in `repos` whose remote is `clone_url`'s or `ssh_url`'s repo.
pub fn registered_id_for(repos: &[Repo], clone_url: &str, ssh_url: &str) -> Option<String> {
    repos
        .iter()
        .find(|r| same_remote(&r.remote_url, clone_url) || same_remote(&r.remote_url, ssh_url))
        .map(|r| r.id.clone())
}

/// The account `gh` uses on this machine, and its organisations.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct GithubOwners {
    pub account: String,
    pub organizations: Vec<String>,
}

/// GitHub as `gh` sees it on this machine, behind a trait so that tests needn't run `gh`.
pub trait GithubDirectory: Send + Sync {
    /// The account and its organisations.
    fn owners(&self) -> Result<GithubOwners>;

    /// Up to `limit` repos of `owner`; the account's own when `None`.
    fn repos(&self, owner: Option<&str>, limit: usize) -> Result<Vec<DiscoveredRepo>>;
}

/// [`GithubDirectory`] through `gh`.
#[derive(Debug, Clone, Copy, Default)]
pub struct LiveGithub;

impl GithubDirectory for LiveGithub {
    fn owners(&self) -> Result<GithubOwners> {
        Ok(GithubOwners {
            account: crate::github::current_user_login()?,
            organizations: crate::github::list_github_orgs()?,
        })
    }

    fn repos(&self, owner: Option<&str>, limit: usize) -> Result<Vec<DiscoveredRepo>> {
        crate::github::discover_github_repos_up_to(owner, limit)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo(id: &str, remote: &str) -> Repo {
        Repo {
            id: id.into(),
            slug: id.into(),
            local_path: "/nonexistent".into(),
            remote_url: remote.into(),
            default_branch: "main".into(),
            workspace_dir: "/nonexistent".into(),
            created_at: String::new(),
            model: None,
            allow_agent_issue_creation: false,
            runtime_overrides: None,
        }
    }

    #[test]
    fn a_github_repo_is_registered_by_either_url_in_any_form() {
        let repos = [
            repo("a", "git@github.com:Acme/My-App.git"),
            repo("b", "https://gitlab.com/acme/other"),
        ];
        assert_eq!(
            registered_id_for(
                &repos,
                "https://github.com/acme/my-app",
                "git@github.com:acme/my-app.git"
            ),
            Some("a".into())
        );
        assert_eq!(
            registered_id_for(
                &repos,
                "https://github.com/acme/new",
                "git@github.com:acme/new.git"
            ),
            None
        );
    }

    #[test]
    fn repos_say_whether_they_have_workflows_and_their_unfinished_items() {
        let conn = crate::test_helpers::create_test_conn();
        let with = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(with.path().join(".conductor/workflows")).unwrap();
        std::fs::write(with.path().join(".conductor/workflows/x.wf"), "").unwrap();
        let pinned = tempfile::tempdir().unwrap();
        crate::test_helpers::write_pipeline_toml(pinned.path(), "");
        crate::test_helpers::insert_test_repo(&conn, "r1", "a-with", with.path().to_str().unwrap());
        crate::test_helpers::insert_test_repo(
            &conn,
            "r2",
            "b-pinned",
            pinned.path().to_str().unwrap(),
        );
        crate::test_helpers::insert_test_repo(&conn, "r3", "c-none", "/nonexistent");
        let first = crate::queue::insert_item(&conn, "r1", "1");
        crate::queue::insert_item(&conn, "r1", "2");
        crate::queue::edit_item(&conn, &first, |i| {
            i.state = crate::queue::QueueState::Merged;
        })
        .unwrap();

        let listed = list_with_use(&conn, &Config::default()).unwrap();
        let summary: Vec<(&str, bool, u64)> = listed
            .iter()
            .map(|r| {
                (
                    r.repo.slug.as_str(),
                    r.has_workflows,
                    r.unfinished_queue_items,
                )
            })
            .collect();
        assert_eq!(
            summary,
            [
                ("a-with", true, 1),
                ("b-pinned", true, 0),
                ("c-none", false, 0)
            ]
        );
        let json = serde_json::to_value(&listed[0]).unwrap();
        assert_eq!(json["slug"], "a-with");
        assert_eq!(json["has_workflows"], true);
        assert_eq!(json["unfinished_queue_items"], 1);
    }
}
