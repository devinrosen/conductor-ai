use std::collections::HashMap;

use rusqlite::named_params;

use crate::db::query_collect;
use crate::error::Result;

use super::super::db::{row_to_plan_step, AGENT_RUN_STEPS_SELECT};
use super::super::types::{AgentRun, PlanStep};
use super::AgentManager;

impl<'a> AgentManager<'a> {
    /// Get all plan steps for a run, ordered by position.
    pub fn get_run_steps(&self, run_id: &str) -> Result<Vec<PlanStep>> {
        query_collect(
            self.conn,
            &format!("{AGENT_RUN_STEPS_SELECT} WHERE run_id = :run_id ORDER BY position ASC"),
            named_params! { ":run_id": run_id },
            row_to_plan_step,
        )
    }

    /// Populate the `plan` field on a slice of runs from the steps table.
    pub(super) fn populate_plans(&self, runs: &mut [AgentRun]) -> Result<()> {
        if runs.is_empty() {
            return Ok(());
        }

        // Build a set of run IDs and fetch all steps at once.
        let ids: Vec<&str> = runs.iter().map(|r| r.id.as_str()).collect();
        let placeholders = crate::db::sql_placeholders(ids.len());
        let sql = format!(
            "{AGENT_RUN_STEPS_SELECT} WHERE run_id IN ({placeholders}) ORDER BY position ASC"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(&ids), |row| {
            let run_id: String = row.get("run_id")?;
            let step = row_to_plan_step(row)?;
            Ok((run_id, step))
        })?;

        let mut steps_map: HashMap<String, Vec<PlanStep>> = HashMap::new();
        for row in rows {
            let (run_id, step) = row?;
            steps_map.entry(run_id).or_default().push(step);
        }

        for run in runs.iter_mut() {
            if let Some(steps) = steps_map.remove(&run.id) {
                run.plan = if steps.is_empty() { None } else { Some(steps) };
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::super::setup_db;
    use super::super::AgentManager;
    use crate::agent::status::StepStatus;
    use crate::agent::types::PlanStep;
    use crate::test_helpers::insert_test_plan_step;

    #[test]
    fn test_plan_roundtrip() {
        let conn = setup_db();
        let mgr = AgentManager::new(&conn);

        let run = mgr.create_run(Some("w1"), "Fix the bug", None).unwrap();
        insert_test_plan_step(&conn, &run.id, 0, "Do the thing", StepStatus::Completed);
        insert_test_plan_step(&conn, &run.id, 1, "Check it", StepStatus::Pending);

        let latest = mgr.latest_runs_by_worktree().unwrap().remove("w1").unwrap();
        let fetched = mgr.get_run(&run.id).unwrap().unwrap();
        for plan in [latest.plan.unwrap(), fetched.plan.unwrap()] {
            assert_eq!(plan.len(), 2);
            assert!(plan[0].id.is_some());
            assert_eq!(plan[0].description, "Do the thing");
            assert_eq!(plan[0].status, StepStatus::Completed);
            assert!(plan[0].done);
            assert_eq!(plan[1].description, "Check it");
            assert_eq!(plan[1].status, StepStatus::Pending);
            assert!(!plan[1].done);
        }
    }

    #[test]
    fn test_populate_plans_with_and_without_steps() {
        let conn = setup_db();
        let mgr = AgentManager::new(&conn);

        let old = mgr.create_run(Some("w1"), "Old run", None).unwrap();
        insert_test_plan_step(&conn, &old.id, 0, "Old step", StepStatus::Pending);
        let new = mgr.create_run(Some("w1"), "New run", None).unwrap();

        let mut runs = vec![old, new];
        mgr.populate_plans(&mut runs).unwrap();
        assert_eq!(runs[0].plan.as_ref().unwrap()[0].description, "Old step");
        assert!(runs[1].plan.is_none());
    }

    #[test]
    fn test_get_run_steps_ordering() {
        let conn = setup_db();
        let mgr = AgentManager::new(&conn);

        let run = mgr.create_run(Some("w1"), "Fix the bug", None).unwrap();
        for (position, description) in [(2, "Third"), (0, "First"), (1, "Second")] {
            insert_test_plan_step(&conn, &run.id, position, description, StepStatus::Pending);
        }

        let stored = mgr.get_run_steps(&run.id).unwrap();
        let got: Vec<_> = stored
            .iter()
            .map(|s| (s.position, s.description.as_str()))
            .collect();
        assert_eq!(
            got,
            [(Some(0), "First"), (Some(1), "Second"), (Some(2), "Third")]
        );
    }

    #[test]
    fn test_needs_resume_failed_with_incomplete_plan() {
        let conn = setup_db();
        let mgr = AgentManager::new(&conn);

        let run = mgr.create_run(Some("w1"), "Fix the bug", None).unwrap();
        insert_test_plan_step(&conn, &run.id, 0, "Investigate", StepStatus::Completed);
        insert_test_plan_step(&conn, &run.id, 1, "Write fix", StepStatus::Pending);
        insert_test_plan_step(&conn, &run.id, 2, "Write tests", StepStatus::Pending);
        mgr.update_run_session_id(&run.id, "sess-abc").unwrap();
        mgr.update_run_failed(&run.id, "Context exhausted").unwrap();

        let fetched = mgr.get_run(&run.id).unwrap().unwrap();
        assert!(fetched.needs_resume());
        assert!(fetched.has_incomplete_plan_steps());
        assert_eq!(fetched.incomplete_plan_steps().len(), 2);
        assert_eq!(fetched.session_id.as_deref(), Some("sess-abc"));
    }

    #[test]
    fn test_needs_resume_cancelled_with_incomplete_plan() {
        let conn = setup_db();
        let mgr = AgentManager::new(&conn);

        let run = mgr.create_run(Some("w1"), "Fix the bug", None).unwrap();
        insert_test_plan_step(&conn, &run.id, 0, "Step 1", StepStatus::Completed);
        insert_test_plan_step(&conn, &run.id, 1, "Step 2", StepStatus::Pending);
        mgr.update_run_session_id(&run.id, "sess-xyz").unwrap();
        mgr.update_run_cancelled(&run.id).unwrap();

        let fetched = mgr.get_run(&run.id).unwrap().unwrap();
        assert!(fetched.needs_resume());
        assert_eq!(fetched.incomplete_plan_steps().len(), 1);
    }

    #[test]
    fn test_no_needs_resume_completed_run() {
        let conn = setup_db();
        let mgr = AgentManager::new(&conn);

        let run = mgr.create_run(Some("w1"), "Fix the bug", None).unwrap();
        insert_test_plan_step(&conn, &run.id, 0, "Step 1", StepStatus::Pending);
        mgr.update_run_completed(
            &run.id,
            Some("sess-123"),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap();

        let fetched = mgr.get_run(&run.id).unwrap().unwrap();
        assert!(!fetched.needs_resume());
    }

    #[test]
    fn test_no_needs_resume_no_session_id() {
        let conn = setup_db();
        let mgr = AgentManager::new(&conn);

        let run = mgr.create_run(Some("w1"), "Fix the bug", None).unwrap();
        insert_test_plan_step(&conn, &run.id, 0, "Step 1", StepStatus::Pending);
        // Fail without ever getting a session_id (e.g. spawn failure)
        mgr.update_run_failed(&run.id, "Failed to spawn").unwrap();

        let fetched = mgr.get_run(&run.id).unwrap().unwrap();
        assert!(!fetched.needs_resume()); // No session_id means can't resume
    }

    #[test]
    fn test_no_needs_resume_all_steps_done() {
        let conn = setup_db();
        let mgr = AgentManager::new(&conn);

        let run = mgr.create_run(Some("w1"), "Fix the bug", None).unwrap();
        insert_test_plan_step(&conn, &run.id, 0, "Step 1", StepStatus::Completed);
        mgr.update_run_session_id(&run.id, "sess-123").unwrap();
        mgr.update_run_failed(&run.id, "Some error").unwrap();

        let fetched = mgr.get_run(&run.id).unwrap().unwrap();
        assert!(!fetched.needs_resume()); // All steps done, nothing to resume
    }

    #[test]
    fn test_build_resume_prompt() {
        use crate::agent::status::AgentRunStatus;
        use crate::agent::types::AgentRun;

        let run = AgentRun {
            id: "test".to_string(),
            worktree_id: Some("w1".to_string()),
            repo_id: None,
            session_id: Some("sess-abc".to_string()),
            prompt: "Fix the bug".to_string(),
            status: AgentRunStatus::Failed,
            result_text: None,
            cost_usd: None,
            num_turns: None,
            duration_ms: None,
            started_at: "2024-01-01T00:00:00Z".to_string(),
            ended_at: None,
            log_file: None,
            model: None,
            plan: Some(vec![
                PlanStep {
                    description: "Investigate".to_string(),
                    done: true,
                    ..Default::default()
                },
                PlanStep {
                    description: "Write fix".to_string(),
                    ..Default::default()
                },
                PlanStep {
                    description: "Write tests".to_string(),
                    ..Default::default()
                },
            ]),
            parent_run_id: None,
            input_tokens: None,
            output_tokens: None,
            cache_read_input_tokens: None,
            cache_creation_input_tokens: None,
            bot_name: None,
            subprocess_pid: None,
            runtime: "claude".to_string(),
            idle_since: None,
            subprocess_started_at: None,
            usage_estimated: false,
        };

        let prompt = run.build_resume_prompt();
        assert!(prompt.contains("Continue where you left off"));
        assert!(prompt.contains("1. Write fix"));
        assert!(prompt.contains("2. Write tests"));
        assert!(!prompt.contains("Investigate")); // Done step should not appear
    }
}
