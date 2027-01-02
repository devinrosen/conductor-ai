//! Adding a repo (#4586): the one function the CLI, the MCP tool and the API register a repo
//! with, [`add_repo`], and the quick check the API answers with before it clones, [`check_add`].

use std::path::Path;

use rusqlite::Connection;

use super::{
    redact_url_userinfo, register_visibility_note, resolve_add, same_remote, Repo, RepoManager,
    ResolvedAdd,
};
use crate::config::Config;
use crate::db::query_collect;
use crate::error::{ConductorError, Result};
use crate::private_names::VisibilitySource;

/// Which rules an add follows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AddRules {
    /// `conductor repo register` and the MCP tool, on the machine itself: any source git takes.
    Local,
    /// The API: only `https://` (without a user name or password), `ssh://` and `user@host:path`
    /// sources and absolute folders; no `local_path`; a remote that is registered already is
    /// refused; and the clone never waits for a password.
    Api,
}

/// A repo to add.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AddRepoRequest {
    /// A clone URL, or a folder: a checkout is registered where it is, a bare repo is cloned.
    pub source: String,
    /// The name; derived from the source when `None`.
    pub slug: Option<String>,
    /// Where the checkout is, when it is there already; `<workspace_root>/<slug>/main`, cloned
    /// when missing, when `None`.
    pub local_path: Option<String>,
    /// The workspace folder; `<workspace_root>/<slug>` when `None`.
    pub workspace_dir: Option<String>,
    pub rules: AddRules,
}

/// What [`check_add`] found the request adds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AddCheck {
    pub slug: String,
    /// The remote the repo is registered with: the source, or a checkout's `origin`.
    pub remote_url: String,
}

/// An added repo.
#[derive(Debug, Clone)]
pub struct AddedRepo {
    pub repo: Repo,
    /// The line to show a person when the repo's visibility couldn't be read, `note: ` included;
    /// `None` when it was read or the repo isn't on GitHub.
    pub visibility_note: Option<String>,
}

/// Check `req` without cloning or writing anything: the source (by the API's rules), the name,
/// and, for the API, that the remote isn't registered already. Refused with `InvalidInput` or
/// `RepoAlreadyExists`.
pub fn check_add(conn: &Connection, config: &Config, req: &AddRepoRequest) -> Result<AddCheck> {
    if req.rules == AddRules::Api {
        validate_api_source(&req.source)?;
        if req.local_path.is_some() {
            return Err(ConductorError::InvalidInput(
                "a local_path isn't taken over the API; give the folder as the source".into(),
            ));
        }
    }
    let ResolvedAdd {
        remote_url, slug, ..
    } = resolve_add(
        &RepoManager::new(conn, config),
        req.slug.as_deref(),
        &req.source,
        req.local_path.as_deref(),
    )?;
    if req.rules == AddRules::Api {
        if let Some((repo_id, registered_as)) = registered_remote(conn, &remote_url)? {
            return Err(ConductorError::RepoAlreadyExists {
                slug: registered_as,
                repo_id,
                remote: Some(redact_url_userinfo(&remote_url)),
            });
        }
    }
    Ok(AddCheck { slug, remote_url })
}

/// Add the repo `req` names: check it ([`check_add`]), clone it when its checkout isn't there
/// (`on_clone(url, path)` is called first), register it, and read its visibility through
/// `visibility` for the private-names check. A failed clone registers nothing and removes only
/// the folders it made.
pub fn add_repo(
    conn: &Connection,
    config: &Config,
    req: &AddRepoRequest,
    visibility: &dyn VisibilitySource,
    on_clone: impl FnOnce(&str, &str),
) -> Result<AddedRepo> {
    let check = check_add(conn, config, req)?;
    let repo = RepoManager::new(conn, config).register_checked_with(
        Some(&check.slug),
        &req.source,
        req.local_path.as_deref(),
        req.workspace_dir.as_deref(),
        req.rules == AddRules::Api,
        on_clone,
    )?;
    // Best effort: an unread visibility is fetched again at the next check (#4176).
    let visibility_note = register_visibility_note(conn, config, &repo.slug, visibility);
    Ok(AddedRepo {
        repo,
        visibility_note,
    })
}

/// `(id, slug)` of the registered repo whose remote is `remote_url`'s repo.
fn registered_remote(conn: &Connection, remote_url: &str) -> Result<Option<(String, String)>> {
    let repos = query_collect(conn, "SELECT id, slug, remote_url FROM repos", [], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
        ))
    })?;
    Ok(repos
        .into_iter()
        .find(|(_, _, remote)| same_remote(remote, remote_url))
        .map(|(id, slug, _)| (id, slug)))
}

