//! Reading `feedback_requests`, and closing the requests of a reaped run.
//!
//! Only a Claude session's permission requests are made now, by the session hook
//! (`session/hook.rs`), which also closes them. Agents of workflow steps no longer ask (#4829):
//! a pending row of a run that isn't interactive is one an agent left before 0.56.0.

use chrono::Utc;
use rusqlite::named_params;

use crate::db::{query_collect, sql_placeholders};
use crate::error::Result;

use super::super::db::{optional_row, row_to_feedback_request, FEEDBACK_SELECT};
use super::super::types::FeedbackRequest;
use super::AgentManager;

impl<'a> AgentManager<'a> {
    /// Dismiss every pending feedback request for a run without resuming it.
    ///
    /// Used when a run is reaped: a dead session's permission request can never be answered.
    /// The run's status is left alone.
    pub fn dismiss_pending_feedback_for_run(&self, run_id: &str) -> Result<usize> {
        let now = Utc::now().to_rfc3339();
        let changed = self.conn.execute(
            "UPDATE feedback_requests SET status = 'dismissed', responded_at = :responded_at \
             WHERE run_id = :run_id AND status = 'pending'",
            named_params! { ":responded_at": now, ":run_id": run_id },
        )?;
        Ok(changed)
    }

    /// Get the pending feedback request for a run (if any).
    pub fn pending_feedback_for_run(&self, run_id: &str) -> Result<Option<FeedbackRequest>> {
        let result = self.conn.query_row(
            &format!(
                "{FEEDBACK_SELECT} WHERE run_id = :run_id AND status = 'pending' \
                 ORDER BY created_at DESC LIMIT 1"
            ),
            named_params! { ":run_id": run_id },
            row_to_feedback_request,
        );

        optional_row(result)
    }

    /// Batch-fetch pending feedback requests for multiple run IDs at once.
    /// Returns a map of run_id → FeedbackRequest (most recent pending per run).
    pub fn pending_feedback_for_runs(
        &self,
        run_ids: &[&str],
    ) -> Result<std::collections::HashMap<String, FeedbackRequest>> {
        if run_ids.is_empty() {
            return Ok(std::collections::HashMap::new());
        }
        let sql = format!(
            "{FEEDBACK_SELECT} WHERE run_id IN ({}) AND status = 'pending' \
             ORDER BY created_at DESC",
            sql_placeholders(run_ids.len())
        );
        let params: Vec<&dyn rusqlite::types::ToSql> = run_ids
            .iter()
            .map(|id| id as &dyn rusqlite::types::ToSql)
            .collect();
        let all: Vec<FeedbackRequest> =
            query_collect(self.conn, &sql, params.as_slice(), row_to_feedback_request)?;
        // Keep only the most recent pending per run (already ordered by created_at DESC).
        let mut map = std::collections::HashMap::new();
        for fb in all {
            map.entry(fb.run_id.clone()).or_insert(fb);
        }
        Ok(map)
    }

    /// Get a feedback request by ID. Only the tests read a request back this way.
    #[cfg(test)]
    pub(crate) fn get_feedback(&self, feedback_id: &str) -> Result<Option<FeedbackRequest>> {
        let result = self.conn.query_row(
            &format!("{FEEDBACK_SELECT} WHERE id = :id"),
            named_params! { ":id": feedback_id },
            row_to_feedback_request,
        );

        optional_row(result)
    }

    /// List all feedback requests for a run, newest first.
    pub fn list_feedback_for_run(&self, run_id: &str) -> Result<Vec<FeedbackRequest>> {
        query_collect(
            self.conn,
            &format!("{FEEDBACK_SELECT} WHERE run_id = :run_id ORDER BY created_at DESC"),
            named_params! { ":run_id": run_id },
            row_to_feedback_request,
        )
    }

