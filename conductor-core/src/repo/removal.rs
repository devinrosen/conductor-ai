//! Removing a registered repo (#4586): what a removal deletes, what keeps it from happening, and
//! the removal itself. The CLI, the MCP tool, the TUI and the API call [`remove_repo`].

use rusqlite::{named_params, Connection, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};

use crate::db::query_collect;
use crate::error::{ConductorError, Result};
use crate::private_names::{RepoVisibility, VisibilitySource};
pub use crate::refusals::{RemovalBlocker, RepoInUse};

/// What removing a repo deletes, and what keeps it from being removed now.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct RepoRemoval {
    pub repo_id: String,
    pub slug: String,
    /// Whether the repo is private on GitHub, as far as conductor knows it already; `None`
    /// when it doesn't know, or the repo isn't on GitHub. A private repo's names stop being
    /// checked once it is removed (`docs/private-names.md`).
    pub private: Option<bool>,
    /// What the removal deletes; after a removal, what it deleted.
    pub deletes: RemovalCounts,
    /// What keeps the repo from being removed now; empty when it can be.
    pub blockers: Vec<RemovalBlocker>,
}

/// The rows a removal deletes with the repo. The folder on disk stays.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct RemovalCounts {
    pub tickets: u64,
    /// Worktree records; their folders stay.
    pub worktrees: u64,
    pub workflow_runs: u64,
    pub agent_runs: u64,
}

impl RepoRemoval {
    /// The line `conductor repo unregister` and the MCP tool show after a removal.
    pub fn deleted_line(&self) -> String {
        let d = &self.deletes;
        format!(
            "Deleted with it: {} tickets, {} worktree records, {} workflow runs, {} agent runs. \
             The folder on disk stays.",
            d.tickets, d.worktrees, d.workflow_runs, d.agent_runs
        )
    }
}

/// The agent runs and the workflow runs a removal of `?1` deletes: the agent runs of the repo or
/// of its worktrees; the workflow runs of the repo, of its worktrees or of its tickets, those of
/// the agent runs above, and their child runs. The delete removes them itself, because
/// `workflow_runs.repo_id`, `.ticket_id`, `.parent_workflow_run_id` and `agent_runs.repo_id`
/// have no cascade.
const DOOMED_RUNS: &str = "WITH RECURSIVE \
     doomed_agents(id) AS ( \
         SELECT id FROM agent_runs WHERE repo_id = ?1 \
         UNION SELECT id FROM agent_runs \
             WHERE worktree_id IN (SELECT id FROM worktrees WHERE repo_id = ?1) \
     ), \
     doomed_runs(id) AS ( \
         SELECT id FROM workflow_runs WHERE repo_id = ?1 \
         UNION SELECT id FROM workflow_runs \
             WHERE worktree_id IN (SELECT id FROM worktrees WHERE repo_id = ?1) \
         UNION SELECT id FROM workflow_runs \
             WHERE ticket_id IN (SELECT id FROM tickets WHERE repo_id = ?1) \
         UNION SELECT id FROM workflow_runs \
             WHERE parent_run_id IN (SELECT id FROM doomed_agents) \
         UNION SELECT w.id FROM doomed_runs d \
             JOIN workflow_runs w ON w.parent_workflow_run_id = d.id \
     )";

/// Whose blockers are asked for: a repo's (its own work and that of its worktrees), or one
/// worktree's (#4827).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BlockerScope<'a> {
    Repo(&'a str),
    Worktree(&'a str),
}

/// Which repo a removal is about: by its name, or by its id (the API's).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepoKey<'a> {
    Slug(&'a str),
    Id(&'a str),
}

impl<'a> From<&'a str> for RepoKey<'a> {
    fn from(slug: &'a str) -> Self {
        RepoKey::Slug(slug)
    }
}

impl<'a> From<&'a String> for RepoKey<'a> {
    fn from(slug: &'a String) -> Self {
        RepoKey::Slug(slug)
    }
}

/// The repo's id, slug and remote, or `RepoNotFound`: one query, whichever the key.
fn find(conn: &Connection, key: RepoKey<'_>) -> Result<(String, String, String)> {
    let (column, value) = match key {
        RepoKey::Slug(v) => ("slug", v),
        RepoKey::Id(v) => ("id", v),
    };
    conn.query_row(
        &format!("SELECT id, slug, remote_url FROM repos WHERE {column} = ?1"),
        [value],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )
    .optional()?
    .ok_or_else(|| ConductorError::RepoNotFound {
        slug: value.to_string(),
    })
}

