//! Creating a GitHub issue in a registered repo: the one place with its steps and with the
//! `allow-agent-issues` rule, for the MCP tool and the command alike (#4735).

use rusqlite::Connection;

use super::AgentManager;
use crate::config::Config;
use crate::error::{ConductorError, Result};
use crate::github;
use crate::private_names::{PrivateNamesGuard, VisibilitySource};
use crate::repo::RepoManager;

/// An issue to create with [`create_issue`].
#[derive(Debug, Clone, Copy)]
pub struct NewIssue<'a> {
    /// The slug of the registered repo.
    pub repo: &'a str,
    pub title: &'a str,
    pub body: &'a str,
    pub labels: &'a [&'a str],
    /// The title of an open milestone.
    pub milestone: Option<&'a str>,
    /// The agent run the issue is recorded against.
    pub link_run: Option<&'a str>,
    /// The agent run the call comes from, or `None` for a person. Only a call from a run needs
    /// the repo to allow agent issues.
    pub calling_run: Option<&'a str>,
}

/// An issue that [`create_issue`] created.
#[derive(Debug)]
pub struct CreatedIssue {
    pub number: String,
    pub url: String,
    /// Why the link to [`NewIssue::link_run`] couldn't be recorded. The issue exists all the same.
    pub link_error: Option<ConductorError>,
}

/// Create a GitHub issue and record its link to a run.
///
/// Refused before any `gh` call with [`ConductorError::AgentIssuesNotAllowed`] when it comes from
/// an agent run and the repo doesn't allow agent issues, and with
/// [`ConductorError::PrivateNamesInText`] when the text names a private registered repo and this
/// one isn't private (#4176). The latter reads the visibilities from `source`.
pub fn create_issue(
    conn: &Connection,
    config: &Config,
    source: &dyn VisibilitySource,
    issue: &NewIssue<'_>,
) -> Result<CreatedIssue> {
    create_issue_with(conn, config, source, issue, |guard, owner, name| {
        github::create_github_issue(
            guard,
            owner,
            name,
            issue.title,
            issue.body,
            issue.labels,
            issue.milestone,
            None,
        )
    })
}