    /// List the pending requests of Claude sessions (interactive runs), newest first: the
    /// permission requests the `feedback.requested` hook event and the `feedback_requested` live
    /// event announce. A pending row an agent left before 0.56.0 isn't listed.
    pub fn list_all_pending_feedback_requests(&self) -> Result<Vec<FeedbackRequest>> {
        query_collect(
            self.conn,
            &format!(
                "{FEEDBACK_SELECT} WHERE status = 'pending' \
                 AND EXISTS (SELECT 1 FROM agent_runs a \
                             WHERE a.id = feedback_requests.run_id AND a.runtime = :runtime) \
                 ORDER BY created_at DESC"
            ),
            named_params! { ":runtime": crate::agent::INTERACTIVE_RUNTIME },
            row_to_feedback_request,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::super::setup_db;
    use super::super::AgentManager;
    use crate::agent::status::FeedbackStatus;
    use crate::test_helpers::{insert_pending_request, insert_pre_upgrade_question};

    const AT: &str = "2027-01-01T10:00:00Z";

    #[test]
    fn test_pending_feedback_for_run() {
        let conn = setup_db();
        let mgr = AgentManager::new(&conn);

        let run = mgr.create_run(Some("w1"), "Fix the bug", None).unwrap();

        assert!(mgr.pending_feedback_for_run(&run.id).unwrap().is_none());

        let id = insert_pending_request(&conn, &run.id, "Allow Bash?", AT);
        let pending = mgr.pending_feedback_for_run(&run.id).unwrap().unwrap();
        assert_eq!(pending.id, id);

        assert_eq!(mgr.dismiss_pending_feedback_for_run(&run.id).unwrap(), 1);
        assert!(mgr.pending_feedback_for_run(&run.id).unwrap().is_none());
    }

    #[test]
    fn test_list_feedback_for_run() {
        let conn = setup_db();
        let mgr = AgentManager::new(&conn);

        let run = mgr.create_run(Some("w1"), "Fix the bug", None).unwrap();

        insert_pending_request(&conn, &run.id, "Question 1", "2027-01-01T10:00:00Z");
        mgr.dismiss_pending_feedback_for_run(&run.id).unwrap();
        insert_pending_request(&conn, &run.id, "Question 2", "2027-01-01T10:01:00Z");

        let all = mgr.list_feedback_for_run(&run.id).unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].prompt, "Question 2");
        assert_eq!(all[0].status, FeedbackStatus::Pending);
        assert_eq!(all[1].prompt, "Question 1");
        assert_eq!(all[1].status, FeedbackStatus::Dismissed);

        let run2 = mgr.create_run(Some("w2"), "Other task", None).unwrap();
        assert!(mgr.list_feedback_for_run(&run2.id).unwrap().is_empty());
    }

    #[test]
    fn test_feedback_cascade_delete_on_run_removal() {
        let conn = setup_db();
        let mgr = AgentManager::new(&conn);

        let run = mgr.create_run(Some("w1"), "Fix the bug", None).unwrap();
        let id = insert_pending_request(&conn, &run.id, "Approve?", AT);

        conn.execute(
            "DELETE FROM agent_runs WHERE id = :id",
            rusqlite::named_params! { ":id": run.id },
        )
        .unwrap();

        assert!(mgr.get_feedback(&id).unwrap().is_none());
    }

    #[test]
    fn list_all_pending_feedback_requests_empty() {
        let conn = setup_db();
        let mgr = AgentManager::new(&conn);
        let requests = mgr.list_all_pending_feedback_requests().unwrap();
        assert!(requests.is_empty(), "no feedback requests should exist yet");
    }

    #[test]
    fn list_all_pending_feedback_requests_returns_pending_only() {
        let conn = setup_db();
        let mgr = AgentManager::new(&conn);
        let run = mgr.create_run(Some("w1"), "test prompt", None).unwrap();

        let req1 = insert_pending_request(&conn, &run.id, "question 1", AT);
        let req2 = insert_pending_request(&conn, &run.id, "question 2", AT);
        let req3 = insert_pending_request(&conn, &run.id, "question 3", AT);
        conn.execute(
            "UPDATE feedback_requests SET status = 'dismissed' WHERE id = ?1",
            [&req3],
        )
        .unwrap();

        let pending = mgr.list_all_pending_feedback_requests().unwrap();
        assert_eq!(pending.len(), 2, "only pending requests should be returned");
        let ids: Vec<_> = pending.iter().map(|r| r.id.as_str()).collect();
        assert!(ids.contains(&req1.as_str()));
        assert!(ids.contains(&req2.as_str()));
    }

    #[test]
    fn list_all_pending_feedback_requests_across_runs() {
        let conn = setup_db();
        let mgr = AgentManager::new(&conn);
        let run1 = mgr.create_run(Some("w1"), "run 1", None).unwrap();
        let run2 = mgr.create_run(Some("w2"), "run 2", None).unwrap();

        insert_pending_request(&conn, &run1.id, "from run 1", AT);
        insert_pending_request(&conn, &run2.id, "from run 2", AT);

        let pending = mgr.list_all_pending_feedback_requests().unwrap();
        assert_eq!(
            pending.len(),
            2,
            "pending requests from all runs should be returned"
        );
    }

    #[test]
    fn a_pending_request_an_agent_left_before_the_upgrade_is_not_listed_and_stays() {
        let conn = setup_db();
        let mgr = AgentManager::new(&conn);
        let run = mgr.create_run(Some("w1"), "Fix the bug", None).unwrap();
        assert_ne!(run.runtime, crate::agent::INTERACTIVE_RUNTIME);
        let id = insert_pre_upgrade_question(&conn, &run.id, "Which base?", AT);

        assert!(mgr.list_all_pending_feedback_requests().unwrap().is_empty());
        let row = mgr.get_feedback(&id).unwrap().unwrap();
        assert_eq!(row.status, FeedbackStatus::Pending);
    }
}
