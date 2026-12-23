use std::collections::HashMap;
use std::path::PathBuf;

use rusqlite::named_params;

use crate::db::query_collect;
use crate::error::{ConductorError, Result};

use super::super::db::{
    row_to_agent_run, AGENT_RUN_COLS_A, AGENT_RUN_COLS_AR, AGENT_RUN_COLS_A_NULL_PLAN,
    AGENT_RUN_SELECT,
};
use super::super::status::{AgentRunStatus, ACTIVE_STATUSES_SQL};
use super::super::types::{AgentRun, INTERACTIVE_RUNTIME};
use super::AgentManager;

impl<'a> AgentManager<'a> {
    /// Convert a single-row query result into `Ok(Some(run))`, loading plan steps,
    /// or `Ok(None)` on `QueryReturnedNoRows`.
    fn load_optional_run(
        &self,
        result: std::result::Result<AgentRun, rusqlite::Error>,
    ) -> Result<Option<AgentRun>> {
        match result {
            Ok(mut run) => {
                let steps = self.get_run_steps(&run.id)?;
                run.plan = if steps.is_empty() { None } else { Some(steps) };
                Ok(Some(run))
            }
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    pub fn get_run(&self, run_id: &str) -> Result<Option<AgentRun>> {
        let result = self.conn.query_row(
            &format!("{AGENT_RUN_SELECT} WHERE id = :id"),
            named_params! { ":id": run_id },
            row_to_agent_run,
        );
        self.load_optional_run(result)
    }

    /// Batch-load multiple agent runs by ID in a single query.
    ///
    /// Returns a map from run ID → `AgentRun`. Missing IDs are silently skipped.
    /// Plan steps are **not** loaded (callers only need cost/turn/duration data).
    pub fn get_runs_by_ids(&self, ids: &[&str]) -> Result<HashMap<String, AgentRun>> {
        if ids.is_empty() {
            return Ok(HashMap::new());
        }
        let placeholders = crate::db::sql_placeholders(ids.len());
        let sql = format!("{AGENT_RUN_SELECT} WHERE id IN ({placeholders})");
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(ids.iter()), row_to_agent_run)?;
        let mut map = HashMap::new();
        for row in rows {
            let run = row?;
            map.insert(run.id.clone(), run);
        }
        Ok(map)
    }

    pub fn list_for_worktree(&self, worktree_id: &str) -> Result<Vec<AgentRun>> {
        self.list_for_worktree_filtered(worktree_id, false)
    }

    /// Like [`Self::list_for_worktree`]; with `exclude_dismissed`, also leaves out the agent
    /// runs that drive a dismissed workflow run (#4078).
    pub fn list_for_worktree_filtered(
        &self,
        worktree_id: &str,
        exclude_dismissed: bool,
    ) -> Result<Vec<AgentRun>> {
        let mut runs = query_collect(
            self.conn,
            &format!(
                "{AGENT_RUN_SELECT} WHERE worktree_id = :worktree_id AND {} AND {} \
                 ORDER BY started_at DESC",
                not_dry_run_driver("agent_runs"),
                not_dismissed_driver("agent_runs")
            ),
            named_params! { ":worktree_id": worktree_id, ":exclude_dismissed": exclude_dismissed },
            row_to_agent_run,
        )?;
        self.populate_plans(&mut runs)?;
        Ok(runs)
    }

    /// List all agent runs for a repo (across all its worktrees), newest first.
    pub fn list_for_repo(&self, repo_id: &str) -> Result<Vec<AgentRun>> {
        self.list_for_repo_filtered(repo_id, false)
    }

    /// Like [`Self::list_for_repo`]; with `exclude_dismissed`, also leaves out the agent runs
    /// that drive a dismissed workflow run (#4078).
    pub fn list_for_repo_filtered(
        &self,
        repo_id: &str,
        exclude_dismissed: bool,
    ) -> Result<Vec<AgentRun>> {
        // Cannot use AGENT_RUN_SELECT here: the JOIN requires the `a.` alias.
        // NULL for plan is intentional — populated separately via `populate_plans`
        // to avoid loading steps for every row in the JOIN.
        let mut runs = query_collect(
            self.conn,
            &format!(
                "SELECT {AGENT_RUN_COLS_A_NULL_PLAN} \
                 FROM agent_runs a \
                 JOIN worktrees w ON a.worktree_id = w.id \
                 WHERE w.repo_id = :repo_id AND {} AND {} \
                 ORDER BY a.started_at DESC",
                not_dry_run_driver("a"),
                not_dismissed_driver("a")
            ),
            named_params! { ":repo_id": repo_id, ":exclude_dismissed": exclude_dismissed },
            row_to_agent_run,
        )?;
        self.populate_plans(&mut runs)?;
        Ok(runs)
    }

    /// Delete a repo's main-checkout session rows (interactive, no worktree).
    ///
    /// `agent_runs.repo_id` has no cascade, so these rows would otherwise block deleting
    /// the repo on the foreign key (#3763).
    pub fn delete_main_checkout_runs(&self, repo_id: &str) -> Result<usize> {
        Ok(self.conn.execute(
            "DELETE FROM agent_runs WHERE repo_id = :repo_id \
             AND worktree_id IS NULL AND runtime = :runtime",
            named_params! { ":repo_id": repo_id, ":runtime": INTERACTIVE_RUNTIME },
        )?)
    }

    /// Convert a list of runs into a map keyed by worktree_id, populating plans.
    fn runs_to_worktree_map(&self, mut runs: Vec<AgentRun>) -> Result<HashMap<String, AgentRun>> {
        self.populate_plans(&mut runs)?;
        let mut map = HashMap::new();
        for run in runs {
            if let Some(ref wt_id) = run.worktree_id {
                map.insert(wt_id.clone(), run);
            }
        }
        Ok(map)
    }

    /// Returns the latest agent run for each worktree, keyed by worktree_id. Of runs that
    /// started at the same time, it is the one inserted last.
    ///
    /// `CROSS JOIN` makes SQLite start from the worktrees and look up one run for each. With a
    /// plain `JOIN` it reads every agent run.
    pub fn latest_runs_by_worktree(&self) -> Result<HashMap<String, AgentRun>> {
        let runs = query_collect(
            self.conn,
            &format!(
                "SELECT {AGENT_RUN_COLS_A} \
                 FROM worktrees w \
                 CROSS JOIN agent_runs a ON a.id = ( \
                     SELECT l.id FROM agent_runs l \
                     WHERE l.worktree_id = w.id AND {} \
                     ORDER BY l.started_at DESC, l.rowid DESC LIMIT 1 \
                 )",
                not_dry_run_driver("l")
            ),
            [],
            row_to_agent_run,
        )?;
        self.runs_to_worktree_map(runs)
    }

    /// Returns the latest top-level agent run for a single worktree, or `None` if none exist.
    ///
    /// `parent_run_id IS NULL` filters to top-level runs — sub-agent child runs are excluded.
    pub fn latest_run_for_worktree(&self, worktree_id: &str) -> Result<Option<AgentRun>> {
        let mut runs = query_collect(
            self.conn,
            &format!(
                "{AGENT_RUN_SELECT} \
                 WHERE worktree_id = :worktree_id AND parent_run_id IS NULL AND {} \
                 ORDER BY started_at DESC \
                 LIMIT 1",
                not_dry_run_driver("agent_runs")
            ),
            named_params! { ":worktree_id": worktree_id },
            row_to_agent_run,
        )?;
        self.populate_plans(&mut runs)?;
        Ok(runs.into_iter().next())
    }

    // ── Parent/child run tree queries ─────────────────────────────────

    /// List direct child runs of a parent run (newest first).
    pub fn list_child_runs(&self, parent_run_id: &str) -> Result<Vec<AgentRun>> {
        let mut runs = query_collect(
            self.conn,
            &format!(
                "{AGENT_RUN_SELECT} WHERE parent_run_id = :parent_run_id ORDER BY started_at DESC"
            ),
            named_params! { ":parent_run_id": parent_run_id },
            row_to_agent_run,
        )?;
        self.populate_plans(&mut runs)?;
        Ok(runs)
    }

    /// List only top-level (root) runs for a worktree — runs with no parent.
    pub fn list_root_runs_for_worktree(&self, worktree_id: &str) -> Result<Vec<AgentRun>> {
        let mut runs = query_collect(
            self.conn,
            &format!(
                "{AGENT_RUN_SELECT} WHERE worktree_id = :worktree_id AND parent_run_id IS NULL \
                 AND {} ORDER BY started_at DESC",
                not_dry_run_driver("agent_runs")
            ),
            named_params! { ":worktree_id": worktree_id },
            row_to_agent_run,
        )?;
        self.populate_plans(&mut runs)?;
        Ok(runs)
    }

    /// List agent runs with optional filters, ordered by `started_at DESC`.
    ///
    /// Filtering dimensions (caller ensures `worktree_id` and `repo_id` are
    /// mutually exclusive):
    /// - `worktree_id` — direct filter on `agent_runs.worktree_id`
    /// - `repo_id` — requires JOIN with `worktrees` on `w.repo_id`
    /// - `status` — filter on `agent_runs.status`
    /// - `limit` / `offset` — pagination
    /// - `include_dry_run` — when false, hides the agent runs that drive a dry-run
    ///   workflow run (smokes)
    pub fn list_agent_runs(
        &self,
        worktree_id: Option<&str>,
        repo_id: Option<&str>,
        status: Option<&AgentRunStatus>,
        limit: usize,
        offset: usize,
        include_dry_run: bool,
    ) -> Result<Vec<AgentRun>> {
        // repo_id filter requires a JOIN; worktree_id/status use the plain SELECT.
        let use_join = repo_id.is_some();
        let sql_base = if use_join {
            format!(
                "SELECT {AGENT_RUN_COLS_AR} FROM agent_runs ar \
                 JOIN worktrees w ON w.id = ar.worktree_id"
            )
        } else {
            AGENT_RUN_SELECT.to_string()
        };

        // Accumulate WHERE conditions and parameter values in lock-step.
        let mut where_parts: Vec<String> = Vec::new();
        let mut param_values: Vec<rusqlite::types::Value> = Vec::new();

        if let Some(wt_id) = worktree_id {
            param_values.push(rusqlite::types::Value::Text(wt_id.to_owned()));
            where_parts.push("worktree_id = ?".to_string());
        } else if let Some(r_id) = repo_id {
            param_values.push(rusqlite::types::Value::Text(r_id.to_owned()));
            where_parts.push("w.repo_id = ?".to_string());
        }

        // A list of every worktree and repo is read from an index on `started_at`, which has to
        // appear in the statement: the partial `idx_agent_runs_active` is used only when its
        // predicate is repeated, and `idx_agent_runs_started` is searched, not scanned, only with
        // a bound. Every row meets that bound.
        let unscoped = worktree_id.is_none() && repo_id.is_none();
        if unscoped {
            where_parts.push(if status.is_some_and(AgentRunStatus::is_active) {
                format!("status IN {ACTIVE_STATUSES_SQL}")
            } else {
                "started_at >= ''".to_string()
            });
        }

        if let Some(s) = status {
            param_values.push(rusqlite::types::Value::Text(s.to_string()));
            let col = if use_join { "ar.status" } else { "status" };
            where_parts.push(format!("{col} = ?"));
        }

        if !include_dry_run {
            where_parts.push(not_dry_run_driver(if use_join {
                "ar"
            } else {
                "agent_runs"
            }));
        }

        let where_clause = if where_parts.is_empty() {
            String::new()
        } else {
            format!(" WHERE {}", where_parts.join(" AND "))
        };
        let order_by = if use_join {
            "ar.started_at DESC"
        } else if unscoped {
            // Walked backwards, the index gives equal times in the reverse order of insertion.
            "started_at DESC, rowid"
        } else {
            "started_at DESC"
        };

        param_values.push(rusqlite::types::Value::Integer(limit as i64));
        param_values.push(rusqlite::types::Value::Integer(offset as i64));
        let sql = format!("{sql_base}{where_clause} ORDER BY {order_by} LIMIT ? OFFSET ?");
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(
            rusqlite::params_from_iter(param_values.iter()),
            row_to_agent_run,
        )?;
        let mut runs: Vec<AgentRun> = rows.collect::<rusqlite::Result<_>>()?;
        self.populate_plans(&mut runs)?;
        Ok(runs)
    }

    /// Returns the log file path for a run, verifying the run exists in the DB.
    ///
    /// Respects `AgentRun.log_file` when set, but containment within `agent_log_dir()`
    /// is enforced by `AgentRun::log_path()`; falls back to the default
    /// `~/.conductor/agent-logs/{run_id}.log` (with ULID validation) otherwise.
    ///
    /// Use this at API boundaries where `run_id` comes from user input.
    pub fn log_path_for_run(&self, run_id: &str) -> Result<PathBuf> {
        let run = self
            .get_run(run_id)?
            .ok_or_else(|| ConductorError::Agent(format!("agent run not found: {run_id}")))?;
        run.log_path()
    }
}

/// SQL condition selecting a repo's headless agent runs: no worktree, and not a developer's own
/// session in the main checkout (#3763), which conductor must not show, stop or resume as the
/// repo agent.
pub(super) fn is_repo_agent_run(alias: &str) -> String {
    format!("{alias}.worktree_id IS NULL AND {alias}.runtime <> '{INTERACTIVE_RUNTIME}'")
}

/// SQL predicate hiding the agent runs that drive a dry-run workflow run
/// (`validate --dry-run` smokes and their children), matching how #3400 hides the
/// workflow runs themselves. `alias` qualifies the agent run's `id` column.
///
/// The driving agent run is inserted a few statements before its `workflow_runs`
/// row, so for a few milliseconds a smoke driver is still visible. At worst a
/// notifier poll in that window re-reports a previous terminal run, which the dedup
/// store blocks if it was already notified.
fn not_dry_run_driver(alias: &str) -> String {
    format!(
        "NOT EXISTS (SELECT 1 FROM workflow_runs wr \
         WHERE wr.parent_run_id = {alias}.id AND wr.dry_run = 1)"
    )
}

/// SQL predicate that, when `:exclude_dismissed` is set, hides the agent runs that drive a
/// dismissed workflow run (#4078). `alias` qualifies the agent run's `id` column.
fn not_dismissed_driver(alias: &str) -> String {
    format!(
        "(:exclude_dismissed = 0 OR NOT EXISTS (SELECT 1 FROM workflow_runs wd \
         WHERE wd.parent_run_id = {alias}.id AND wd.dismissed = 1))"
    )
}

#[cfg(test)]
mod tests {
    use super::super::setup_db;
    use super::super::AgentManager;
    use crate::agent::status::AgentRunStatus;
    use crate::agent::INTERACTIVE_RUNTIME;