/// What removing the repo `slug` would delete, and what keeps it from being removed now.
/// `private` comes from what `visibility` knows already: this never asks `gh`.
pub fn removal<'a>(
    conn: &Connection,
    repo: impl Into<RepoKey<'a>>,
    visibility: &dyn VisibilitySource,
) -> Result<RepoRemoval> {
    let (repo_id, slug, remote_url) = find(conn, repo.into())?;
    let queue = queue_blockers(conn, BlockerScope::Repo(&repo_id))?;
    removal_with(conn, repo_id, remote_url, &slug, visibility, queue)
}

/// [`removal`] with the blockers from the queue read already: the queue's store opens a
/// transaction of its own, so it can't be read inside one.
fn removal_with(
    conn: &Connection,
    repo_id: String,
    remote_url: String,
    slug: &str,
    visibility: &dyn VisibilitySource,
    queue: Vec<RemovalBlocker>,
) -> Result<RepoRemoval> {
    let private = crate::github::parse_github_remote(&remote_url)
        .and_then(|(owner, name)| visibility.known(&owner, &name))
        .map(|v| v == RepoVisibility::Private);
    let mut blockers = queue;
    blockers.extend(run_blockers(conn, BlockerScope::Repo(&repo_id))?);
    Ok(RepoRemoval {
        deletes: counts(conn, &repo_id)?,
        blockers,
        repo_id,
        slug: slug.to_string(),
        private,
    })
}

/// Remove the repo `slug` with its tickets, worktree records, and workflow and agent runs. The
/// folders on disk stay.
///
/// Refused with [`ConductorError::RepoInUse`] while the repo has a queue item that isn't
/// finished, or a workflow or agent run that hasn't ended (one at a gate or paused included);
/// then nothing is changed. The check and the delete are one transaction. The queue items of the
/// repo that are finished go with it.
pub fn remove_repo<'a>(
    conn: &Connection,
    repo: impl Into<RepoKey<'a>>,
    visibility: &dyn VisibilitySource,
) -> Result<RepoRemoval> {
    let (repo_id, slug, remote_url) = find(conn, repo.into())?;
    let queue = queue_blockers(conn, BlockerScope::Repo(&repo_id))?;
    let tx = rusqlite::Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    let removal = removal_with(&tx, repo_id, remote_url, &slug, visibility, queue)?;
    if !removal.blockers.is_empty() {
        return Err(ConductorError::RepoInUse(Box::new(RepoInUse {
            slug: removal.slug,
            blockers: removal.blockers,
        })));
    }
    tx.execute(
        &format!(
            "{DOOMED_RUNS} DELETE FROM workflow_runs WHERE id IN (SELECT id FROM doomed_runs)"
        ),
        [&removal.repo_id],
    )?;
    tx.execute(
        &format!("{DOOMED_RUNS} DELETE FROM agent_runs WHERE id IN (SELECT id FROM doomed_agents)"),
        [&removal.repo_id],
    )?;
    tx.execute(
        "DELETE FROM repos WHERE id = :id",
        named_params! { ":id": removal.repo_id },
    )?;
    tx.commit()?;
    crate::queue::forget_deleted_tickets(conn, &format!("unregistering {slug}"));
    Ok(removal)
}

fn counts(conn: &Connection, repo_id: &str) -> Result<RemovalCounts> {
    let count = |sql: &str| -> Result<u64> {
        let n: i64 = conn.query_row(sql, [repo_id], |row| row.get(0))?;
        Ok(u64::try_from(n).unwrap_or(0))
    };
    Ok(RemovalCounts {
        tickets: count("SELECT COUNT(*) FROM tickets WHERE repo_id = ?1")?,
        worktrees: count("SELECT COUNT(*) FROM worktrees WHERE repo_id = ?1")?,
        workflow_runs: count(&format!("{DOOMED_RUNS} SELECT COUNT(*) FROM doomed_runs"))?,
        agent_runs: count(&format!("{DOOMED_RUNS} SELECT COUNT(*) FROM doomed_agents"))?,
    })
}

/// The queue items in `scope` that aren't finished (a failed one included): those of the repo, or
/// those that have the worktree.
pub(crate) fn queue_blockers(
    conn: &Connection,
    scope: BlockerScope<'_>,
) -> Result<Vec<RemovalBlocker>> {
    Ok(crate::queue::list_live_items(conn)?
        .into_iter()
        .filter(|item| match scope {
            BlockerScope::Repo(id) => item.repo_id == id,
            BlockerScope::Worktree(id) => item.worktree_id.as_deref() == Some(id),
        })
        .filter(|item| !item.state.is_finished())
        .map(|item| RemovalBlocker::QueueItem {
            ticket: item.label(),
            state: item.state.to_string(),
            id: item.id,
        })
        .collect())
}

