use std::collections::HashMap;

use rusqlite::{named_params, Connection};
use serde::{Deserialize, Serialize};

use crate::db::query_collect;
use crate::error::{ConductorError, Result};

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IssueSource {
    pub id: String,
    pub repo_id: String,
    pub source_type: String,
    pub config_json: String,
}

/// Configuration for a GitHub issue source.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GitHubConfig {
    pub owner: String,
    pub repo: String,
}

/// Configuration for a Jira issue source.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JiraConfig {
    pub jql: String,
    pub url: String,
}

pub struct IssueSourceManager<'a> {
    conn: &'a Connection,
}

impl<'a> IssueSourceManager<'a> {
    pub fn new(conn: &'a Connection) -> Self {
        Self { conn }
    }

    /// Add an issue source for a repo. Rejects duplicates (same repo + source_type).
    pub fn add(
        &self,
        repo_id: &str,
        source_type: &str,
        config_json: &str,
        repo_slug: &str,
    ) -> Result<IssueSource> {
        // Check for existing source of same type for this repo
        let exists: bool = self.conn.query_row(
            "SELECT COUNT(*) > 0 FROM repo_issue_sources WHERE repo_id = :repo_id AND source_type = :source_type",
            named_params! { ":repo_id": repo_id, ":source_type": source_type },
            |row| row.get(0),
        )?;

        if exists {
            return Err(ConductorError::IssueSourceAlreadyExists {
                repo_slug: repo_slug.to_string(),
                source_type: source_type.to_string(),
            });
        }

        let id = crate::new_id();
        self.conn.execute(
            "INSERT INTO repo_issue_sources (id, repo_id, source_type, config_json) VALUES (:id, :repo_id, :source_type, :config_json)",
            named_params! { ":id": id, ":repo_id": repo_id, ":source_type": source_type, ":config_json": config_json },
        )?;

        Ok(IssueSource {
            id,
            repo_id: repo_id.to_string(),
            source_type: source_type.to_string(),
            config_json: config_json.to_string(),
        })
    }

    /// List all issue sources for a repo.
    pub fn list(&self, repo_id: &str) -> Result<Vec<IssueSource>> {
        query_collect(
            self.conn,
            "SELECT id, repo_id, source_type, config_json FROM repo_issue_sources WHERE repo_id = :repo_id",
            named_params! { ":repo_id": repo_id },
            |row| {
                Ok(IssueSource {
                    id: row.get("id")?,
                    repo_id: row.get("repo_id")?,
                    source_type: row.get("source_type")?,
                    config_json: row.get("config_json")?,
                })
            },
        )
    }

    /// The issue sources of every repo, by repo ID, with one query. Each repo's are in the order
    /// [`Self::list`] gives them: the table has no index on `repo_id`, so `list` reads it in
    /// `rowid` order.
    pub fn list_all(&self) -> Result<HashMap<String, Vec<IssueSource>>> {
        let sources = query_collect(
            self.conn,
            "SELECT id, repo_id, source_type, config_json FROM repo_issue_sources ORDER BY rowid",
            [],
            |row| {
                Ok(IssueSource {
                    id: row.get("id")?,
                    repo_id: row.get("repo_id")?,
                    source_type: row.get("source_type")?,
                    config_json: row.get("config_json")?,
                })
            },
        )?;
        let mut by_repo: HashMap<String, Vec<IssueSource>> = HashMap::new();
        for source in sources {
            by_repo
                .entry(source.repo_id.clone())
                .or_default()
                .push(source);
        }
        Ok(by_repo)
    }