/// [`create_issue`] with the creation on GitHub as `create`, which gets the guard and the repo's
/// owner and name, and returns the issue's number and URL.
fn create_issue_with(
    conn: &Connection,
    config: &Config,
    source: &dyn VisibilitySource,
    issue: &NewIssue<'_>,
    create: impl FnOnce(&PrivateNamesGuard<'_>, &str, &str) -> Result<(String, String)>,
) -> Result<CreatedIssue> {
    let repo_mgr = RepoManager::new(conn, config);
    let repo = repo_mgr.get_by_slug(issue.repo)?;
    if issue.calling_run.is_some() && !repo.allow_agent_issue_creation {
        return Err(ConductorError::AgentIssuesNotAllowed { repo: repo.slug });
    }
    let (owner, name) = github::parse_github_remote(&repo.remote_url).ok_or_else(|| {
        ConductorError::InvalidInput(format!(
            "Could not parse GitHub owner/repo from remote URL: {}",
            repo.remote_url
        ))
    })?;

    let repos = repo_mgr.list()?;
    let guard = PrivateNamesGuard::new(&repos, config, source);
    let (number, url) = create(&guard, &owner, &name)?;

    let link_error = issue.link_run.and_then(|run_id| {
        AgentManager::new(conn)
            .record_created_issue(run_id, &repo.id, "github", &number, issue.title, &url)
            .err()
    });
    Ok(CreatedIssue {
        number,
        url,
        link_error,
    })
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;
    use crate::private_names::{FixedVisibility, RepoVisibility};
    use crate::test_helpers::{count_rows, create_test_conn};

    const URL: &str = "https://github.com/acme/my-repo/issues/42";

    /// A [`VisibilitySource`] that must not be asked, since the real one calls `gh`.
    struct NeverAsked;

    impl VisibilitySource for NeverAsked {
        fn visibility(&self, owner: &str, name: &str) -> RepoVisibility {
            panic!("asked for the visibility of {owner}/{name}");
        }
    }

    /// A database with the repo `my-repo` and an agent run, whose ID is returned.
    fn setup(allow: bool) -> (Connection, String) {
        let conn = create_test_conn();
        let config = Config::default();
        let mgr = RepoManager::new(&conn, &config);
        let repo = mgr
            .register(
                "my-repo",
                "/tmp/my-repo",
                "https://github.com/acme/my-repo",
                None,
            )
            .unwrap();
        mgr.set_allow_agent_issue_creation(&repo.id, allow).unwrap();
        let run = AgentManager::new(&conn)
            .create_run(None, "x", None)
            .unwrap()
            .id;
        (conn, run)
    }

    fn issue<'a>(link_run: Option<&'a str>, calling_run: Option<&'a str>) -> NewIssue<'a> {
        NewIssue {
            repo: "my-repo",
            title: "Crash on start",
            body: "It crashes.",
            labels: &[],
            milestone: None,
            link_run,
            calling_run,
        }
    }

    /// [`create_issue_with`] with a fake creation: the result, and how often it was called.
    fn create(
        conn: &Connection,
        source: &dyn VisibilitySource,
        issue: &NewIssue<'_>,
    ) -> (Result<CreatedIssue>, u32) {
        let calls = Cell::new(0);
        let config = Config::default();
        let result = create_issue_with(conn, &config, source, issue, |guard, owner, name| {
            guard.check(owner, name, &[issue.title, issue.body])?;
            assert_eq!((owner, name), ("acme", "my-repo"));
            calls.set(calls.get() + 1);
            Ok(("42".to_string(), URL.to_string()))
        });
        (result, calls.get())
    }

    fn public() -> FixedVisibility {
        FixedVisibility::default().with("acme/my-repo", RepoVisibility::Public)
    }

    #[test]
    fn a_calling_run_is_refused_in_a_repo_that_does_not_allow_agent_issues() {
        let (conn, run) = setup(false);
        let (result, calls) = create(&conn, &NeverAsked, &issue(Some(&run), Some(&run)));
        let err = result.unwrap_err();
        assert!(
            matches!(&err, ConductorError::AgentIssuesNotAllowed { repo } if repo == "my-repo"),
            "{err:?}"
        );
        assert_eq!(
            err.to_string(),
            "agents may not create issues in my-repo. Don't create it another way: put what you \
             wanted to file in your result. The owner can allow it with `conductor repo \
             allow-agent-issues my-repo`."
        );
        assert_eq!(calls, 0);
        assert_eq!(count_rows(&conn, "agent_created_issues"), 0);
    }

    #[test]
    fn a_calling_run_creates_the_issue_in_a_repo_that_allows_agent_issues() {
        let (conn, run) = setup(true);
        let (result, calls) = create(&conn, &public(), &issue(Some(&run), Some(&run)));
        let created = result.unwrap();
        assert_eq!((created.number.as_str(), created.url.as_str()), ("42", URL));
        assert!(created.link_error.is_none(), "{:?}", created.link_error);
        assert_eq!(calls, 1);
        let recorded = AgentManager::new(&conn)
            .list_created_issues_for_run(&run)
            .unwrap();
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].source_id, "42");
        assert_eq!(recorded[0].title, "Crash on start");
        assert_eq!(recorded[0].url, URL);
    }

    #[test]
    fn without_a_calling_run_the_issue_is_created_whatever_the_repo_allows() {
        for allow in [false, true] {
            let (conn, _run) = setup(allow);
            let (result, calls) = create(&conn, &public(), &issue(None, None));
            assert_eq!(result.unwrap().number, "42", "allow: {allow}");
            assert_eq!(calls, 1, "allow: {allow}");
            assert_eq!(count_rows(&conn, "agent_created_issues"), 0);
        }
    }

    #[test]
    fn a_run_to_link_is_not_a_calling_run() {
        let (conn, run) = setup(false);
        let (result, calls) = create(&conn, &public(), &issue(Some(&run), None));
        assert!(result.unwrap().link_error.is_none());
        assert_eq!(calls, 1);
        assert_eq!(count_rows(&conn, "agent_created_issues"), 1);
    }

    #[test]
    fn a_link_that_cannot_be_recorded_still_returns_the_issue() {
        let (conn, _run) = setup(false);
        let (result, _) = create(&conn, &public(), &issue(Some("01NOSUCHRUN"), None));
        let created = result.unwrap();
        assert_eq!((created.number.as_str(), created.url.as_str()), ("42", URL));
        assert!(created.link_error.is_some());
        assert_eq!(count_rows(&conn, "agent_created_issues"), 0);
    }
}