    #[test]
    fn test_log_path_for_run_default_path() {
        let conn = setup_db();
        let mgr = AgentManager::new(&conn);
        let run = mgr.create_run(Some("w1"), "task", None).unwrap();
        let path = mgr.log_path_for_run(&run.id).unwrap();
        assert!(path.to_string_lossy().ends_with(&format!("{}.log", run.id)));
    }

    #[test]
    fn test_log_path_for_run_rejects_log_file_outside_log_dir() {
        let conn = setup_db();
        let mgr = AgentManager::new(&conn);
        let run = mgr.create_run(Some("w1"), "task", None).unwrap();
        mgr.update_run_log_file(&run.id, "/custom/path/run.log")
            .unwrap();
        assert!(mgr.log_path_for_run(&run.id).is_err());
    }

    #[test]
    fn test_log_path_for_run_valid_log_file_inside_log_dir() {
        let conn = setup_db();
        let mgr = AgentManager::new(&conn);
        let run = mgr.create_run(Some("w1"), "task", None).unwrap();
        let inside = crate::config::agent_log_dir().join("custom.log");
        mgr.update_run_log_file(&run.id, inside.to_str().unwrap())
            .unwrap();
        let path = mgr.log_path_for_run(&run.id).unwrap();
        assert_eq!(path, inside);
    }