/// The workflow and agent runs in `scope` that haven't ended.
pub(crate) fn run_blockers(
    conn: &Connection,
    scope: BlockerScope<'_>,
) -> Result<Vec<RemovalBlocker>> {
    let mut blockers = Vec::new();
    blockers.extend(
        super::unfinished_workflow_runs(conn, scope)?
            .into_iter()
            .map(|run| RemovalBlocker::WorkflowRun {
                status: if run.paused {
                    "paused".to_string()
                } else {
                    run.status
                },
                id: run.id,
                workflow: run.workflow_name,
            }),
    );

    let active = crate::agent::status::ACTIVE_STATUSES_SQL;
    let (sql, id) = match scope {
        BlockerScope::Repo(id) => (
            format!(
                "SELECT id, status, started_at FROM agent_runs \
                 WHERE repo_id = ?1 AND +status IN {active} \
                 UNION SELECT id, status, started_at FROM agent_runs \
                 WHERE worktree_id IN (SELECT id FROM worktrees WHERE repo_id = ?1) \
                   AND +status IN {active} \
                 ORDER BY started_at"
            ),
            id,
        ),
        BlockerScope::Worktree(id) => (
            format!(
                "SELECT id, status FROM agent_runs \
                 WHERE worktree_id = ?1 AND +status IN {active} ORDER BY started_at"
            ),
            id,
        ),
    };
    blockers.extend(query_collect(conn, &sql, [id], |row| {
        Ok(RemovalBlocker::AgentRun {
            id: row.get(0)?,
            status: row.get(1)?,
        })
    })?);
    Ok(blockers)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::private_names::FixedVisibility;
    use crate::test_helpers::{create_test_conn, insert_test_repo, insert_test_worktree};

    fn none() -> FixedVisibility {
        FixedVisibility::default()
    }

    fn rows(conn: &Connection, table: &str) -> i64 {
        conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
            .unwrap()
    }

    /// Repo `r1` (`test-repo`) with a worktree, a ticket, a completed workflow run in the
    /// worktree with its driver agent run, and `r2` with a ticket of its own. Foreign keys on.
    fn repo_with_history() -> Connection {
        let conn = create_test_conn();
        insert_test_repo(&conn, "r1", "test-repo", "/tmp/repo");
        insert_test_worktree(&conn, "w1", "r1", "feat-test", "/tmp/ws/feat-test");
        crate::queue::insert_item(&conn, "r2", "7");
        crate::test_helpers::seed_workflow_run_on_worktree(
            &conn,
            "w1",
            "ticket-to-pr",
            crate::workflow::WorkflowRunStatus::Completed,
            None,
            None,
        );
        conn.execute(
            "UPDATE agent_runs SET status = 'completed' WHERE worktree_id = 'w1'",
            [],
        )
        .unwrap();
        crate::tickets::TicketSyncer::new(&conn)
            .upsert_tickets("r1", &[crate::test_helpers::make_ticket("41", "a ticket")])
            .unwrap();
        conn
    }

    /// A workflow run of `test-repo` in `status`, directly on the repo and on no worktree.
    fn run_on_repo(conn: &Connection, id: &str, status: &str) {
        crate::test_helpers::insert_test_wf_run(conn, id, "iterate-pr", status, None);
        crate::test_helpers::set_test_wf_run_repo(conn, id, "r1");
    }

    /// The repo, its tickets and its runs are all still there.
    fn assert_nothing_changed(conn: &Connection, before: &RepoRemoval) {
        let after = removal(conn, "test-repo", &none()).unwrap();
        assert_eq!(after.deletes, before.deletes);
        assert_eq!(after.repo_id, "r1");
    }

    fn refused(conn: &Connection) -> RepoInUse {
        match remove_repo(conn, "test-repo", &none()) {
            Err(ConductorError::RepoInUse(refusal)) => *refusal,
            other => panic!("expected RepoInUse, got {other:?}"),
        }
    }

    #[test]
    fn the_counts_are_what_the_removal_deletes() {
        let conn = repo_with_history();
        let before = removal(&conn, "test-repo", &none()).unwrap();
        assert_eq!(
            before.deletes,
            RemovalCounts {
                tickets: 1,
                worktrees: 1,
                workflow_runs: 1,
                agent_runs: 1,
            }
        );
        assert!(before.blockers.is_empty());
        let (tickets, worktrees, runs, agents) = (
            rows(&conn, "tickets"),
            rows(&conn, "worktrees"),
            rows(&conn, "workflow_runs"),
            rows(&conn, "agent_runs"),
        );

        let removed = remove_repo(&conn, "test-repo", &none()).unwrap();
        assert_eq!(removed.deletes, before.deletes);
        assert_eq!(rows(&conn, "tickets"), tickets - 1);
        assert_eq!(rows(&conn, "worktrees"), worktrees - 1);
        assert_eq!(rows(&conn, "workflow_runs"), runs - 1);
        assert_eq!(rows(&conn, "agent_runs"), agents - 1);
        assert_eq!(
            removed.deleted_line(),
            "Deleted with it: 1 tickets, 1 worktree records, 1 workflow runs, 1 agent runs. \
             The folder on disk stays."
        );
        // The other repo stays.
        assert_eq!(rows(&conn, "repos"), 1);
    }

    #[test]
    fn a_run_of_the_repo_on_no_worktree_goes_with_it() {
        let conn = repo_with_history();
        conn.execute_batch("PRAGMA foreign_keys = ON;").unwrap();
        let driver = crate::agent::AgentManager::new(&conn)
            .create_repo_run("r1", "workflow", None)
            .unwrap();
        conn.execute(
            "UPDATE agent_runs SET status = 'completed' WHERE id = ?1",
            [&driver.id],
        )
        .unwrap();
        let run = crate::workflow::create_workflow_run_with_targets(
            &conn,
            "release",
            None,
            None,
            Some("r1"),
            &driver.id,
            false,
            "manual",
            None,
            None,
            None,
        )
        .unwrap();
        conn.execute(
            "UPDATE workflow_runs SET status = 'completed' WHERE id = ?1",
            [&run.id],
        )
        .unwrap();

        let removed = remove_repo(&conn, "test-repo", &none()).unwrap();
        assert_eq!(removed.deletes.workflow_runs, 2);
        assert_eq!(removed.deletes.agent_runs, 2);
        assert_eq!(rows(&conn, "workflow_runs"), 0);
    }

    #[test]
    fn refused_for_a_queued_item_and_nothing_changes() {
        let conn = repo_with_history();
        let item = crate::queue::insert_item(&conn, "r1", "41");
        let before = removal(&conn, "test-repo", &none()).unwrap();

        let refusal = refused(&conn);
        assert_eq!(
            refusal.blockers,
            [RemovalBlocker::QueueItem {
                id: item.clone(),
                ticket: "test-repo#41".into(),
                state: "pending".into(),
            }]
        );
        assert_eq!(
            ConductorError::RepoInUse(Box::new(refusal.clone())).to_string(),
            "test-repo is in use: queue item test-repo#41 (pending). Let them finish or cancel \
             them, then remove the repo."
        );
        assert_eq!(ConductorError::RepoInUse(Box::new(refusal)).exit_code(), 38);
        assert_nothing_changed(&conn, &before);

        // Once it is finished, the repo goes, and the item with it.
        crate::queue::edit_item(&conn, &item, |i| i.state = crate::queue::QueueState::Merged)
            .unwrap();
        remove_repo(&conn, "test-repo", &none()).unwrap();
        let live = crate::queue::list_live_items(&conn).unwrap();
        assert!(live.iter().all(|i| i.repo_id != "r1"), "{live:?}");
    }

    #[test]
    fn refused_for_a_running_item() {
        let conn = crate::test_helpers::setup_db();
        crate::test_helpers::insert_test_wf_run(&conn, "done", "ticket-to-pr", "completed", None);
        crate::test_helpers::seed_full_queue(&conn, "r1", "done");
        let before = removal(&conn, "test-repo", &none()).unwrap();
        let refusal = refused(&conn);
        assert!(
            refusal.blockers.iter().any(|b| matches!(
                b,
                RemovalBlocker::QueueItem { state, .. } if state == "running"
            )),
            "{:?}",
            refusal.blockers
        );
        assert_nothing_changed(&conn, &before);
        assert_eq!(slug_of(&conn, "r1").as_deref(), Some("test-repo"));
    }

    fn slug_of(conn: &Connection, id: &str) -> Option<String> {
        conn.query_row("SELECT slug FROM repos WHERE id = ?1", [id], |r| r.get(0))
            .optional()
            .unwrap()
    }

    #[test]
    fn refused_for_a_run_at_a_gate_and_works_once_it_ended() {
        let conn = repo_with_history();
        run_on_repo(&conn, "gated", "waiting");
        conn.execute(
            "UPDATE workflow_runs SET blocked_on = '{\"type\":\"human_approval\"}' \
             WHERE id = 'gated'",
            [],
        )
        .unwrap();
        let before = removal(&conn, "test-repo", &none()).unwrap();
        assert_eq!(
            refused(&conn).blockers,
            [RemovalBlocker::WorkflowRun {
                id: "gated".into(),
                workflow: "iterate-pr".into(),
                status: "waiting".into(),
            }]
        );
        assert_nothing_changed(&conn, &before);

        conn.execute(
            "UPDATE workflow_runs SET status = 'cancelled' WHERE id = 'gated'",
            [],
        )
        .unwrap();
        remove_repo(&conn, "test-repo", &none()).unwrap();
        assert_eq!(slug_of(&conn, "r1"), None);
    }

    #[test]
    fn refused_for_a_paused_run_and_works_once_it_ended() {
        let conn = repo_with_history();
        run_on_repo(&conn, "paused", "waiting");
        conn.execute(
            "UPDATE workflow_runs SET blocked_on = ?1, pause_requested_by = 'sam', \
             pause_requested_at = '2027-01-01T00:00:00Z' WHERE id = 'paused'",
            [crate::test_helpers::paused_by(
                "paused",
                "sam",
                "review",
                "2027-01-01T00:00:00Z",
            )],
        )
        .unwrap();
        let before = removal(&conn, "test-repo", &none()).unwrap();
        let refusal = refused(&conn);
        assert_eq!(
            refusal.blockers,
            [RemovalBlocker::WorkflowRun {
                id: "paused".into(),
                workflow: "iterate-pr".into(),
                status: "paused".into(),
            }]
        );
        assert!(
            refusal
                .message()
                .contains("run paused (iterate-pr, paused)"),
            "{}",
            refusal.message()
        );
        assert_nothing_changed(&conn, &before);

        conn.execute(
            "UPDATE workflow_runs SET status = 'failed' WHERE id = 'paused'",
            [],
        )
        .unwrap();
        remove_repo(&conn, "test-repo", &none()).unwrap();
        assert_eq!(slug_of(&conn, "r1"), None);
    }

    #[test]
    fn refused_for_a_running_agent_and_works_once_it_ended() {
        let conn = repo_with_history();
        crate::test_helpers::insert_test_agent_run(&conn, "agent1", "w1");
        let before = removal(&conn, "test-repo", &none()).unwrap();
        assert_eq!(
            refused(&conn).blockers,
            [RemovalBlocker::AgentRun {
                id: "agent1".into(),
                status: "running".into(),
            }]
        );
        assert_nothing_changed(&conn, &before);

        conn.execute(
            "UPDATE agent_runs SET status = 'completed' WHERE id = 'agent1'",
            [],
        )
        .unwrap();
        let removed = remove_repo(&conn, "test-repo", &none()).unwrap();
        assert_eq!(removed.deletes.agent_runs, 2);
        assert_eq!(slug_of(&conn, "r1"), None);
    }

    #[test]
    fn an_unknown_repo_is_not_found() {
        let conn = create_test_conn();
        assert!(matches!(
            removal(&conn, "ghost", &none()),
            Err(ConductorError::RepoNotFound { .. })
        ));
        assert!(matches!(
            remove_repo(&conn, "ghost", &none()),
            Err(ConductorError::RepoNotFound { .. })
        ));
    }

    #[test]
    fn private_is_what_the_source_knows_and_null_off_github() {
        let conn = create_test_conn();
        insert_test_repo(&conn, "r1", "test-repo", "/tmp/repo");
        let known = FixedVisibility::default()
            .with("test/test-repo", RepoVisibility::Private)
            .with("acme/open", RepoVisibility::Public);
        let remote = |url: &str| {
            conn.execute("UPDATE repos SET remote_url = ?1 WHERE id = 'r1'", [url])
                .unwrap();
            removal(&conn, "test-repo", &known).unwrap().private
        };
        assert_eq!(remote("https://github.com/test/test-repo.git"), Some(true));
        assert_eq!(remote("git@github.com:acme/open.git"), Some(false));
        assert_eq!(remote("https://github.com/acme/never-read"), None);
        assert_eq!(remote("https://gitlab.com/acme/open.git"), None);
    }
}