    /// Replace the config of the issue source with this ID.
    pub fn update_config(&self, id: &str, config_json: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE repo_issue_sources SET config_json = :config_json WHERE id = :id",
            named_params! { ":config_json": config_json, ":id": id },
        )?;
        Ok(())
    }

    /// Remove an issue source by ID.
    pub fn remove(&self, id: &str) -> Result<()> {
        self.conn.execute(
            "DELETE FROM repo_issue_sources WHERE id = :id",
            named_params! { ":id": id },
        )?;
        Ok(())
    }

    /// Return a map of repo_id → source count for all repos that have at least one source.
    /// Repos with no sources are absent from the map (treat missing as 0).
    pub fn count_by_repo(&self) -> Result<HashMap<String, usize>> {
        let mut stmt = self
            .conn
            .prepare("SELECT repo_id, COUNT(*) FROM repo_issue_sources GROUP BY repo_id")?;
        let rows = stmt.query_map([], |row| {
            let repo_id: String = row.get(0)?;
            let count: i64 = row.get(1)?;
            Ok((repo_id, count as usize))
        })?;
        let mut map = HashMap::new();
        for row in rows {
            let (repo_id, count) = row?;
            map.insert(repo_id, count);
        }
        Ok(map)
    }

    /// Remove an issue source by repo_id and source_type.
    pub fn remove_by_type(&self, repo_id: &str, source_type: &str) -> Result<bool> {
        let count = self.conn.execute(
            "DELETE FROM repo_issue_sources WHERE repo_id = :repo_id AND source_type = :source_type",
            named_params! { ":repo_id": repo_id, ":source_type": source_type },
        )?;
        Ok(count > 0)
    }
}