    #[test]
    fn test_log_path_for_run_rejects_dotdot_traversal() {
        let conn = setup_db();
        let mgr = AgentManager::new(&conn);
        let run = mgr.create_run(Some("w1"), "task", None).unwrap();
        let log_dir = crate::config::agent_log_dir();
        let traversal = log_dir.join("../../../etc/passwd");
        mgr.update_run_log_file(&run.id, traversal.to_str().unwrap())
            .unwrap();
        assert!(
            mgr.log_path_for_run(&run.id).is_err(),
            "log_path_for_run must reject .. traversal that escapes log_dir"
        );
    }

    #[test]
    fn test_log_path_for_run_missing_run_returns_error() {
        let conn = setup_db();
        let mgr = AgentManager::new(&conn);
        let err = mgr.log_path_for_run("nonexistent-run-id").unwrap_err();
        assert!(err.to_string().contains("agent run not found"));
    }

    #[test]
    fn test_get_run() {
        let conn = setup_db();
        let mgr = AgentManager::new(&conn);

        let run = mgr.create_run(Some("w1"), "Fix the bug", None).unwrap();
        let fetched = mgr.get_run(&run.id).unwrap().unwrap();
        assert_eq!(fetched.id, run.id);
        assert_eq!(fetched.prompt, "Fix the bug");

        let missing = mgr.get_run("nonexistent").unwrap();
        assert!(missing.is_none());
    }

    #[test]
    fn test_latest_runs_by_worktree() {
        let conn = setup_db();
        let mgr = AgentManager::new(&conn);

        // Create runs for two different worktrees
        let _run1 = mgr.create_run(Some("w1"), "First prompt", None).unwrap();
        let run2 = mgr.create_run(Some("w1"), "Second prompt", None).unwrap();
        let run3 = mgr.create_run(Some("w2"), "Other prompt", None).unwrap();

        let map = mgr.latest_runs_by_worktree().unwrap();
        assert_eq!(map.len(), 2);
        assert_eq!(map.get("w1").unwrap().id, run2.id);
        assert_eq!(map.get("w2").unwrap().id, run3.id);
    }