/// Refuse a source the API doesn't take. git's other transports, such as `ext::`, can run a
/// command, and a user name or password in a URL would be stored and shown.
fn validate_api_source(source: &str) -> Result<()> {
    let refuse = |why: &str| {
        Err(ConductorError::InvalidInput(format!(
            "the source `{}` isn't taken over the API: {why}. It takes `https://` and `ssh://` \
             URLs, `user@host:path` and absolute folders on the server's machine",
            redact_url_userinfo(source)
        )))
    };
    if source.is_empty() {
        return refuse("it is empty");
    }
    if source.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return refuse("it has a space or a control character");
    }
    if source.starts_with('-') {
        return refuse("it starts with `-`");
    }
    if source.contains("::") {
        return refuse("git's other transports aren't taken");
    }
    if let Some(rest) = source.strip_prefix("https://") {
        let authority = &rest[..rest.find(['/', '?', '#']).unwrap_or(rest.len())];
        if authority.contains('@') {
            return refuse("it has a user name or password");
        }
        if authority.is_empty() || authority.starts_with('-') {
            return refuse("it has no host");
        }
        return Ok(());
    }
    if let Some(rest) = source.strip_prefix("ssh://") {
        let authority = &rest[..rest.find('/').unwrap_or(rest.len())];
        let host = authority.rsplit('@').next().unwrap_or("");
        if host.is_empty() || host.starts_with('-') || authority.starts_with('-') {
            return refuse("it has no host");
        }
        return Ok(());
    }
    if source.contains("://") {
        return refuse("only `https://` and `ssh://` URLs are taken");
    }
    if Path::new(source).is_absolute() {
        if !Path::new(source).is_dir() {
            return refuse("there is no folder there");
        }
        return Ok(());
    }
    // `user@host:path`, as scp writes it.
    if let Some((user_host, path)) = source.split_once(':') {
        if let Some((user, host)) = user_host.split_once('@') {
            let ok = !user.is_empty()
                && !host.is_empty()
                && !host.starts_with('-')
                && !host.contains('/')
                && !path.is_empty()
                && !path.starts_with('-');
            if ok {
                return Ok(());
            }
        }
    }
    refuse("a folder must be an absolute path")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::private_names::FixedVisibility;
    use crate::test_helpers::bare_remote_with_commit;

    fn config_in(root: &Path) -> Config {
        let mut config = Config::default();
        config.general.workspace_root = root.join("ws");
        config
    }

    fn api(source: &str, slug: Option<&str>) -> AddRepoRequest {
        AddRepoRequest {
            source: source.to_string(),
            slug: slug.map(str::to_string),
            local_path: None,
            workspace_dir: None,
            rules: AddRules::Api,
        }
    }

    fn repo_count(conn: &Connection) -> i64 {
        conn.query_row("SELECT COUNT(*) FROM repos", [], |r| r.get(0))
            .unwrap()
    }

    #[test]
    fn an_add_from_a_local_bare_repo_clones_and_registers_it() {
        let dir = tempfile::tempdir().unwrap();
        let remote = bare_remote_with_commit(dir.path(), "remote");
        let conn = crate::test_helpers::create_test_conn();
        let config = config_in(dir.path());
        let mut cloned = None;
        let added = add_repo(
            &conn,
            &config,
            &api(&remote, Some("proj")),
            &FixedVisibility::default(),
            |url, path| cloned = Some((url.to_string(), path.to_string())),
        )
        .unwrap();
        assert_eq!(added.repo.slug, "proj");
        assert_eq!(added.repo.remote_url, remote);
        assert_eq!(added.visibility_note, None);
        assert!(Path::new(&added.repo.local_path).join(".git").exists());
        assert_eq!(
            cloned,
            Some((
                remote.clone(),
                super::super::derive_local_path(&config, "proj")
            ))
        );
        assert_eq!(repo_count(&conn), 1);
    }

    #[test]
    fn a_failed_clone_leaves_no_repo_and_no_new_folder() {
        let dir = tempfile::tempdir().unwrap();
        let conn = crate::test_helpers::create_test_conn();
        let config = config_in(dir.path());
        let e = add_repo(
            &conn,
            &config,
            &api("https://127.0.0.1:1/acme/x.git", None),
            &FixedVisibility::default(),
            |_, _| {},
        )
        .unwrap_err();
        assert!(matches!(e, ConductorError::Git(_)), "{e}");
        assert_eq!(repo_count(&conn), 0);
        // The folder the add made goes; the workspace root, shared with other adds, stays.
        assert!(!dir.path().join("ws/x").exists());
        assert!(dir.path().join("ws").is_dir());
    }

    #[test]
    fn a_failed_clone_leaves_another_adds_folder_in_the_workspace_root() {
        let dir = tempfile::tempdir().unwrap();
        let conn = crate::test_helpers::create_test_conn();
        let config = config_in(dir.path());
        // Another add's clone, under the workspace root this one would have created.
        let other = dir.path().join("ws/other/main");
        let req = api("https://127.0.0.1:1/acme/x.git", None);
        add_repo(&conn, &config, &req, &FixedVisibility::default(), |_, _| {
            std::fs::create_dir_all(&other).unwrap();
        })
        .unwrap_err();
        assert!(other.is_dir());
        assert!(!dir.path().join("ws/x").exists());
    }

    #[test]
    fn a_folder_that_was_there_before_a_failed_clone_stays() {
        let dir = tempfile::tempdir().unwrap();
        let conn = crate::test_helpers::create_test_conn();
        let config = config_in(dir.path());
        let existing = dir.path().join("ws/x");
        std::fs::create_dir_all(&existing).unwrap();
        std::fs::write(existing.join("keep"), "mine").unwrap();
        add_repo(
            &conn,
            &config,
            &api("https://127.0.0.1:1/acme/x.git", None),
            &FixedVisibility::default(),
            |_, _| {},
        )
        .unwrap_err();
        assert_eq!(repo_count(&conn), 0);
        assert!(existing.join("keep").exists());
        assert!(!existing.join("main").exists());
    }

    #[test]
    fn a_registered_name_or_remote_is_refused_with_the_repo() {
        let dir = tempfile::tempdir().unwrap();
        let conn = crate::test_helpers::create_test_conn();
        let config = config_in(dir.path());
        let repo = RepoManager::new(&conn, &config)
            .register(
                "my-app",
                "/tmp/my-app",
                "https://github.com/acme/my-app",
                None,
            )
            .unwrap();

        let by_name = check_add(
            &conn,
            &config,
            &api("https://github.com/acme/other", Some("my-app")),
        )
        .unwrap_err();
        assert!(
            matches!(&by_name, ConductorError::RepoAlreadyExists { slug, repo_id, remote: None }
                if slug == "my-app" && *repo_id == repo.id),
            "{by_name}"
        );

        let by_remote = check_add(
            &conn,
            &config,
            &api("git@github.com:acme/my-app.git", Some("another")),
        )
        .unwrap_err();
        assert!(
            matches!(&by_remote, ConductorError::RepoAlreadyExists { slug, repo_id, remote: Some(_) }
                if slug == "my-app" && *repo_id == repo.id),
            "{by_remote}"
        );

        // On the machine itself, a second name for a remote stays allowed, as before.
        let local = AddRepoRequest {
            rules: AddRules::Local,
            ..api("git@github.com:acme/my-app.git", Some("another"))
        };
        assert_eq!(check_add(&conn, &config, &local).unwrap().slug, "another");
    }

    #[test]
    fn the_api_refuses_sources_that_could_run_a_command_or_leak_a_password() {
        let dir = tempfile::tempdir().unwrap();
        let conn = crate::test_helpers::create_test_conn();
        let config = config_in(dir.path());
        for source in [
            "ext::sh -c x",
            "ext::sh%20-c%20x",
            "file:///tmp/x",
            "git://example.com/x.git",
            "http://example.com/x.git",
            "https://u:p@github.com/acme/x",
            "https://u@github.com/acme/x",
            "--upload-pack=x",
            "-oProxyCommand=x@host:y",
            "git@-oProxyCommand=x:y",
            "some/relative/dir",
            "relative",
            "",
        ] {
            let e = check_add(&conn, &config, &api(source, Some("x"))).unwrap_err();
            assert!(
                matches!(e, ConductorError::InvalidInput(_)),
                "{source}: {e}"
            );
            assert!(!e.to_string().contains("u:p"), "{e}");
        }
        assert!(!dir.path().join("ws").exists());
    }

    #[test]
    fn the_api_takes_https_ssh_scp_and_absolute_folders() {
        let dir = tempfile::tempdir().unwrap();
        let bare = bare_remote_with_commit(dir.path(), "remote");
        let conn = crate::test_helpers::create_test_conn();
        let config = config_in(dir.path());
        for source in [
            "https://github.com/acme/a",
            "ssh://git@github.com/acme/b.git",
            "git@github.com:acme/c.git",
            bare.as_str(),
        ] {
            check_add(&conn, &config, &api(source, None))
                .unwrap_or_else(|e| panic!("{source}: {e}"));
        }
    }
}