/// Point each GitHub issue source of `repo_id` whose `owner`/`repo` is `old` (ignoring case)
/// at `new`. Returns how many sources changed. Used when a repo's GitHub name changes: by
/// the rename check during ticket sync (#3959) and by `repo update --remote-url` (#3962).
pub(crate) fn retarget_github_sources(
    conn: &Connection,
    repo_id: &str,
    old: (&str, &str),
    new: (&str, &str),
) -> Result<usize> {
    let mgr = IssueSourceManager::new(conn);
    let mut updated = 0usize;
    for source in mgr
        .list(repo_id)?
        .iter()
        .filter(|s| s.source_type == "github")
    {
        let Ok(mut cfg) = serde_json::from_str::<serde_json::Value>(&source.config_json) else {
            continue;
        };
        let field = |cfg: &serde_json::Value, k: &str| {
            cfg.get(k)
                .and_then(|v| v.as_str())
                .map(str::to_string)
                .unwrap_or_default()
        };
        if !(field(&cfg, "owner").eq_ignore_ascii_case(old.0)
            && field(&cfg, "repo").eq_ignore_ascii_case(old.1))
        {
            continue;
        }
        if let Some(obj) = cfg.as_object_mut() {
            obj.insert("owner".into(), serde_json::Value::String(new.0.to_string()));
            obj.insert("repo".into(), serde_json::Value::String(new.1.to_string()));
        }
        mgr.update_config(&source.id, &cfg.to_string())?;
        updated += 1;
    }
    Ok(updated)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;

    fn setup_db() -> Connection {
        crate::test_helpers::setup_db()
    }

    #[test]
    fn test_update_config_changes_only_that_source() {
        let conn = setup_db();
        let mgr = IssueSourceManager::new(&conn);
        let github = mgr.add("r1", "github", "{}", "test-repo").unwrap();
        mgr.add("r1", "jira", "{}", "test-repo").unwrap();

        mgr.update_config(&github.id, r#"{"owner":"new"}"#).unwrap();

        for source in mgr.list("r1").unwrap() {
            let want = if source.id == github.id {
                r#"{"owner":"new"}"#
            } else {
                "{}"
            };
            assert_eq!(source.config_json, want);
        }
    }

    #[test]
    fn test_add_and_list_source() {
        let conn = setup_db();
        let mgr = IssueSourceManager::new(&conn);

        let source = mgr
            .add(
                "r1",
                "github",
                r#"{"owner":"test","repo":"repo"}"#,
                "test-repo",
            )
            .unwrap();

        assert_eq!(source.repo_id, "r1");
        assert_eq!(source.source_type, "github");

        let sources = mgr.list("r1").unwrap();
        assert_eq!(sources.len(), 1);
        assert_eq!(sources[0].source_type, "github");
    }

    #[test]
    fn test_reject_duplicate_source_type() {
        let conn = setup_db();
        let mgr = IssueSourceManager::new(&conn);

        mgr.add(
            "r1",
            "github",
            r#"{"owner":"test","repo":"repo"}"#,
            "test-repo",
        )
        .unwrap();

        let result = mgr.add(
            "r1",
            "github",
            r#"{"owner":"other","repo":"other"}"#,
            "test-repo",
        );
        assert!(result.is_err());
    }

    #[test]
    fn test_remove_source() {
        let conn = setup_db();
        let mgr = IssueSourceManager::new(&conn);

        let source = mgr
            .add(
                "r1",
                "github",
                r#"{"owner":"test","repo":"repo"}"#,
                "test-repo",
            )
            .unwrap();

        mgr.remove(&source.id).unwrap();

        let sources = mgr.list("r1").unwrap();
        assert!(sources.is_empty());
    }

    #[test]
    fn test_remove_by_type() {
        let conn = setup_db();
        let mgr = IssueSourceManager::new(&conn);

        mgr.add(
            "r1",
            "github",
            r#"{"owner":"test","repo":"repo"}"#,
            "test-repo",
        )
        .unwrap();

        let removed = mgr.remove_by_type("r1", "github").unwrap();
        assert!(removed);

        let sources = mgr.list("r1").unwrap();
        assert!(sources.is_empty());

        // Removing again returns false
        let removed = mgr.remove_by_type("r1", "github").unwrap();
        assert!(!removed);
    }

    #[test]
    fn test_list_empty() {
        let conn = setup_db();
        let mgr = IssueSourceManager::new(&conn);

        let sources = mgr.list("r1").unwrap();
        assert!(sources.is_empty());
    }

    #[test]
    fn test_count_by_repo_empty() {
        let conn = setup_db();
        let mgr = IssueSourceManager::new(&conn);
        let counts = mgr.count_by_repo().unwrap();
        assert!(counts.is_empty());
    }

    #[test]
    fn test_count_by_repo_single() {
        let conn = setup_db();
        let mgr = IssueSourceManager::new(&conn);
        mgr.add("r1", "github", r#"{"owner":"a","repo":"b"}"#, "r1")
            .unwrap();
        let counts = mgr.count_by_repo().unwrap();
        assert_eq!(counts.get("r1").copied(), Some(1));
        assert!(!counts.contains_key("r2"));
    }

    #[test]
    fn test_count_by_repo_multi_repo() {
        let conn = setup_db();
        crate::test_helpers::insert_test_repo(&conn, "r2", "repo-two", "/tmp/repo2");
        let mgr = IssueSourceManager::new(&conn);
        mgr.add("r1", "github", r#"{"owner":"a","repo":"b"}"#, "r1")
            .unwrap();
        mgr.add(
            "r1",
            "jira",
            r#"{"jql":"project=X","url":"https://jira.example.com"}"#,
            "r1",
        )
        .unwrap();
        mgr.add("r2", "github", r#"{"owner":"c","repo":"d"}"#, "r2")
            .unwrap();
        let counts = mgr.count_by_repo().unwrap();
        assert_eq!(counts.get("r1").copied(), Some(2));
        assert_eq!(counts.get("r2").copied(), Some(1));
    }

    #[test]
    fn test_different_source_types_allowed() {
        let conn = setup_db();
        let mgr = IssueSourceManager::new(&conn);

        mgr.add(
            "r1",
            "github",
            r#"{"owner":"test","repo":"repo"}"#,
            "test-repo",
        )
        .unwrap();

        mgr.add(
            "r1",
            "jira",
            r#"{"jql":"project = TEST","url":"https://jira.example.com"}"#,
            "test-repo",
        )
        .unwrap();

        let sources = mgr.list("r1").unwrap();
        assert_eq!(sources.len(), 2);
    }
}