    #[test]
    fn test_latest_runs_by_worktree_excludes_none_worktree() {
        let conn = setup_db();
        let mgr = AgentManager::new(&conn);

        // Create an ephemeral run with no worktree_id
        mgr.create_run(None, "ephemeral prompt", None).unwrap();
        // Create a run with a real worktree_id
        let run_w1 = mgr.create_run(Some("w1"), "real prompt", None).unwrap();

        let map = mgr.latest_runs_by_worktree().unwrap();
        // Only the run with a worktree_id should appear
        assert_eq!(map.len(), 1);
        assert_eq!(map.get("w1").unwrap().id, run_w1.id);
        // Ephemeral run must not appear under any key
        assert!(!map.contains_key(""));
    }

    #[test]
    fn test_create_child_run() {
        let conn = setup_db();
        let mgr = AgentManager::new(&conn);

        let parent = mgr.create_run(Some("w1"), "Supervisor task", None).unwrap();
        assert!(parent.parent_run_id.is_none());

        let child = mgr
            .create_child_run(Some("w1"), "Sub-task A", None, &parent.id, None)
            .unwrap();
        assert_eq!(child.parent_run_id.as_deref(), Some(parent.id.as_str()));

        let fetched = mgr.get_run(&child.id).unwrap().unwrap();
        assert_eq!(fetched.parent_run_id.as_deref(), Some(parent.id.as_str()));
    }

    #[test]
    fn test_list_child_runs() {
        let conn = setup_db();
        let mgr = AgentManager::new(&conn);

        let parent = mgr.create_run(Some("w1"), "Supervisor", None).unwrap();
        let _child1 = mgr
            .create_child_run(Some("w1"), "Child 1", None, &parent.id, None)
            .unwrap();
        let _child2 = mgr
            .create_child_run(Some("w1"), "Child 2", None, &parent.id, None)
            .unwrap();

        // Unrelated run should not appear
        let _other = mgr.create_run(Some("w1"), "Independent", None).unwrap();

        let children = mgr.list_child_runs(&parent.id).unwrap();
        assert_eq!(children.len(), 2);
        assert!(children
            .iter()
            .all(|c| c.parent_run_id.as_deref() == Some(parent.id.as_str())));
    }

    #[test]
    fn test_list_root_runs_for_worktree() {
        let conn = setup_db();
        let mgr = AgentManager::new(&conn);

        let parent = mgr.create_run(Some("w1"), "Supervisor", None).unwrap();
        let _child = mgr
            .create_child_run(Some("w1"), "Child", None, &parent.id, None)
            .unwrap();
        let standalone = mgr.create_run(Some("w1"), "Standalone", None).unwrap();

        let root_runs = mgr.list_root_runs_for_worktree("w1").unwrap();
        assert_eq!(root_runs.len(), 2);
        // Newest first
        assert_eq!(root_runs[0].id, standalone.id);
        assert_eq!(root_runs[1].id, parent.id);
        assert!(root_runs.iter().all(|r| r.parent_run_id.is_none()));
    }

    #[test]
    fn test_parent_run_id_set_null_on_delete() {
        let conn = setup_db();
        let mgr = AgentManager::new(&conn);

        let parent = mgr.create_run(Some("w1"), "Parent", None).unwrap();
        let child = mgr
            .create_child_run(Some("w1"), "Child", None, &parent.id, None)
            .unwrap();

        // Delete the parent — ON DELETE SET NULL should clear child's parent_run_id
        conn.execute(
            "DELETE FROM agent_runs WHERE id = :id",
            rusqlite::named_params! { ":id": parent.id },
        )
        .unwrap();

        let fetched = mgr.get_run(&child.id).unwrap().unwrap();
        assert!(fetched.parent_run_id.is_none());
    }

    #[test]
    fn test_get_runs_by_ids_returns_matching() {
        let conn = setup_db();
        let mgr = AgentManager::new(&conn);

        let r1 = mgr.create_run(Some("w1"), "Task 1", None).unwrap();
        let r2 = mgr.create_run(Some("w1"), "Task 2", None).unwrap();
        let r3 = mgr.create_run(Some("w1"), "Task 3", None).unwrap();

        let ids = vec![r1.id.as_str(), r2.id.as_str()];
        let result = mgr.get_runs_by_ids(&ids).unwrap();

        assert_eq!(result.len(), 2);
        assert!(result.contains_key(&r1.id));
        assert!(result.contains_key(&r2.id));
        assert!(!result.contains_key(&r3.id));
        assert_eq!(result[&r1.id].prompt, "Task 1");
        assert_eq!(result[&r2.id].prompt, "Task 2");
    }

    #[test]
    fn test_get_runs_by_ids_empty_input() {
        let conn = setup_db();
        let mgr = AgentManager::new(&conn);

        let _r1 = mgr.create_run(Some("w1"), "Task 1", None).unwrap();

        let result = mgr.get_runs_by_ids(&[]).unwrap();
        assert!(result.is_empty());
    }

    #[test]
    fn test_get_runs_by_ids_missing_ids_skipped() {
        let conn = setup_db();
        let mgr = AgentManager::new(&conn);

        let r1 = mgr.create_run(Some("w1"), "Task 1", None).unwrap();

        let ids = vec![r1.id.as_str(), "nonexistent-id-xyz"];
        let result = mgr.get_runs_by_ids(&ids).unwrap();

        assert_eq!(result.len(), 1);
        assert!(result.contains_key(&r1.id));
        assert!(!result.contains_key("nonexistent-id-xyz"));
    }

    #[test]
    fn test_list_agent_runs_no_filter() {
        let conn = setup_db();
        let mgr = AgentManager::new(&conn);

        let r1 = mgr.create_run(Some("w1"), "Task 1", None).unwrap();
        let r2 = mgr.create_run(Some("w1"), "Task 2", None).unwrap();

        let runs = mgr.list_agent_runs(None, None, None, 50, 0, false).unwrap();
        assert_eq!(runs.len(), 2);
        // newest first
        assert_eq!(runs[0].id, r2.id);
        assert_eq!(runs[1].id, r1.id);
    }

    #[test]
    fn test_list_agent_runs_worktree_filter() {
        let conn = setup_db();
        let mgr = AgentManager::new(&conn);

        // w1 and w2 are both seeded; create runs in each
        let r1 = mgr.create_run(Some("w1"), "Task in w1", None).unwrap();
        let _r2 = mgr.create_run(Some("w2"), "Task in w2", None).unwrap();

        let runs = mgr
            .list_agent_runs(Some("w1"), None, None, 50, 0, false)
            .unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].id, r1.id);
    }

    #[test]
    fn test_list_agent_runs_worktree_and_status_filter() {
        let conn = setup_db();
        let mgr = AgentManager::new(&conn);

        let r1 = mgr.create_run(Some("w1"), "Task 1", None).unwrap();
        let r2 = mgr.create_run(Some("w1"), "Task 2", None).unwrap();
        mgr.update_run_completed(
            &r2.id,
            None,
            Some("Done"),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap();

        let running = mgr
            .list_agent_runs(
                Some("w1"),
                None,
                Some(&AgentRunStatus::Running),
                50,
                0,
                false,
            )
            .unwrap();
        assert_eq!(running.len(), 1);
        assert_eq!(running[0].id, r1.id);

        let completed = mgr
            .list_agent_runs(
                Some("w1"),
                None,
                Some(&AgentRunStatus::Completed),
                50,
                0,
                false,
            )
            .unwrap();
        assert_eq!(completed.len(), 1);
        assert_eq!(completed[0].id, r2.id);
    }

    #[test]
    fn test_list_agent_runs_repo_filter() {
        let conn = setup_db();
        // setup_db inserts w1 (repo_id='r1') and w2 (repo_id='r1').
        // Insert a second repo with its own worktree.
        conn.execute(
            "INSERT INTO repos (id, slug, local_path, remote_url, workspace_dir, created_at) \
             VALUES ('r2', 'other-repo', '/tmp/other', 'https://github.com/test/other.git', '/tmp/ws2', '2024-01-01T00:00:00Z')",
            [],
        ).unwrap();
        conn.execute(
            "INSERT INTO worktrees (id, repo_id, slug, branch, path, status, created_at) \
             VALUES ('w3', 'r2', 'feat-other', 'feat/other', '/tmp/ws2/other', 'active', '2024-01-01T00:00:00Z')",
            [],
        ).unwrap();

        let mgr = AgentManager::new(&conn);
        let r1 = mgr.create_run(Some("w1"), "r1 task", None).unwrap();
        let _r3 = mgr.create_run(Some("w3"), "r2 task", None).unwrap();

        let runs = mgr
            .list_agent_runs(None, Some("r1"), None, 50, 0, false)
            .unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].id, r1.id);
    }

    #[test]
    fn test_list_agent_runs_repo_and_status_filter() {
        let conn = setup_db();
        // setup_db inserts w1 (repo_id='r1') and w2 (repo_id='r1').
        // Insert a second repo with its own worktree.
        conn.execute(
            "INSERT INTO repos (id, slug, local_path, remote_url, workspace_dir, created_at) \
             VALUES ('r2', 'other-repo', '/tmp/other', 'https://github.com/test/other.git', '/tmp/ws2', '2024-01-01T00:00:00Z')",
            [],
        ).unwrap();
        conn.execute(
            "INSERT INTO worktrees (id, repo_id, slug, branch, path, status, created_at) \
             VALUES ('w3', 'r2', 'feat-other', 'feat/other', '/tmp/ws2/other', 'active', '2024-01-01T00:00:00Z')",
            [],
        ).unwrap();

        let mgr = AgentManager::new(&conn);
        let r1_running = mgr.create_run(Some("w1"), "r1 running task", None).unwrap();
        let r1_completed = mgr
            .create_run(Some("w1"), "r1 completed task", None)
            .unwrap();
        let _r2_running = mgr.create_run(Some("w3"), "r2 running task", None).unwrap();

        mgr.update_run_completed(
            &r1_completed.id,
            None,
            Some("Done"),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap();

        // repo_id=r1 + status=Running → only r1_running
        let running = mgr
            .list_agent_runs(
                None,
                Some("r1"),
                Some(&AgentRunStatus::Running),
                50,
                0,
                false,
            )
            .unwrap();
        assert_eq!(running.len(), 1);
        assert_eq!(running[0].id, r1_running.id);

        // repo_id=r1 + status=Completed → only r1_completed
        let completed = mgr
            .list_agent_runs(
                None,
                Some("r1"),
                Some(&AgentRunStatus::Completed),
                50,
                0,
                false,
            )
            .unwrap();
        assert_eq!(completed.len(), 1);
        assert_eq!(completed[0].id, r1_completed.id);

        // repo_id=r2 + status=Running → only r2's run (excludes r1 runs)
        let r2_running = mgr
            .list_agent_runs(
                None,
                Some("r2"),
                Some(&AgentRunStatus::Running),
                50,
                0,
                false,
            )
            .unwrap();
        assert_eq!(r2_running.len(), 1);

        // repo_id=r2 + status=Completed → nothing (r2 has no completed runs)
        let r2_completed = mgr
            .list_agent_runs(
                None,
                Some("r2"),
                Some(&AgentRunStatus::Completed),
                50,
                0,
                false,
            )
            .unwrap();
        assert_eq!(r2_completed.len(), 0);
    }

    #[test]
    fn test_list_agent_runs_status_only_filter() {
        let conn = setup_db();
        let mgr = AgentManager::new(&conn);

        let r1 = mgr.create_run(Some("w1"), "Task 1", None).unwrap();
        let r2 = mgr.create_run(Some("w1"), "Task 2", None).unwrap();
        mgr.update_run_completed(
            &r1.id,
            None,
            Some("Done"),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap();

        let running = mgr
            .list_agent_runs(None, None, Some(&AgentRunStatus::Running), 50, 0, false)
            .unwrap();
        assert_eq!(running.len(), 1);
        assert_eq!(running[0].id, r2.id);
    }

    #[test]
    fn test_list_agent_runs_pagination() {
        let conn = setup_db();
        let mgr = AgentManager::new(&conn);

        for i in 0..5 {
            mgr.create_run(Some("w1"), &format!("Task {i}"), None)
                .unwrap();
        }

        let page1 = mgr.list_agent_runs(None, None, None, 3, 0, false).unwrap();
        assert_eq!(page1.len(), 3);

        let page2 = mgr.list_agent_runs(None, None, None, 3, 3, false).unwrap();
        assert_eq!(page2.len(), 2);
    }

    #[test]
    fn dry_run_driver_is_hidden_unless_included() {
        let conn = setup_db();
        let mgr = AgentManager::new(&conn);
        let real = mgr.create_run(Some("w1"), "real", None).unwrap();
        // Make sure the driver is newer than the real run.
        std::thread::sleep(std::time::Duration::from_millis(5));
        let driver = mgr.create_run(Some("w1"), "workflow", None).unwrap();
        crate::workflow::create_workflow_run(
            &conn,
            "smoke",
            Some("w1"),
            &driver.id,
            true,
            "manual",
            None,
        )
        .unwrap();

        let latest = mgr.latest_runs_by_worktree().unwrap();
        assert_eq!(latest["w1"].id, real.id);

        let ids = |runs: Vec<crate::agent::AgentRun>| -> Vec<String> {
            runs.into_iter().map(|r| r.id).collect()
        };
        assert_eq!(
            ids(mgr.list_for_worktree("w1").unwrap()),
            vec![real.id.clone()]
        );
        assert_eq!(ids(mgr.list_for_repo("r1").unwrap()), vec![real.id.clone()]);
        assert_eq!(
            mgr.latest_run_for_worktree("w1").unwrap().map(|r| r.id),
            Some(real.id.clone())
        );
        assert_eq!(
            ids(mgr.list_root_runs_for_worktree("w1").unwrap()),
            vec![real.id.clone()]
        );
        assert_eq!(
            ids(mgr
                .list_agent_runs(Some("w1"), None, None, 50, 0, false)
                .unwrap()),
            vec![real.id.clone()]
        );
        assert_eq!(
            ids(mgr
                .list_agent_runs(None, Some("r1"), None, 50, 0, false)
                .unwrap()),
            vec![real.id.clone()]
        );
        assert_eq!(
            mgr.list_agent_runs(Some("w1"), None, None, 50, 0, true)
                .unwrap()
                .len(),
            2
        );
        // Lookup by id still sees the driver.
        assert!(mgr.get_run(&driver.id).unwrap().is_some());
    }

    #[test]
    fn test_list_filtered_drops_drivers_of_dismissed_runs() {
        let conn = setup_db();
        conn.execute(
            "INSERT INTO repos (id, slug, local_path, remote_url, workspace_dir, created_at) \
             VALUES ('r2', 'other-repo', '/tmp/other', 'https://github.com/test/other.git', '/tmp/ws2', '2024-01-01T00:00:00Z')",
            [],
        ).unwrap();
        conn.execute(
            "INSERT INTO worktrees (id, repo_id, slug, branch, path, status, created_at) \
             VALUES ('w3', 'r2', 'feat-other', 'feat/other', '/tmp/ws2/other', 'active', '2024-01-01T00:00:00Z')",
            [],
        ).unwrap();

        let mgr = AgentManager::new(&conn);
        let driver_of = |wt: &str, dismissed: bool| {
            let driver = mgr.create_run(Some(wt), "workflow", None).unwrap();
            let run = crate::workflow::create_workflow_run(
                &conn,
                "wf",
                Some(wt),
                &driver.id,
                false,
                "manual",
                None,
            )
            .unwrap();
            crate::workflow::set_dismissed(&conn, &run.id, dismissed).unwrap();
            driver.id
        };
        let dismissed = driver_of("w1", true);
        let kept = driver_of("w1", false);
        let other_repo = driver_of("w3", true);

        let ids = |runs: Vec<crate::agent::AgentRun>| -> Vec<String> {
            runs.into_iter().map(|r| r.id).collect()
        };
        let all = ids(mgr.list_for_repo_filtered("r1", false).unwrap());
        assert!(all.contains(&dismissed) && all.contains(&kept));
        assert_eq!(
            ids(mgr.list_for_repo_filtered("r1", true).unwrap()),
            vec![kept.clone()]
        );
        assert_eq!(
            ids(mgr.list_for_worktree_filtered("w1", true).unwrap()),
            vec![kept.clone()]
        );
        // A dismissed run in another repo is not in this repo's list either way.
        assert!(!all.contains(&other_repo));
        assert_eq!(
            ids(mgr.list_for_repo_filtered("r2", true).unwrap()),
            Vec::<String>::new()
        );
    }

    #[test]
    fn test_list_for_repo() {
        let conn = setup_db();
        // setup_db seeds r1 with w1 and w2; insert a second repo with its own worktree.
        conn.execute(
            "INSERT INTO repos (id, slug, local_path, remote_url, workspace_dir, created_at) \
             VALUES ('r2', 'other-repo', '/tmp/other', 'https://github.com/test/other.git', '/tmp/ws2', '2024-01-01T00:00:00Z')",
            [],
        ).unwrap();
        conn.execute(
            "INSERT INTO worktrees (id, repo_id, slug, branch, path, status, created_at) \
             VALUES ('w3', 'r2', 'feat-other', 'feat/other', '/tmp/ws2/other', 'active', '2024-01-01T00:00:00Z')",
            [],
        ).unwrap();

        let mgr = AgentManager::new(&conn);
        let r1a = mgr.create_run(Some("w1"), "Task for r1 w1", None).unwrap();
        let r1b = mgr.create_run(Some("w2"), "Task for r1 w2", None).unwrap();
        let _r2 = mgr.create_run(Some("w3"), "Task for r2", None).unwrap();

        let runs = mgr.list_for_repo("r1").unwrap();
        assert_eq!(runs.len(), 2);
        let ids: Vec<&str> = runs.iter().map(|r| r.id.as_str()).collect();
        assert!(ids.contains(&r1a.id.as_str()));
        assert!(ids.contains(&r1b.id.as_str()));

        let r2_runs = mgr.list_for_repo("r2").unwrap();
        assert_eq!(r2_runs.len(), 1);
    }

    #[test]
    fn test_agent_run_bot_name_non_null_round_trip() {
        let conn = setup_db();
        let mgr = AgentManager::new(&conn);

        let parent = mgr.create_run(Some("w1"), "Parent", None).unwrap();
        let run = mgr
            .create_child_run(Some("w1"), "Task", None, &parent.id, Some("my-bot"))
            .unwrap();
        assert_eq!(run.bot_name.as_deref(), Some("my-bot"));

        let fetched = mgr.get_run(&run.id).unwrap().unwrap();
        assert_eq!(
            fetched.bot_name.as_deref(),
            Some("my-bot"),
            "bot_name should round-trip through the DB unchanged"
        );
    }

    #[test]
    fn test_latest_run_for_worktree_excludes_child_runs() {
        let conn = setup_db();
        let mgr = AgentManager::new(&conn);

        // Create a top-level parent run
        let parent = mgr.create_run(Some("w1"), "Parent task", None).unwrap();

        // Create a child run on the same worktree (simulates a sub-agent)
        let child = mgr
            .create_child_run(Some("w1"), "Child task", None, &parent.id, None)
            .unwrap();

        // latest_run_for_worktree should return only the parent (top-level) run,
        // not the child, because it filters with `parent_run_id IS NULL`.
        let latest = mgr.latest_run_for_worktree("w1").unwrap().unwrap();
        assert_eq!(
            latest.id, parent.id,
            "should return the top-level run, not the child run"
        );
        assert_ne!(
            latest.id, child.id,
            "child run must be excluded by the parent_run_id IS NULL filter"
        );
    }

    #[test]
    fn test_latest_run_for_worktree_returns_newest_top_level() {
        let conn = setup_db();
        let mgr = AgentManager::new(&conn);

        // Create two top-level runs for the same worktree
        let _older = mgr.create_run(Some("w1"), "Older task", None).unwrap();
        let newer = mgr.create_run(Some("w1"), "Newer task", None).unwrap();

        // Also create a child of the newer run
        let _child = mgr
            .create_child_run(Some("w1"), "Child of newer", None, &newer.id, None)
            .unwrap();

        let latest = mgr.latest_run_for_worktree("w1").unwrap().unwrap();
        assert_eq!(
            latest.id, newer.id,
            "should return the newest top-level run"
        );
    }

    #[test]
    fn test_latest_run_for_worktree_empty() {
        let conn = setup_db();
        let mgr = AgentManager::new(&conn);

        let result = mgr.latest_run_for_worktree("w1").unwrap();
        assert!(result.is_none(), "empty worktree should return None");
    }

    #[test]
    fn test_latest_run_for_worktree_only_child_runs_returns_none() {
        let conn = setup_db();
        let mgr = AgentManager::new(&conn);

        // Create a parent run on w1
        let parent = mgr.create_run(Some("w1"), "Parent task", None).unwrap();

        // Create a child run on w2, parented to the w1 run
        let _child = mgr
            .create_child_run(Some("w2"), "Child task", None, &parent.id, None)
            .unwrap();

        // w2 only has a child run — parent_run_id IS NULL filter should exclude it
        let result = mgr.latest_run_for_worktree("w2").unwrap();
        assert!(
            result.is_none(),
            "worktree with only child runs should return None"
        );
    }

    #[test]
    fn test_latest_run_for_worktree_skips_a_newer_child() {
        let conn = setup_db();
        let mgr = AgentManager::new(&conn);

        // Create a top-level parent run on w1
        let parent = mgr.create_run(Some("w1"), "Parent task", None).unwrap();

        // Create a child run on w1 (newer) parented to the same parent
        mgr.create_child_run(Some("w1"), "Child task", None, &parent.id, None)
            .unwrap();

        // latest_run_for_worktree filters to top-level only — returns the parent
        let top_level_latest = mgr.latest_run_for_worktree("w1").unwrap().unwrap();
        assert_eq!(
            top_level_latest.id, parent.id,
            "latest_run_for_worktree should return the parent (newest top-level)"
        );
    }

    #[test]
    fn repo_scoped_queries_skip_interactive_main_checkout_runs() {
        let conn = setup_db();
        let mgr = AgentManager::new(&conn);
        let interactive = |id: &str, started_at: &str| {
            crate::test_helpers::insert_test_agent_run_with(
                &conn,
                &crate::test_helpers::TestAgentRun {
                    id,
                    worktree_id: None,
                    session_id: Some(id),
                    status: "idle",
                    runtime: INTERACTIVE_RUNTIME,
                    parent_run_id: None,
                    started_at,
                },
            );
            mgr.create_event(id, "prompt", "mine", started_at, None)
                .unwrap();
        };

        // Only an interactive run: the repo has no agent run.
        interactive("int-1", "2098-01-01T00:00:00Z");
        assert!(mgr.list_all_repo_events_by_repo().unwrap().is_empty());

        // A newer interactive run never hides the headless one.
        let headless = mgr.create_repo_run("r1", "Analyse", None).unwrap();
        mgr.create_event(
            &headless.id,
            "text",
            "headless",
            "2024-01-01T00:00:00Z",
            None,
        )
        .unwrap();
        interactive("int-2", "2099-01-01T00:00:00Z");
        let by_repo = mgr.list_all_repo_events_by_repo().unwrap();
        assert_eq!(by_repo["r1"].len(), 1);
        assert_eq!(by_repo["r1"][0].summary, "headless");
    }

    #[test]
    fn delete_main_checkout_runs_only_deletes_that_repos_interactive_main_runs() {
        use crate::test_helpers::{insert_test_agent_run_with, TestAgentRun};
        let conn = setup_db();
        conn.execute(
            "INSERT INTO repos (id, slug, local_path, remote_url, workspace_dir, created_at) \
             VALUES ('r2', 'other-repo', '/tmp/other', 'https://github.com/test/other.git', '/tmp/ws2', '2024-01-01T00:00:00Z')",
            [],
        )
        .unwrap();
        let mgr = AgentManager::new(&conn);
        let seed = |id: &str, worktree_id: Option<&str>, runtime: &str| {
            insert_test_agent_run_with(
                &conn,
                &TestAgentRun {
                    id,
                    worktree_id,
                    session_id: None,
                    status: "completed",
                    runtime,
                    parent_run_id: None,
                    started_at: "2024-01-01T00:00:00Z",
                },
            );
        };
        seed("main-r1", None, INTERACTIVE_RUNTIME);
        seed("wt-r1", Some("w1"), INTERACTIVE_RUNTIME);
        seed("headless-r1", None, "claude");
        // Repo r2's main-checkout session.
        seed("main-r2", None, INTERACTIVE_RUNTIME);
        conn.execute(
            "UPDATE agent_runs SET repo_id = 'r2' WHERE id = 'main-r2'",
            [],
        )
        .unwrap();

        assert_eq!(mgr.delete_main_checkout_runs("r1").unwrap(), 1);

        let mut ids: Vec<String> = conn
            .prepare("SELECT id FROM agent_runs ORDER BY id")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        ids.sort();
        assert_eq!(ids, vec!["headless-r1", "main-r2", "wt-r1"]);
    }

    /// `(id, worktree, status, started_at)` in the order of insertion, which isn't that of the ids.
    /// `w1` has several runs, two of them newest at the same time, `w4` one and `w3` none. `b`
    /// drives a dry run.
    const SEEDED_RUNS: [(&str, Option<&str>, AgentRunStatus, &str); 9] = [
        ("e", Some("w1"), AgentRunStatus::Completed, "2026-01-01"),
        ("d", Some("w1"), AgentRunStatus::Failed, "2026-01-03"),
        ("c", Some("w1"), AgentRunStatus::Running, "2026-01-03"),
        ("b", Some("w1"), AgentRunStatus::Idle, "2026-01-05"),
        ("a", Some("w2"), AgentRunStatus::Cancelled, "2026-01-02"),
        (
            "f",
            Some("w2"),
            AgentRunStatus::WaitingForFeedback,
            "2026-01-01",
        ),
        ("g", Some("w4"), AgentRunStatus::Completed, "2026-01-03"),
        ("i", None, AgentRunStatus::Running, "2026-01-03"),
        ("h", None, AgentRunStatus::Failed, "2026-01-03"),
    ];
    const DRY_RUN_DRIVER: &str = "b";

    fn seeded_runs() -> rusqlite::Connection {
        use crate::test_helpers::{insert_test_agent_run_with, insert_test_worktree, TestAgentRun};
        let conn = setup_db();
        insert_test_worktree(&conn, "w3", "r1", "feat-none", "/tmp/ws/feat-none");
        insert_test_worktree(&conn, "w4", "r1", "feat-one", "/tmp/ws/feat-one");
        for (id, worktree_id, status, started_at) in SEEDED_RUNS {
            insert_test_agent_run_with(
                &conn,
                &TestAgentRun {
                    id,
                    worktree_id,
                    session_id: None,
                    status: status.as_str(),
                    runtime: "claude",
                    parent_run_id: None,
                    started_at,
                },
            );
        }
        conn.execute(
            "INSERT INTO workflow_runs (id, workflow_name, parent_run_id, status, dry_run, started_at) \
             VALUES ('smoke', 'wf', ?1, 'completed', 1, '2026-01-05')",
            [DRY_RUN_DRIVER],
        )
        .unwrap();
        conn
    }

    /// The statement that `latest_runs_by_worktree` had before #4348 gives the same runs.
    #[test]
    fn latest_runs_by_worktree_gives_what_it_gave_before() {
        let conn = seeded_runs();
        let before: std::collections::HashMap<String, String> = crate::db::query_collect(
            &conn,
            "SELECT a.worktree_id, a.id FROM agent_runs a \
             INNER JOIN ( \
                 SELECT worktree_id, MAX(started_at) AS max_started FROM agent_runs \
                 WHERE NOT EXISTS (SELECT 1 FROM workflow_runs wr \
                     WHERE wr.parent_run_id = agent_runs.id AND wr.dry_run = 1) \
                 GROUP BY worktree_id \
             ) latest ON a.worktree_id = latest.worktree_id AND a.started_at = latest.max_started \
             WHERE NOT EXISTS (SELECT 1 FROM workflow_runs wr \
                 WHERE wr.parent_run_id = a.id AND wr.dry_run = 1)",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap()
        .into_iter()
        .collect();
        let now: std::collections::HashMap<String, String> = AgentManager::new(&conn)
            .latest_runs_by_worktree()
            .unwrap()
            .into_iter()
            .map(|(worktree, run)| (worktree, run.id))
            .collect();
        assert_eq!(now, before);
        let expected = [("w1", "c"), ("w2", "a"), ("w4", "g")];
        let expected = expected.map(|(w, r)| (w.to_string(), r.to_string()));
        assert_eq!(now, std::collections::HashMap::from(expected));
    }

    /// Newest first, and runs that started at the same time in the order of insertion.
    #[test]
    fn list_agent_runs_of_every_worktree_keeps_its_order() {
        let conn = seeded_runs();
        let mgr = AgentManager::new(&conn);
        let statuses = [
            None,
            Some(AgentRunStatus::Running),
            Some(AgentRunStatus::WaitingForFeedback),
            Some(AgentRunStatus::Idle),
            Some(AgentRunStatus::Completed),
            Some(AgentRunStatus::Failed),
            Some(AgentRunStatus::Cancelled),
        ];
        for status in statuses {
            for include_dry_run in [false, true] {
                let mut expected: Vec<_> = SEEDED_RUNS
                    .into_iter()
                    .filter(|r| status.is_none_or(|s| r.2 == s))
                    .filter(|r| include_dry_run || r.0 != DRY_RUN_DRIVER)
                    .collect();
                // A stable sort, so it keeps the order of equal times.
                expected.sort_by_key(|r| std::cmp::Reverse(r.3));
                for (limit, offset) in [(50, 0), (1, 0), (2, 1), (3, 3)] {
                    let page: Vec<&str> = expected
                        .iter()
                        .skip(offset)
                        .take(limit)
                        .map(|r| r.0)
                        .collect();
                    let runs = mgr
                        .list_agent_runs(
                            None,
                            None,
                            status.as_ref(),
                            limit,
                            offset,
                            include_dry_run,
                        )
                        .unwrap();
                    let ids: Vec<&str> = runs.iter().map(|r| r.id.as_str()).collect();
                    assert_eq!(
                        ids, page,
                        "{status:?} dry={include_dry_run} {limit}/{offset}"
                    );
                }
            }
        }
    }
}
