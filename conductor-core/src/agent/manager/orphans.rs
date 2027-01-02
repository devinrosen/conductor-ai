use crate::db::{active_workflow_parent_run_ids, query_collect};
use crate::error::Result;
use crate::workflow::manager::lease::ExpiredLeases;
use crate::workflow::run_figures::record_missing_best_effort;

use super::super::db::{row_to_agent_run, AGENT_RUN_SELECT};
use super::super::log_parsing::try_recover_from_log;
use super::super::types::AgentRun;
use super::AgentManager;

/// How long a `pending` run may wait for its process before it counts as never started.
const NEVER_STARTED_AFTER_MINS: i64 = 10;

/// How old an active agent run without a process id must be before it counts as an orphan.
///
/// Covers the gap between a child run's agent-run insert and its workflow-run insert (#4568),
/// and the gap before the run's process id is stored. A later sweep reaps the run if it is still
/// without a process id and an active workflow.
const ORPHAN_MIN_AGE_SECS: i64 = 60;

/// Whether a run that started at `started_at` is younger than [`ORPHAN_MIN_AGE_SECS`] at `now`.
/// A start after `now` counts as young. A start time that doesn't parse doesn't, so a malformed
/// row is reaped as before instead of staying active forever.
fn too_young_to_reap(started_at: &str, now: chrono::DateTime<chrono::Utc>) -> bool {
    match chrono::DateTime::parse_from_rfc3339(started_at) {
        Ok(started) => {
            now.signed_duration_since(started.with_timezone(&chrono::Utc))
                < chrono::Duration::seconds(ORPHAN_MIN_AGE_SECS)
        }
        Err(e) => {
            tracing::debug!("reap_orphaned_runs: started_at {started_at:?} doesn't parse: {e}");
            false
        }
    }
}

/// `error` of a `pending` run whose process never took it.
const NEVER_STARTED_MSG: &str = "the run's process never started it";

/// SQL condition: the agent run of a workflow run has ended. False when that agent run no longer
/// exists. It looks up the one parent; a list of the ended agent runs would be most of the table.
const PARENT_RUN_ENDED: &str = "EXISTS (SELECT 1 FROM agent_runs p \
     WHERE p.id = workflow_runs.parent_run_id \
       AND p.status IN ('failed', 'completed', 'cancelled'))";

impl<'a> AgentManager<'a> {
    /// Reap one orphaned run.
    ///
    /// Dismisses the run's pending feedback requests: a dead session's permission request can
    /// never be answered.
    /// For interactive runs (RFC 021) there is no stream-json log to recover from, so the run
    /// is marked `failed` keeping its `result_text`, and `fail_msg` is recorded as a `system`
    /// event. Otherwise tries `try_recover_from_log` first and, if no result is found, marks
    /// the run as `failed` with `fail_msg`.
    /// Either way, cascades the failure to any associated `workflow_runs` whose
    /// `parent_run_id` points to this agent run.
    fn reap_one(
        &self,
        run: &AgentRun,
        fail_msg: &str,
        now: chrono::DateTime<chrono::Utc>,
    ) -> crate::error::Result<()> {
        let run_id = run.id.as_str();
        let dismissed = self.dismiss_pending_feedback_for_run(run_id)?;
        if dismissed > 0 {
            tracing::info!(
                "reap_orphaned_runs: dismissed {dismissed} pending feedback request(s) for run {run_id}"
            );
        }
        if run.is_interactive() {
            tracing::warn!("reap_orphaned_runs: interactive run {run_id} gone, marking as failed");
            self.update_run_failed_keep_result(run_id)?;
            self.create_event(run_id, "system", fail_msg, &now.to_rfc3339(), None)?;
        } else if try_recover_from_log(self, run_id).is_some() {
            tracing::info!("reap_orphaned_runs: recovered result from log for run {run_id}");
        } else {
            tracing::warn!(
                "reap_orphaned_runs: no log recovery for run {run_id}, marking as failed"
            );
            self.update_run_failed(run_id, fail_msg)?;
        }
        // Cascade to any associated workflow runs, regardless of recovery outcome.
        let wf_reaped = self.fail_child_workflow_runs(run_id, now)?;
        if wf_reaped > 0 {
            tracing::warn!(
                "reap_orphaned_runs: failed {wf_reaped} workflow run(s) whose parent agent run {run_id} was reaped"
            );
        }
        Ok(())
    }

    /// Fail the `pending` runs that no engine ever took and whose process must be gone by now. Such
    /// a run has no lease that could run out, and it keeps its agent run from being reaped, so
    /// nothing else ends it. The run of a queue item is the queue runner's, which starts it again.
    fn fail_runs_that_never_started(&self, now: chrono::DateTime<chrono::Utc>) -> Result<usize> {
        let leases = ExpiredLeases::from_system();
        // Right after a wake its process may not have had the time yet.
        if leases == ExpiredLeases::Deferred {
            return Ok(0);
        }
        let queued = serde_json::json!(crate::queue::live_run_ids(self.conn)?).to_string();
        let changed = self.conn.execute(
            &format!(
                "UPDATE workflow_runs \
                 SET status = 'failed', ended_at = :now, blocked_on = NULL, error = :error \
                 WHERE status = 'pending' \
                   AND datetime(started_at) <= datetime(:now, '-' || :mins || ' minutes') \
                   AND id NOT IN (SELECT value FROM json_each(:queued)) \
                   AND NOT {PARENT_RUN_ENDED} \
                   AND {}",
                leases.reapable_sql_at("workflow_runs", now)
            ),
            rusqlite::named_params! {
                ":now": now.to_rfc3339(),
                ":error": NEVER_STARTED_MSG,
                ":mins": NEVER_STARTED_AFTER_MINS,
                ":queued": queued,
            },
        )?;
        if changed > 0 {
            tracing::warn!("failed {changed} workflow run(s) whose process never started them");
            record_missing_best_effort(self.conn);
        }
        Ok(changed)
    }

    /// Mark non-terminal `workflow_runs` whose `parent_run_id` matches the given
    /// agent run as `failed`. This is called after an agent run is reaped so that
    /// any associated workflow runs do not remain stuck in a non-terminal state.
    /// A run an engine owns, or that waits for a pool place, is left alone
    /// ([`ExpiredLeases::reapable_sql`]): the queue runner resumes it.
    fn fail_child_workflow_runs(
        &self,
        agent_run_id: &str,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<usize> {
        let changed = self.conn.execute(
            &format!(
                "UPDATE workflow_runs \
                 SET status = 'failed', ended_at = :ended_at, blocked_on = NULL, \
                     error = 'parent agent run was orphaned and reaped' \
                 WHERE parent_run_id = :agent_run_id \
                   AND status IN ('running', 'waiting', 'pending') \
                   AND {}",
                ExpiredLeases::from_system().reapable_sql_at("workflow_runs", now)
            ),
            rusqlite::named_params! {
                ":ended_at": now.to_rfc3339(),
                ":agent_run_id": agent_run_id,
            },
        )?;
        if changed > 0 {
            record_missing_best_effort(self.conn);
        }
        Ok(changed)
    }

    /// Sweep for workflow runs that are stuck in an active state because their
    /// parent agent run has already reached a terminal state (failed, completed,
    /// or cancelled).
    ///
    /// This covers the case where the `active_wf_parent_ids` guard in
    /// `reap_orphaned_runs()` prevented the parent agent run from being reaped
    /// while the workflow was nominally active, but the workflow executor
    /// subsequently died without updating the workflow run status.
    ///
    /// Ownership-aware: a workflow run with a fresh `lease_until` (> now) is
    /// actively held by a live engine and must not be reaped even if its original
    /// `parent_run_id` is terminal (the run may have been resumed many times
    /// without rewriting `parent_run_id`). Only runs with an expired or absent
    /// lease are eligible. See #2828. Of those, a run an engine owned or that waits
    /// for a pool place is the queue runner's to resume
    /// ([`ExpiredLeases::reapable_sql`]).
    ///
    /// The lease is compared with `datetime()` on both sides: the engine writes
    /// `lease_until` as `datetime('now', '+N seconds')` (`YYYY-MM-DD HH:MM:SS`),
    /// and a plain string comparison against an RFC 3339 timestamp treated every
    /// same-day lease as expired (the space sorts before `T`). See #3076.
    ///
    /// Right after the machine wakes from sleep every lease looks expired until the
    /// engine's refresh thread runs, and a resumed run's `parent_run_id` usually points
    /// at an agent run that has already ended, so a single look would fail a live run.
    /// An expired lease therefore counts only once the machine has been awake for the
    /// confirmation window ([`ExpiredLeases`], #3551); a NULL lease still counts.
    ///
    /// Returns the number of workflow runs transitioned to `failed`.
    pub fn reap_workflow_runs_with_dead_parent(&self) -> Result<usize> {
        self.reap_workflow_runs_with_dead_parent_at(chrono::Utc::now())
    }

    /// [`Self::reap_workflow_runs_with_dead_parent`] at `now`.
    pub fn reap_workflow_runs_with_dead_parent_at(
        &self,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<usize> {
        self.reap_workflow_runs_with_dead_parent_gated_at(ExpiredLeases::from_system(), now)
    }

    /// [`Self::reap_workflow_runs_with_dead_parent`] with an explicit wake gate.
    #[cfg(test)]
    pub(crate) fn reap_workflow_runs_with_dead_parent_gated(
        &self,
        leases: ExpiredLeases,
    ) -> Result<usize> {
        self.reap_workflow_runs_with_dead_parent_gated_at(leases, chrono::Utc::now())
    }

    /// [`Self::reap_workflow_runs_with_dead_parent_gated`] at `now`.
    pub(crate) fn reap_workflow_runs_with_dead_parent_gated_at(
        &self,
        leases: ExpiredLeases,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<usize> {
        let sql = format!(
            "UPDATE workflow_runs \
             SET status = 'failed', ended_at = :ended_at, blocked_on = NULL, \
                 error = :error \
             WHERE status IN ('running', 'waiting', 'pending') \
               AND parent_run_id IS NOT NULL \
               AND {PARENT_RUN_ENDED} \
               AND {}",
            leases.reapable_sql_at("workflow_runs", now)
        );
        let changed = self.conn.execute(
            &sql,
            rusqlite::named_params! {
                ":ended_at": now.to_rfc3339(),
                ":error": crate::workflow::manager::takeover::DEAD_PARENT_MSG,
            },
        )?;
        if changed > 0 {
            tracing::warn!(
                "reap_workflow_runs_with_dead_parent: failed {changed} workflow run(s) whose parent agent run is terminal"
            );
            record_missing_best_effort(self.conn);
        }
        Ok(changed)
    }

    /// Reap orphaned agent runs whose subprocess has exited.
    ///
    /// Queries all runs with an active status (`running`, `waiting_for_feedback` or `idle`),
    /// checks whether their subprocess is still alive, and for any orphans:
    /// 1. Dismisses the run's pending feedback requests.
    /// 2. Attempts log-file recovery via `try_recover_from_log()` (the agent may
    ///    have completed but the handler didn't fire). Interactive runs skip this.
    /// 3. If no result is found in the log, marks the run as `failed`. Interactive runs
    ///    keep their `result_text` and get a `system` event with the reason instead.
    ///
    /// Returns the number of orphaned runs that were reaped.
    pub fn reap_orphaned_runs(&self) -> Result<usize> {
        self.reap_orphaned_runs_at(chrono::Utc::now())
    }

    /// [`Self::reap_orphaned_runs`] at `now`.
    pub fn reap_orphaned_runs_at(&self, now: chrono::DateTime<chrono::Utc>) -> Result<usize> {
        // First, so that their agent runs are reaped below.
        let never_started = self.fail_runs_that_never_started(now)?;
        let active_runs = query_collect(
            self.conn,
            &format!(
                "{AGENT_RUN_SELECT} WHERE status IN {}",
                crate::agent::status::ACTIVE_STATUSES_SQL
            ),
            [],
            row_to_agent_run,
        )?;

        if active_runs.is_empty() {
            // No active agent runs — still run the workflow sweep in case a previous
            // reap cycle left workflow_runs stuck with a now-terminal parent.
            return Ok(never_started + self.reap_workflow_runs_with_dead_parent_at(now)?);
        }

        tracing::debug!(
            "reap_orphaned_runs: checking {} active agent run(s)",
            active_runs.len()
        );

        // Fetch parent_run_ids of active (non-terminal) workflow runs.
        // Workflow parent runs are created without a subprocess_pid by design
        // and must not be reaped while their workflow is still active.
        let active_wf_parent_ids = active_workflow_parent_run_ids(self.conn)?;

        let mut reaped = never_started;
        for run in &active_runs {
            // 1. Skip runs that are parent runs of active workflows.
            if active_wf_parent_ids.contains(&run.id) {
                continue;
            }

            // 2. Headless subprocess run — check PID liveness via kill(0).
            #[cfg(unix)]
            if let Some(pid) = run.subprocess_pid {
                if crate::process_utils::pid_is_alive(pid as u32) {
                    // PID is alive — guard against PID reuse by comparing the OS-recorded
                    // process start time against the recorded start of the process we
                    // spawned (subprocess_started_at, falling back to started_at for old
                    // rows). run.started_at alone would misfire for resumed sessions and
                    // re-spawned processes on an old row.
                    // If start times differ by >60 s, the PID was recycled by the OS after
                    // the original subprocess exited and should be reaped.
                    if crate::process_utils::pid_was_recycled(
                        pid as u32,
                        run.pid_recorded_started_at(),
                    ) {
                        tracing::warn!(
                            "reap_orphaned_runs: PID {pid} recycled for run {} (started_at={}, subprocess_started_at={:?})",
                            run.id,
                            run.started_at,
                            run.subprocess_started_at,
                        );
                        self.reap_one(
                            run,
                            "subprocess PID recycled — agent may have completed but result was not captured",
                            now,
                        )?;
                        reaped += 1;
                        continue;
                    }
                    // Start time is consistent — process is genuinely still running.
                    continue;
                }
                tracing::warn!(
                    "reap_orphaned_runs: subprocess pid {pid} gone for run {} (started_at={}, worktree={:?})",
                    run.id,
                    run.started_at,
                    run.worktree_id,
                );
                self.reap_one(
                    run,
                    "subprocess exited unexpectedly — agent may have completed but result was not captured",
                    now,
                )?;
                reaped += 1;
                continue;
            }

            // 3. No subprocess_pid.
            //
            // Guard against a race between the workflow executor spawning the subprocess
            // and storing the PID in the DB:
            //   t0: executor creates run (status=running, subprocess_pid=None)
            //   t1: executor spawns subprocess
            //   t2: subprocess starts and calls reap_orphaned_runs() ← here
            //   t3: executor calls update_run_subprocess_pid()        ← not yet
            //
            // At t2, the run looks orphaned (no PID) but it is alive.
            // We detect this by checking whether the run is a child of an active workflow
            // (i.e. its parent_run_id is a current workflow parent run).  If so, skip it —
            // the PID will be written momentarily by the executor.
            //
            // A second race: a new run inserts its agent run before its workflow run (#4568).
            // A sweep that reads between the two inserts sees an agent run with no PID and no
            // active workflow, and reaping it would cascade to the workflow run inserted just
            // after. So a run without a PID younger than ORPHAN_MIN_AGE_SECS is left for a
            // later sweep.
            if let Some(ref parent_id) = run.parent_run_id {
                if active_wf_parent_ids.contains(parent_id) {
                    tracing::debug!(
                        "reap_orphaned_runs: skipping run {} — child of active workflow (PID not yet stored)",
                        run.id,
                    );
                    continue;
                }
            }
            if run.subprocess_pid.is_none() && too_young_to_reap(&run.started_at, now) {
                tracing::debug!(
                    "reap_orphaned_runs: skipping run {} — no PID yet, started_at={} is under {ORPHAN_MIN_AGE_SECS}s old",
                    run.id,
                    run.started_at,
                );
                continue;
            }

            tracing::warn!(
                "reap_orphaned_runs: run {} has no subprocess_pid (started_at={}, worktree={:?})",
                run.id,
                run.started_at,
                run.worktree_id,
            );
            self.reap_one(
                run,
                "agent process gone — may have completed but result was not captured",
                now,
            )?;
            reaped += 1;
        }

        if reaped > 0 {
            tracing::info!("reap_orphaned_runs: reaped {reaped} orphaned run(s)");
        }

        // Separately sweep for workflow runs whose parent agent run is already
        // terminal (handles the guard-deadlock case where the parent agent run
        // cannot be reaped while the workflow_run is still active).
        reaped += self.reap_workflow_runs_with_dead_parent_at(now)?;

        Ok(reaped)
    }
}

#[cfg(test)]
mod tests {
    use super::super::setup_db;
    use super::super::AgentManager;
    use crate::agent::status::AgentRunStatus;
    use crate::test_helpers::t0;
    use crate::workflow::manager::lease::test_support::{
        assert_reaps_only_what_is_its_own_at, get_run_status, just_woke, long_awake, set_lease,
        SLEPT_LEASE,
    };
    use chrono::Duration;
    use rusqlite::named_params;

    /// A `now` at which a run created just before is old enough to be reaped without a PID.
    fn past_min_age() -> chrono::DateTime<chrono::Utc> {
        chrono::Utc::now() + Duration::seconds(super::ORPHAN_MIN_AGE_SECS)
    }

    /// Sets the `started_at` of agent run `id` to `at`.
    fn set_started_at(conn: &rusqlite::Connection, id: &str, at: chrono::DateTime<chrono::Utc>) {
        conn.execute(
            "UPDATE agent_runs SET started_at = :at WHERE id = :id",
            named_params! {
                ":at": at.to_rfc3339_opts(chrono::SecondsFormat::Micros, true),
                ":id": id,
            },
        )
        .unwrap();
    }

    #[test]
    fn test_reap_orphaned_runs_no_subprocess_pid() {
        let conn = setup_db();
        let mgr = AgentManager::new(&conn);

        let run = mgr.create_run(Some("w1"), "test prompt", None).unwrap();
        assert_eq!(run.status, AgentRunStatus::Running);

        let reaped = mgr.reap_orphaned_runs_at(past_min_age()).unwrap();
        assert_eq!(reaped, 1);

        let updated = mgr.get_run(&run.id).unwrap().unwrap();
        assert_eq!(updated.status, AgentRunStatus::Failed);
        assert!(updated
            .result_text
            .as_deref()
            .unwrap()
            .contains("agent process gone"));
        assert!(updated.ended_at.is_some());
    }

    #[test]
    fn test_reap_orphaned_runs_skips_completed() {
        let conn = setup_db();
        let mgr = AgentManager::new(&conn);

        let run = mgr.create_run(Some("w1"), "test prompt", None).unwrap();
        mgr.update_run_completed(
            &run.id,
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

        let reaped = mgr.reap_orphaned_runs().unwrap();
        assert_eq!(reaped, 0);
    }

    /// A run that is the parent_run_id of an active workflow run must NOT be
    /// reaped. Workflow parent runs are created without a subprocess PID by
    /// design and are long-lived while the workflow executes.
    #[test]
    fn test_reap_orphaned_runs_skips_active_workflow_parent() {
        let conn = setup_db();
        let mgr = AgentManager::new(&conn);

        // Create an agent run with no subprocess PID (would normally be reaped).
        let parent_run = mgr.create_run(Some("w1"), "workflow parent", None).unwrap();
        assert_eq!(parent_run.status, AgentRunStatus::Running);

        // Insert an active workflow run referencing this agent run as its parent.
        let wf_run_id = crate::new_id();
        conn.execute(
            "INSERT INTO workflow_runs \
             (id, workflow_name, worktree_id, parent_run_id, status, dry_run, trigger, started_at) \
             VALUES (:id, 'test-wf', NULL, :parent_run_id, 'running', 0, 'manual', '2025-01-01T00:00:00Z')",
            named_params! { ":id": wf_run_id, ":parent_run_id": parent_run.id },
        )
        .unwrap();

        // The parent run should be skipped by the reaper.
        let reaped = mgr.reap_orphaned_runs().unwrap();
        assert_eq!(reaped, 0, "active workflow parent run must not be reaped");

        let after = mgr.get_run(&parent_run.id).unwrap().unwrap();
        assert_eq!(
            after.status,
            AgentRunStatus::Running,
            "status must remain running"
        );
    }

    #[test]
    fn test_reap_orphaned_runs_multiple() {
        let conn = setup_db();
        let mgr = AgentManager::new(&conn);

        let r1 = mgr.create_run(Some("w1"), "prompt 1", None).unwrap();
        let r2 = mgr.create_run(Some("w1"), "prompt 2", None).unwrap();
        let r3 = mgr.create_run(Some("w1"), "prompt 3", None).unwrap();
        mgr.update_run_completed(
            &r3.id,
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

        let reaped = mgr.reap_orphaned_runs_at(past_min_age()).unwrap();
        assert_eq!(reaped, 2);

        assert_eq!(
            mgr.get_run(&r1.id).unwrap().unwrap().status,
            AgentRunStatus::Failed
        );
        assert_eq!(
            mgr.get_run(&r2.id).unwrap().unwrap().status,
            AgentRunStatus::Failed
        );
        assert_eq!(
            mgr.get_run(&r3.id).unwrap().unwrap().status,
            AgentRunStatus::Completed
        );
    }

    /// A run without a PID or a workflow run is left alone until it is ORPHAN_MIN_AGE_SECS old.
    #[test]
    fn a_young_run_without_a_process_is_left_for_a_later_sweep() {
        let conn = setup_db();
        let mgr = AgentManager::new(&conn);
        let run = mgr.create_run(Some("w1"), "test prompt", None).unwrap();
        set_started_at(&conn, &run.id, t0() - Duration::seconds(59));

        assert_eq!(mgr.reap_orphaned_runs_at(t0()).unwrap(), 0);
        assert_eq!(
            mgr.get_run(&run.id).unwrap().unwrap().status,
            AgentRunStatus::Running
        );

        assert_eq!(
            mgr.reap_orphaned_runs_at(t0() + Duration::seconds(1))
                .unwrap(),
            1
        );
        let updated = mgr.get_run(&run.id).unwrap().unwrap();
        assert_eq!(updated.status, AgentRunStatus::Failed);
        assert!(updated
            .result_text
            .as_deref()
            .unwrap()
            .contains("agent process gone"));
    }

    /// A child run being created: its agent run is inserted, a sweep looks before the workflow
    /// run is, and the workflow run, without a lease, comes right after. As seen in a smoke:
    /// agent run inserted at .952913, the sweep's `now` .953027, the workflow run's start
    /// .953198. Neither run may be failed.
    #[test]
    fn a_child_run_being_created_is_not_reaped_with_its_workflow_run() {
        let conn = setup_db();
        let mgr = AgentManager::new(&conn);
        let run = mgr.create_run(Some("w1"), "review-pr", None).unwrap();
        set_started_at(&conn, &run.id, t0() + Duration::milliseconds(1));

        // The sweep sees the agent run and no workflow run yet.
        assert_eq!(mgr.reap_orphaned_runs_at(t0()).unwrap(), 0);

        let wf_run_id = crate::new_id();
        conn.execute(
            "INSERT INTO workflow_runs \
             (id, workflow_name, worktree_id, parent_run_id, status, dry_run, trigger, started_at) \
             VALUES (:id, 'review-pr', NULL, :parent_run_id, 'running', 0, 'manual', :started_at)",
            named_params! {
                ":id": wf_run_id,
                ":parent_run_id": run.id,
                ":started_at": (t0() + Duration::milliseconds(2))
                    .to_rfc3339_opts(chrono::SecondsFormat::Micros, true),
            },
        )
        .unwrap();

        let check = || {
            assert_eq!(
                mgr.get_run(&run.id).unwrap().unwrap().status,
                AgentRunStatus::Running
            );
            let (status, error, lease): (String, Option<String>, Option<String>) = conn
                .query_row(
                    "SELECT status, error, lease_until FROM workflow_runs WHERE id = :id",
                    named_params! { ":id": wf_run_id },
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .unwrap();
            assert_eq!(status, "running");
            assert_eq!(error, None);
            assert_eq!(lease, None);
        };
        check();

        assert_eq!(mgr.reap_orphaned_runs_at(t0()).unwrap(), 0);
        check();
    }

    /// The minimum age is only for runs without a PID: one whose process is gone is reaped at
    /// once, at age 0 or with a start after `now`.
    #[cfg(unix)]
    #[test]
    fn a_run_whose_process_is_gone_is_reaped_however_young() {
        for before in [0, 30] {
            let conn = setup_db();
            let mgr = AgentManager::new(&conn);

            let mut child = std::process::Command::new("true").spawn().unwrap();
            let dead_pid = child.id();
            child.wait().unwrap();
            std::thread::sleep(std::time::Duration::from_millis(50));

            let run = mgr.create_run(Some("w1"), "headless task", None).unwrap();
            conn.execute(
                "UPDATE agent_runs SET subprocess_pid = :pid WHERE id = :id",
                named_params! { ":pid": dead_pid as i64, ":id": run.id },
            )
            .unwrap();
            let started = chrono::DateTime::parse_from_rfc3339(&run.started_at)
                .unwrap()
                .with_timezone(&chrono::Utc);

            let now = started - Duration::seconds(before);
            assert_eq!(
                mgr.reap_orphaned_runs_at(now).unwrap(),
                1,
                "{before}s before"
            );
            let updated = mgr.get_run(&run.id).unwrap().unwrap();
            assert_eq!(updated.status, AgentRunStatus::Failed);
            assert!(updated
                .result_text
                .as_deref()
                .unwrap()
                .contains("subprocess exited unexpectedly"));
            assert_eq!(mgr.reap_orphaned_runs_at(now).unwrap(), 0);
        }
    }

    /// A run with a subprocess_pid pointing to a dead process should be reaped.
    #[cfg(unix)]
    #[test]
    fn test_reap_orphaned_runs_subprocess_pid_dead() {
        let conn = setup_db();
        let mgr = AgentManager::new(&conn);

        // Spawn a short-lived child, record its PID, wait for it to exit.
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let dead_pid = child.id();
        // Wait for it to finish so the PID is definitely gone.
        child.wait().unwrap();
        // Give the OS a moment to fully reap the child.
        std::thread::sleep(std::time::Duration::from_millis(50));

        let run = mgr.create_run(Some("w1"), "headless task", None).unwrap();
        // Set subprocess_pid to the dead PID.
        conn.execute(
            "UPDATE agent_runs SET subprocess_pid = :pid WHERE id = :id",
            named_params! { ":pid": dead_pid as i64, ":id": run.id },
        )
        .unwrap();

        let reaped = mgr.reap_orphaned_runs().unwrap();
        assert_eq!(reaped, 1);

        let updated = mgr.get_run(&run.id).unwrap().unwrap();
        assert_eq!(updated.status, AgentRunStatus::Failed);
        assert!(updated
            .result_text
            .as_deref()
            .unwrap()
            .contains("subprocess exited unexpectedly"));
    }

    /// A run with a subprocess_pid pointing to a live process whose start time is years in the
    /// past (simulating PID reuse) must be reaped with the "PID recycled" message.
    #[cfg(all(test, target_os = "macos"))]
    #[test]
    fn test_reap_orphaned_runs_subprocess_pid_recycled() {
        let conn = setup_db();
        let mgr = AgentManager::new(&conn);

        // Spawn a long-lived child — its PID is alive, but we'll tell the reaper
        // it started years ago to simulate OS PID reuse.
        let mut child = std::process::Command::new("sleep")
            .arg("600")
            .spawn()
            .unwrap();
        let live_pid = child.id();

        let run = mgr
            .create_run(Some("w1"), "headless task recycled", None)
            .unwrap();

        // Backdate started_at to 2020 — far outside the 60-second tolerance.
        conn.execute(
            "UPDATE agent_runs SET subprocess_pid = :pid, started_at = :started_at WHERE id = :id",
            rusqlite::named_params! { ":pid": live_pid as i64, ":started_at": "2020-01-01T00:00:00Z", ":id": run.id },
        )
        .unwrap();

        let reaped = mgr.reap_orphaned_runs().unwrap();

        // Always kill the child, even if the assertion below panics.
        let _ = child.kill();
        let _ = child.wait();

        assert_eq!(reaped, 1, "recycled PID run should have been reaped");

        let updated = mgr.get_run(&run.id).unwrap().unwrap();
        assert_eq!(updated.status, AgentRunStatus::Failed);
        assert!(
            updated
                .result_text
                .as_deref()
                .unwrap()
                .contains("PID recycled"),
            "result_text should mention PID recycled"
        );
    }

    /// A child run of an active workflow whose subprocess_pid has not yet been stored
    /// (the spawn-vs-PID-persist race) must NOT be reaped.
    ///
    /// Scenario reproduced by the real workflow failure 01KP0R81BP6J6FMXTR9WR7BKY3:
    ///   1. Workflow executor creates child run (status=running, subprocess_pid=None).
    ///   2. Executor spawns `conductor agent run` subprocess.
    ///   3. Subprocess calls reap_orphaned_runs() before executor writes the PID.
    ///   4. Without this fix the subprocess would reap its own run.
    #[test]
    fn test_reap_orphaned_runs_skips_active_workflow_child_no_pid() {
        let conn = setup_db();
        let mgr = AgentManager::new(&conn);

        // Parent run of an active workflow (no subprocess_pid by design).
        let parent_run = mgr.create_run(Some("w1"), "workflow parent", None).unwrap();

        // Insert an active workflow run whose parent is the run above.
        let wf_run_id = crate::new_id();
        conn.execute(
            "INSERT INTO workflow_runs \
             (id, workflow_name, worktree_id, parent_run_id, status, dry_run, trigger, started_at) \
             VALUES (:id, 'test-wf', NULL, :parent_run_id, 'running', 0, 'manual', '2025-01-01T00:00:00Z')",
            rusqlite::named_params! { ":id": wf_run_id, ":parent_run_id": parent_run.id },
        )
        .unwrap();

        // Child run (e.g. plan step) — subprocess_pid not yet stored.
        let child_run = mgr
            .create_child_run(Some("w1"), "plan prompt", None, &parent_run.id, None)
            .unwrap();
        assert_eq!(child_run.status, AgentRunStatus::Running);
        assert!(child_run.subprocess_pid.is_none());

        // Neither the parent nor the child should be reaped.
        let reaped = mgr.reap_orphaned_runs().unwrap();
        assert_eq!(
            reaped, 0,
            "active workflow child run (no PID yet) must not be reaped"
        );

        let child_after = mgr.get_run(&child_run.id).unwrap().unwrap();
        assert_eq!(
            child_after.status,
            AgentRunStatus::Running,
            "child run status must remain running"
        );
    }

    /// Helper: create a terminal agent_run (with `parent_status`) and a workflow_run
    /// pointing at it (with `wf_status`). Returns the workflow_run id.
    ///
    /// Used by the dead-parent cascade tests so they share identical setup boilerplate
    /// without copy-pasting the ~10-line block into each test body.
    fn setup_dead_parent_with_wf_run(
        conn: &rusqlite::Connection,
        mgr: &AgentManager,
        parent_status: &str,
        wf_status: &str,
    ) -> String {
        let run = mgr.create_run(Some("w1"), "test prompt", None).unwrap();
        conn.execute(
            "UPDATE agent_runs SET status = :status, started_at = '2025-01-01T00:00:00Z', \
             ended_at = '2025-01-01T00:01:00Z' WHERE id = :id",
            rusqlite::named_params! { ":status": parent_status, ":id": run.id },
        )
        .unwrap();
        let wf_run_id = crate::new_id();
        conn.execute(
            "INSERT INTO workflow_runs \
             (id, workflow_name, worktree_id, parent_run_id, status, dry_run, trigger, started_at) \
             VALUES (:id, 'test-wf', NULL, :parent_run_id, :wf_status, 0, 'manual', '2025-01-01T00:00:00Z')",
            rusqlite::named_params! { ":id": wf_run_id, ":parent_run_id": run.id, ":wf_status": wf_status },
        )
        .unwrap();
        wf_run_id
    }

    /// A workflow_run in `running` status whose parent agent_run is already
    /// terminal (failed) must be transitioned to `failed` by
    /// `reap_workflow_runs_with_dead_parent` (called inside `reap_orphaned_runs`).
    ///
    /// Note: the `active_wf_parent_ids` guard prevents agent_runs from being
    /// reaped while they are the parent of a non-terminal workflow_run. This test
    /// therefore pre-terminates the agent_run directly in the DB to simulate the
    /// scenario where the parent died without the workflow_run being updated.
    #[test]
    fn test_reap_orphaned_runs_fails_associated_workflow_run() {
        let conn = setup_db();
        let mgr = AgentManager::new(&conn);

        let wf_run_id = setup_dead_parent_with_wf_run(&conn, &mgr, "failed", "running");

        // reap_orphaned_runs calls reap_workflow_runs_with_dead_parent internally.
        let reaped = mgr.reap_orphaned_runs().unwrap();
        assert_eq!(reaped, 1, "one workflow_run should be reaped");

        let wf_status: String = conn
            .query_row(
                "SELECT status FROM workflow_runs WHERE id = :id",
                rusqlite::named_params! { ":id": wf_run_id },
                |r: &rusqlite::Row<'_>| r.get("status"),
            )
            .unwrap();
        assert_eq!(wf_status, "failed");

        let wf_error: Option<String> = conn
            .query_row(
                "SELECT error FROM workflow_runs WHERE id = :id",
                rusqlite::named_params! { ":id": wf_run_id },
                |r: &rusqlite::Row<'_>| r.get("error"),
            )
            .unwrap();
        assert!(wf_error
            .as_deref()
            .unwrap()
            .contains("parent agent run reached terminal state"));
    }

    /// The reapers end runs in bulk, so they record what those cost and took afterwards.
    #[test]
    fn a_reaped_workflow_run_gets_its_figures() {
        let conn = setup_db();
        let mgr = AgentManager::new(&conn);
        let wf_run_id = setup_dead_parent_with_wf_run(&conn, &mgr, "failed", "running");
        mgr.reap_orphaned_runs().unwrap();
        let run = crate::workflow::get_workflow_run(&conn, &wf_run_id)
            .unwrap()
            .unwrap();
        assert!(run.figures.active_duration_ms.is_some());
    }

    /// A workflow_run in `waiting` status (which may carry a `blocked_on` value)
    /// must be transitioned to `failed` and have `blocked_on` cleared.
    #[test]
    fn test_reap_orphaned_runs_fails_waiting_workflow_run() {
        let conn = setup_db();
        let mgr = AgentManager::new(&conn);

        let wf_run_id = setup_dead_parent_with_wf_run(&conn, &mgr, "failed", "waiting");
        // Simulate a stale blocked_on value left by the workflow executor.
        conn.execute(
            "UPDATE workflow_runs SET blocked_on = '{\"type\":\"stale\"}' WHERE id = :id",
            rusqlite::named_params! { ":id": wf_run_id },
        )
        .unwrap();

        let reaped = mgr.reap_orphaned_runs().unwrap();
        assert_eq!(reaped, 1);

        let (wf_status, blocked_on): (String, Option<String>) = conn
            .query_row(
                "SELECT status, blocked_on FROM workflow_runs WHERE id = :id",
                rusqlite::named_params! { ":id": wf_run_id },
                |r| Ok((r.get("status")?, r.get("blocked_on")?)),
            )
            .unwrap();
        assert_eq!(wf_status, "failed");
        assert!(blocked_on.is_none(), "blocked_on must be cleared on reap");
    }

    /// A workflow_run in `pending` status whose parent agent_run is terminal must
    /// be reaped — `pending` appears in both SQL IN-lists but previously had no test.
    #[test]
    fn test_reap_orphaned_runs_fails_pending_workflow_run() {
        let conn = setup_db();
        let mgr = AgentManager::new(&conn);

        let wf_run_id = setup_dead_parent_with_wf_run(&conn, &mgr, "failed", "pending");

        let reaped = mgr.reap_orphaned_runs().unwrap();
        assert_eq!(reaped, 1, "pending workflow_run should be reaped");

        let wf_status: String = conn
            .query_row(
                "SELECT status FROM workflow_runs WHERE id = :id",
                rusqlite::named_params! { ":id": wf_run_id },
                |r: &rusqlite::Row<'_>| r.get("status"),
            )
            .unwrap();
        assert_eq!(wf_status, "failed");
    }

    /// `reap_workflow_runs_with_dead_parent` must cascade for a `completed` parent,
    /// not just a `failed` one.
    #[test]
    fn test_reap_wf_runs_dead_parent_completed() {
        let conn = setup_db();
        let mgr = AgentManager::new(&conn);

        let wf_run_id = setup_dead_parent_with_wf_run(&conn, &mgr, "completed", "running");

        let reaped = mgr.reap_workflow_runs_with_dead_parent().unwrap();
        assert_eq!(
            reaped, 1,
            "workflow_run with completed parent should be reaped"
        );

        let wf_status: String = conn
            .query_row(
                "SELECT status FROM workflow_runs WHERE id = :id",
                rusqlite::named_params! { ":id": wf_run_id },
                |r: &rusqlite::Row<'_>| r.get("status"),
            )
            .unwrap();
        assert_eq!(wf_status, "failed");
    }

    /// `reap_workflow_runs_with_dead_parent` must cascade for a `cancelled` parent.
    #[test]
    fn test_reap_wf_runs_dead_parent_cancelled() {
        let conn = setup_db();
        let mgr = AgentManager::new(&conn);

        let wf_run_id = setup_dead_parent_with_wf_run(&conn, &mgr, "cancelled", "running");

        let reaped = mgr.reap_workflow_runs_with_dead_parent().unwrap();
        assert_eq!(
            reaped, 1,
            "workflow_run with cancelled parent should be reaped"
        );

        let wf_status: String = conn
            .query_row(
                "SELECT status FROM workflow_runs WHERE id = :id",
                rusqlite::named_params! { ":id": wf_run_id },
                |r: &rusqlite::Row<'_>| r.get("status"),
            )
            .unwrap();
        assert_eq!(wf_status, "failed");
    }

    /// A workflow_run that is already in a terminal state (`completed`) must NOT
    /// be touched even if its parent agent_run is also terminal.
    #[test]
    fn test_reap_orphaned_runs_does_not_affect_terminal_workflow_run() {
        let conn = setup_db();
        let mgr = AgentManager::new(&conn);

        let wf_run_id = setup_dead_parent_with_wf_run(&conn, &mgr, "failed", "completed");
        // Mark the workflow_run as ended (terminal state).
        conn.execute(
            "UPDATE workflow_runs SET ended_at = '2025-01-01T01:00:00Z' WHERE id = :id",
            rusqlite::named_params! { ":id": wf_run_id },
        )
        .unwrap();

        let reaped = mgr.reap_orphaned_runs().unwrap();
        assert_eq!(reaped, 0, "completed workflow_run must not be reaped");

        let wf_status: String = conn
            .query_row(
                "SELECT status FROM workflow_runs WHERE id = :id",
                rusqlite::named_params! { ":id": wf_run_id },
                |r: &rusqlite::Row<'_>| r.get("status"),
            )
            .unwrap();
        assert_eq!(wf_status, "completed");
    }

    /// A workflow_run with a fresh lease (lease_until > now) must NOT be reaped even when
    /// its parent agent_run is terminal. The active lease proves a live engine owns it.
    #[test]
    fn test_reap_wf_runs_dead_parent_skips_active_lease() {
        let conn = setup_db();
        let mgr = AgentManager::new(&conn);

        let wf_run_id = setup_dead_parent_with_wf_run(&conn, &mgr, "failed", "running");

        // Set a lease that expires 60 seconds in the future.
        let fresh_lease = (t0() + chrono::Duration::seconds(60)).to_rfc3339();
        conn.execute(
            "UPDATE workflow_runs SET lease_until = :lease_until WHERE id = :id",
            rusqlite::named_params! { ":lease_until": fresh_lease, ":id": wf_run_id },
        )
        .unwrap();

        let reaped = mgr.reap_workflow_runs_with_dead_parent_at(t0()).unwrap();
        assert_eq!(reaped, 0, "actively-leased workflow_run must not be reaped");

        let wf_status: String = conn
            .query_row(
                "SELECT status FROM workflow_runs WHERE id = :id",
                rusqlite::named_params! { ":id": wf_run_id },
                |r: &rusqlite::Row<'_>| r.get("status"),
            )
            .unwrap();
        assert_eq!(wf_status, "running", "status must remain running");
    }

    /// Same as above, with the lease written the way the engine writes it
    /// (`datetime('now', '+N seconds')`, `YYYY-MM-DD HH:MM:SS`). Regression for
    /// #3076: a string comparison against an RFC 3339 `now` treated this as expired.
    #[test]
    fn test_reap_wf_runs_dead_parent_skips_active_sqlite_format_lease() {
        let conn = setup_db();
        let mgr = AgentManager::new(&conn);

        let wf_run_id = setup_dead_parent_with_wf_run(&conn, &mgr, "failed", "running");
        conn.execute(
            "UPDATE workflow_runs SET lease_until = datetime('now', '+60 seconds') WHERE id = :id",
            rusqlite::named_params! { ":id": wf_run_id },
        )
        .unwrap();

        let reaped = mgr.reap_workflow_runs_with_dead_parent().unwrap();
        assert_eq!(reaped, 0, "a live engine-format lease must not be reaped");
    }

    /// A run that failed with a terminal parent and a stale lease, then is moved back
    /// to `running` by resume, must survive a reaper sweep before its engine acquires
    /// a lease, and must be left unowned so the engine can take it. Regression for #3076.
    #[test]
    fn test_reap_wf_runs_dead_parent_skips_run_being_resumed() {
        let conn = setup_db();
        let mgr = AgentManager::new(&conn);

        let wf_run_id = setup_dead_parent_with_wf_run(&conn, &mgr, "failed", "failed");
        conn.execute(
            "UPDATE workflow_runs SET owner_token = 'old-engine', \
                 lease_until = datetime('now', '-300 seconds') WHERE id = :id",
            rusqlite::named_params! { ":id": wf_run_id },
        )
        .unwrap();

        crate::workflow::mark_run_resuming(&conn, &wf_run_id).unwrap();

        let reaped = mgr.reap_workflow_runs_with_dead_parent().unwrap();
        assert_eq!(reaped, 0, "a run being resumed must not be reaped");

        let (status, owner, error): (String, Option<String>, Option<String>) = conn
            .query_row(
                "SELECT status, owner_token, error FROM workflow_runs WHERE id = :id",
                rusqlite::named_params! { ":id": wf_run_id },
                |r| Ok((r.get("status")?, r.get("owner_token")?, r.get("error")?)),
            )
            .unwrap();
        assert_eq!(status, "running");
        assert_eq!(
            owner, None,
            "owner_token must be cleared so the engine can acquire the lease"
        );
        assert_eq!(error, None);
    }

    /// An expired lease in the engine's format is still reaped.
    #[test]
    fn test_reap_wf_runs_dead_parent_reaps_expired_sqlite_format_lease() {
        let conn = setup_db();
        let mgr = AgentManager::new(&conn);

        let wf_run_id = setup_dead_parent_with_wf_run(&conn, &mgr, "failed", "running");
        conn.execute(
            "UPDATE workflow_runs SET lease_until = datetime('now', '-1 seconds') WHERE id = :id",
            rusqlite::named_params! { ":id": wf_run_id },
        )
        .unwrap();

        let reaped = mgr.reap_workflow_runs_with_dead_parent().unwrap();
        assert_eq!(reaped, 1, "an expired engine-format lease must be reaped");
    }

    /// A workflow_run with an expired lease (lease_until <= now) and a terminal parent
    /// must be reaped — it is genuinely orphaned.
    #[test]
    fn test_reap_wf_runs_dead_parent_reaps_expired_lease() {
        let conn = setup_db();
        let mgr = AgentManager::new(&conn);

        let wf_run_id = setup_dead_parent_with_wf_run(&conn, &mgr, "failed", "running");

        // Set a lease that expired 1 second ago.
        let expired_lease = (t0() - chrono::Duration::seconds(1)).to_rfc3339();
        conn.execute(
            "UPDATE workflow_runs SET lease_until = :lease_until WHERE id = :id",
            rusqlite::named_params! { ":lease_until": expired_lease, ":id": wf_run_id },
        )
        .unwrap();

        let reaped = mgr.reap_workflow_runs_with_dead_parent_at(t0()).unwrap();
        assert_eq!(reaped, 1, "expired-lease workflow_run must be reaped");

        let (wf_status, wf_error): (String, Option<String>) = conn
            .query_row(
                "SELECT status, error FROM workflow_runs WHERE id = :id",
                rusqlite::named_params! { ":id": wf_run_id },
                |r| Ok((r.get("status")?, r.get("error")?)),
            )
            .unwrap();
        assert_eq!(wf_status, "failed");
        assert!(wf_error
            .as_deref()
            .unwrap()
            .contains("parent agent run reached terminal state"));
    }

    /// #3551: the machine slept ~600s and just woke. The live engine's lease (renewed
    /// 600s ago with its 30s TTL) looks expired until the refresh thread runs, and the
    /// resumed run's parent agent run is terminal. The reaper must leave it alone, and
    /// once the engine renews, it stays alone.
    #[test]
    fn test_reap_wf_runs_dead_parent_skips_stale_lease_right_after_wake() {
        let conn = setup_db();
        let mgr = AgentManager::new(&conn);
        let wf_run_id = setup_dead_parent_with_wf_run(&conn, &mgr, "failed", "running");
        set_lease(&conn, &wf_run_id, SLEPT_LEASE);

        let just_woke = just_woke();
        let reaped = mgr
            .reap_workflow_runs_with_dead_parent_gated(just_woke)
            .unwrap();
        assert_eq!(
            reaped, 0,
            "a lease stale only from sleep must not be reaped"
        );
        assert_eq!(get_run_status(&conn, &wf_run_id), "running");

        // The engine's refresh thread renews the lease.
        set_lease(&conn, &wf_run_id, "datetime('now', '+30 seconds')");
        let awake = long_awake();
        let reaped = mgr
            .reap_workflow_runs_with_dead_parent_gated(awake)
            .unwrap();
        assert_eq!(reaped, 0, "a renewed lease must not be reaped");
        assert_eq!(get_run_status(&conn, &wf_run_id), "running");
    }

    /// #3551: a ~600s-old lease is still reaped once the machine has been awake past
    /// the confirmation window: its engine really is gone.
    #[test]
    fn test_reap_wf_runs_dead_parent_reaps_stale_lease_once_awake() {
        let conn = setup_db();
        let mgr = AgentManager::new(&conn);
        let wf_run_id = setup_dead_parent_with_wf_run(&conn, &mgr, "failed", "running");
        set_lease(&conn, &wf_run_id, SLEPT_LEASE);

        let awake = long_awake();
        let reaped = mgr
            .reap_workflow_runs_with_dead_parent_gated(awake)
            .unwrap();
        assert_eq!(reaped, 1);
        assert_eq!(get_run_status(&conn, &wf_run_id), "failed");
    }

    /// #3551: a run that never held a lease (NULL) is reaped even right after a wake.
    #[test]
    fn test_reap_wf_runs_dead_parent_reaps_null_lease_right_after_wake() {
        let conn = setup_db();
        let mgr = AgentManager::new(&conn);
        let wf_run_id = setup_dead_parent_with_wf_run(&conn, &mgr, "failed", "running");

        let just_woke = just_woke();
        let reaped = mgr
            .reap_workflow_runs_with_dead_parent_gated(just_woke)
            .unwrap();
        assert_eq!(reaped, 1);
        assert_eq!(get_run_status(&conn, &wf_run_id), "failed");
    }

    /// A workflow_run with NULL lease_until and a terminal parent must be reaped —
    /// preserves pre-lease-migration behavior for rows that predate the lease columns.
    #[test]
    fn test_reap_wf_runs_dead_parent_reaps_null_lease() {
        let conn = setup_db();
        let mgr = AgentManager::new(&conn);

        // setup_dead_parent_with_wf_run leaves lease_until = NULL by default.
        let wf_run_id = setup_dead_parent_with_wf_run(&conn, &mgr, "failed", "running");

        let reaped = mgr.reap_workflow_runs_with_dead_parent().unwrap();
        assert_eq!(reaped, 1, "null-lease workflow_run must be reaped");

        let wf_status: String = conn
            .query_row(
                "SELECT status FROM workflow_runs WHERE id = :id",
                rusqlite::named_params! { ":id": wf_run_id },
                |r: &rusqlite::Row<'_>| r.get("status"),
            )
            .unwrap();
        assert_eq!(wf_status, "failed");
    }

    /// A `pending` run keeps its agent run from being reaped, so it has to be ended itself.
    #[test]
    fn a_run_whose_process_never_came_is_ended_with_its_agent_run() {
        let conn = setup_db();
        let mgr = AgentManager::new(&conn);
        let old = setup_dead_parent_with_wf_run(&conn, &mgr, "running", "pending");
        let new = setup_dead_parent_with_wf_run(&conn, &mgr, "running", "pending");
        conn.execute(
            "UPDATE workflow_runs SET started_at = ?2 WHERE id = ?1",
            [&new, &t0().to_rfc3339()],
        )
        .unwrap();

        // Just after a wake nothing is ended; the machine of a test may have woken just now.
        if super::ExpiredLeases::from_system() == super::ExpiredLeases::Deferred {
            return;
        }
        assert_eq!(mgr.reap_orphaned_runs_at(t0()).unwrap(), 2);
        assert_eq!(get_run_status(&conn, &old), "failed");
        assert_eq!(get_run_status(&conn, &new), "pending");
        let agent_of = |run: &str| -> String {
            conn.query_row(
                "SELECT a.status FROM agent_runs a JOIN workflow_runs w ON w.parent_run_id = a.id \
                 WHERE w.id = ?1",
                [run],
                |r| r.get(0),
            )
            .unwrap()
        };
        assert_eq!(agent_of(&old), "failed");
        assert_eq!(agent_of(&new), "running");
    }

    /// The queue runner starts the run of its item again.
    #[test]
    fn a_queued_run_whose_process_never_came_is_left_to_the_queue_runner() {
        let conn = setup_db();
        let mgr = AgentManager::new(&conn);
        let run = setup_dead_parent_with_wf_run(&conn, &mgr, "running", "pending");
        crate::test_helpers::insert_test_repo(&conn, "r9", "queued", "/tmp/never-started");
        let item = crate::queue::insert_item(&conn, "r9", "1");
        crate::queue::edit_item(&conn, &item, |item| {
            item.state = crate::queue::QueueState::Running;
            item.workflow_run_id = Some(run.clone());
        })
        .unwrap();
        assert_eq!(mgr.reap_orphaned_runs().unwrap(), 0);
        assert_eq!(get_run_status(&conn, &run), "pending");
    }

    /// A run with a live or dead engine, or one that waits for a person or a pool place, isn't
    /// the dead-parent reaper's.
    #[test]
    fn the_dead_parent_reaper_ends_only_runs_nobody_owns() {
        assert_reaps_only_what_is_its_own_at(
            t0(),
            |conn| {
                setup_dead_parent_with_wf_run(conn, &AgentManager::new(conn), "failed", "running")
            },
            |conn| {
                AgentManager::new(conn)
                    .reap_workflow_runs_with_dead_parent_gated_at(long_awake(), t0())
                    .unwrap()
            },
        );
    }

    /// The same for the runs of an agent run that was just reaped.
    #[test]
    fn reaping_an_agent_run_ends_only_the_workflow_runs_nobody_owns() {
        assert_reaps_only_what_is_its_own_at(
            t0(),
            |conn| {
                setup_dead_parent_with_wf_run(conn, &AgentManager::new(conn), "failed", "running")
            },
            |conn| {
                let parent: String = conn
                    .query_row("SELECT parent_run_id FROM workflow_runs", [], |r| r.get(0))
                    .unwrap();
                AgentManager::new(conn)
                    .fail_child_workflow_runs(&parent, t0())
                    .unwrap()
            },
        );
    }

    /// A run with a subprocess_pid pointing to the current (live) process must NOT be reaped.
    #[cfg(unix)]
    #[test]
    fn test_reap_orphaned_runs_subprocess_pid_alive_skips() {
        let conn = setup_db();
        let mgr = AgentManager::new(&conn);

        let live_pid = std::process::id();

        let run = mgr
            .create_run(Some("w1"), "headless task alive", None)
            .unwrap();
        conn.execute(
            "UPDATE agent_runs SET subprocess_pid = :pid WHERE id = :id",
            rusqlite::named_params! { ":pid": live_pid as i64, ":id": run.id },
        )
        .unwrap();

        // On macOS the PID reuse guard computes abs(process_started_at(pid) - run.started_at).
        // The cargo test process has been running for much longer than the 60s threshold, so
        // create_run()'s "now()" started_at would trigger a false-positive reap. Fix: update
        // started_at to the kernel-reported start time of this exact PID so the delta is <1s.
        #[cfg(target_os = "macos")]
        {
            if let Some(proc_start) = crate::process_utils::process_started_at(live_pid) {
                let started_at_str = chrono::DateTime::<chrono::Utc>::from(proc_start).to_rfc3339();
                conn.execute(
                    "UPDATE agent_runs SET started_at = :started_at WHERE id = :id",
                    rusqlite::named_params! { ":started_at": started_at_str, ":id": run.id },
                )
                .unwrap();
            }
        }

        let reaped = mgr.reap_orphaned_runs().unwrap();
        assert_eq!(reaped, 0, "live subprocess must not be reaped");

        let after = mgr.get_run(&run.id).unwrap().unwrap();
        assert_eq!(after.status, AgentRunStatus::Running);
    }

    #[test]
    fn test_reap_orphaned_runs_idle_dead_pid_reaped() {
        let conn = setup_db();
        let mgr = AgentManager::new(&conn);

        let run = mgr.create_run(Some("w1"), "interactive", None).unwrap();
        conn.execute(
            "UPDATE agent_runs SET status = 'idle', subprocess_pid = 999999999 WHERE id = :id",
            rusqlite::named_params! { ":id": run.id },
        )
        .unwrap();

        let reaped = mgr.reap_orphaned_runs().unwrap();
        assert_eq!(reaped, 1, "idle run with dead PID must be reaped");
        let after = mgr.get_run(&run.id).unwrap().unwrap();
        assert_eq!(after.status, AgentRunStatus::Failed);
    }

    #[test]
    fn test_reap_orphaned_runs_idle_live_pid_skipped() {
        let conn = setup_db();
        let mgr = AgentManager::new(&conn);

        let live_pid = std::process::id();
        let run = mgr.create_run(Some("w1"), "interactive", None).unwrap();
        conn.execute(
            "UPDATE agent_runs SET status = 'idle', subprocess_pid = :pid WHERE id = :id",
            rusqlite::named_params! { ":pid": live_pid as i64, ":id": run.id },
        )
        .unwrap();

        #[cfg(target_os = "macos")]
        {
            if let Some(proc_start) = crate::process_utils::process_started_at(live_pid) {
                let started_at_str = chrono::DateTime::<chrono::Utc>::from(proc_start).to_rfc3339();
                conn.execute(
                    "UPDATE agent_runs SET started_at = :started_at WHERE id = :id",
                    rusqlite::named_params! { ":started_at": started_at_str, ":id": run.id },
                )
                .unwrap();
            }
        }

        let reaped = mgr.reap_orphaned_runs().unwrap();
        assert_eq!(reaped, 0, "idle run with live PID must be left alone");
        let after = mgr.get_run(&run.id).unwrap().unwrap();
        assert_eq!(after.status, AgentRunStatus::Idle);
    }

    #[cfg(target_os = "macos")]
    fn spawn_sleeper() -> std::process::Child {
        std::process::Command::new("sleep")
            .arg("600")
            .spawn()
            .unwrap()
    }

    /// A resumed session is a new process on an old row: `started_at` is far in the past but
    /// the freshly recorded PID start time is current, so it must not be reaped.
    #[test]
    #[cfg(target_os = "macos")]
    fn test_reap_orphaned_runs_resumed_session_live_pid_not_reaped() {
        let conn = setup_db();
        let mgr = AgentManager::new(&conn);
        let mut child = spawn_sleeper();

        let run = mgr.create_run(Some("w1"), "resumed session", None).unwrap();
        conn.execute(
            "UPDATE agent_runs SET started_at = '2020-01-01T00:00:00Z', \
             status = 'waiting_for_feedback' WHERE id = :id",
            named_params! { ":id": run.id },
        )
        .unwrap();
        mgr.update_run_subprocess_pid(&run.id, child.id()).unwrap();

        let reaped = mgr.reap_orphaned_runs();
        let _ = child.kill();
        let _ = child.wait();

        assert_eq!(reaped.unwrap(), 0);
        let updated = mgr.get_run(&run.id).unwrap().unwrap();
        assert_eq!(updated.status, AgentRunStatus::WaitingForFeedback);
    }

    /// Headless correction re-spawn: reopen a completed run whose first attempt started long
    /// ago, record a new live PID, and make sure the reaper leaves it alone.
    #[test]
    #[cfg(target_os = "macos")]
    fn test_reap_orphaned_runs_reopened_run_live_pid_not_reaped() {
        let conn = setup_db();
        let mgr = AgentManager::new(&conn);
        let mut child = spawn_sleeper();

        let run = mgr.create_run(Some("w1"), "correction", None).unwrap();
        mgr.update_run_completed(
            &run.id,
            None,
            Some("first"),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap();
        conn.execute(
            "UPDATE agent_runs SET started_at = '2020-01-01T00:00:00Z' WHERE id = :id",
            named_params! { ":id": run.id },
        )
        .unwrap();
        assert!(mgr.reopen_run_for_resume(&run.id).unwrap());
        mgr.update_run_subprocess_pid(&run.id, child.id()).unwrap();

        let reaped = mgr.reap_orphaned_runs();
        let _ = child.kill();
        let _ = child.wait();

        assert_eq!(reaped.unwrap(), 0);
        let updated = mgr.get_run(&run.id).unwrap().unwrap();
        assert_eq!(updated.status, AgentRunStatus::Running);
    }

    /// A recorded `subprocess_started_at` far from the OS start time still means PID reuse.
    #[test]
    #[cfg(target_os = "macos")]
    fn test_reap_orphaned_runs_subprocess_started_at_mismatch_reaped() {
        let conn = setup_db();
        let mgr = AgentManager::new(&conn);
        let mut child = spawn_sleeper();

        let run = mgr.create_run(Some("w1"), "recycled", None).unwrap();
        mgr.update_run_subprocess_pid(&run.id, child.id()).unwrap();
        conn.execute(
            "UPDATE agent_runs SET subprocess_started_at = '2020-01-01T00:00:00Z' WHERE id = :id",
            named_params! { ":id": run.id },
        )
        .unwrap();

        let reaped = mgr.reap_orphaned_runs();
        let _ = child.kill();
        let _ = child.wait();

        assert_eq!(reaped.unwrap(), 1);
        let updated = mgr.get_run(&run.id).unwrap().unwrap();
        assert_eq!(updated.status, AgentRunStatus::Failed);
        assert!(updated.result_text.unwrap().contains("PID recycled"));
    }

    /// Legacy row (NULL `subprocess_started_at`): falls back to `started_at`, so a matching
    /// start time keeps the run and a far-off one reaps it.
    #[test]
    #[cfg(target_os = "macos")]
    fn test_reap_orphaned_runs_null_subprocess_started_at_fallback() {
        for (started_at, expect_reaped) in [(None, 0), (Some("2020-01-01T00:00:00Z"), 1)] {
            let conn = setup_db();
            let mgr = AgentManager::new(&conn);
            let mut child = spawn_sleeper();

            let run = mgr.create_run(Some("w1"), "legacy", None).unwrap();
            conn.execute(
                "UPDATE agent_runs SET subprocess_pid = :pid, subprocess_started_at = NULL, \
                 started_at = COALESCE(:started_at, started_at) WHERE id = :id",
                named_params! {
                    ":pid": child.id() as i64,
                    ":started_at": started_at,
                    ":id": run.id,
                },
            )
            .unwrap();

            let reaped = mgr.reap_orphaned_runs();
            let _ = child.kill();
            let _ = child.wait();

            assert_eq!(reaped.unwrap(), expect_reaped);
            let updated = mgr.get_run(&run.id).unwrap().unwrap();
            let expected = if expect_reaped == 1 {
                AgentRunStatus::Failed
            } else {
                AgentRunStatus::Running
            };
            assert_eq!(updated.status, expected);
        }
    }

    #[test]
    fn test_reap_orphaned_runs_dismisses_pending_feedback() {
        let conn = setup_db();
        let mgr = AgentManager::new(&conn);

        let run = mgr.create_run(Some("w1"), "needs input", None).unwrap();
        let fb_id = crate::test_helpers::insert_pending_request(
            &conn,
            &run.id,
            "Allow Bash?",
            "2027-01-01T10:00:00Z",
        );
        conn.execute(
            "UPDATE agent_runs SET subprocess_pid = 999999999 WHERE id = :id",
            named_params! { ":id": run.id },
        )
        .unwrap();

        assert_eq!(mgr.reap_orphaned_runs_at(past_min_age()).unwrap(), 1);

        let updated = mgr.get_run(&run.id).unwrap().unwrap();
        assert_eq!(updated.status, AgentRunStatus::Failed);
        let fb = mgr.get_feedback(&fb_id).unwrap().unwrap();
        assert_eq!(fb.status, crate::agent::status::FeedbackStatus::Dismissed);
    }

    #[test]
    fn test_reap_orphaned_runs_interactive_keeps_result_text() {
        let conn = setup_db();
        let mgr = AgentManager::new(&conn);

        let run = mgr.create_run(Some("w1"), "interactive", None).unwrap();
        conn.execute(
            "UPDATE agent_runs SET runtime = 'interactive', status = 'idle', \
             result_text = 'last assistant message', subprocess_pid = 999999999 WHERE id = :id",
            named_params! { ":id": run.id },
        )
        .unwrap();

        assert_eq!(mgr.reap_orphaned_runs().unwrap(), 1);

        let updated = mgr.get_run(&run.id).unwrap().unwrap();
        assert_eq!(updated.status, AgentRunStatus::Failed);
        assert!(updated.ended_at.is_some());
        assert_eq!(
            updated.result_text.as_deref(),
            Some("last assistant message")
        );
        let events = mgr.list_events_for_run(&run.id).unwrap();
        let system: Vec<_> = events.iter().filter(|e| e.kind == "system").collect();
        assert_eq!(system.len(), 1);
        assert!(system[0].summary.contains("subprocess exited unexpectedly"));
    }

    const AGENT_STATUSES: [&str; 6] = [
        "running",
        "waiting_for_feedback",
        "idle",
        "completed",
        "failed",
        "cancelled",
    ];
    const RUN_STATUSES: [&str; 9] = [
        "pending",
        "running",
        "waiting",
        "completed",
        "failed",
        "cancelled",
        "needs_resume",
        "cancelling",
        "stopped",
    ];

    /// Seeds a run of every status for a parent of every status, calls `reap`, and checks that it
    /// failed only the runs that `reaps(parent status, run status)` names.
    fn assert_reaps(reap: impl Fn(&AgentManager) -> usize, reaps: impl Fn(&str, &str) -> bool) {
        let conn = setup_db();
        let mgr = AgentManager::new(&conn);
        let mut runs = Vec::new();
        for parent in AGENT_STATUSES {
            for status in RUN_STATUSES {
                let id = setup_dead_parent_with_wf_run(&conn, &mgr, parent, status);
                runs.push((id, parent, status));
            }
        }
        let expected = runs.iter().filter(|(_, p, s)| reaps(p, s)).count();
        assert!(expected > 0);
        assert_eq!(reap(&mgr), expected);
        for (id, parent, status) in &runs {
            let after = if reaps(parent, status) {
                "failed"
            } else {
                *status
            };
            assert_eq!(
                get_run_status(&conn, id),
                after,
                "a {status} run of a {parent} parent"
            );
        }
    }

    fn has_ended(parent: &str) -> bool {
        ["completed", "failed", "cancelled"].contains(&parent)
    }

    #[test]
    fn the_dead_parent_reaper_ends_the_live_runs_of_ended_parents() {
        for leases in [long_awake(), just_woke()] {
            assert_reaps(
                |mgr| {
                    mgr.reap_workflow_runs_with_dead_parent_gated(leases)
                        .unwrap()
                },
                |parent, status| {
                    has_ended(parent) && ["pending", "running", "waiting"].contains(&status)
                },
            );
        }
    }

    #[test]
    fn the_never_started_reaper_ends_the_pending_runs_of_live_parents() {
        // Just after a wake nothing is ended; the machine of a test may have woken just now.
        if super::ExpiredLeases::from_system() == super::ExpiredLeases::Deferred {
            return;
        }
        assert_reaps(
            |mgr| mgr.fail_runs_that_never_started(t0()).unwrap(),
            |parent, status| !has_ended(parent) && status == "pending",
        );
    }

    /// Such a run isn't the dead-parent reaper's, but one that never started is still ended.
    #[test]
    fn a_run_whose_parent_no_longer_exists_is_ended_only_when_it_never_started() {
        let conn = setup_db();
        let mgr = AgentManager::new(&conn);
        let pending = setup_dead_parent_with_wf_run(&conn, &mgr, "failed", "pending");
        let running = setup_dead_parent_with_wf_run(&conn, &mgr, "failed", "running");
        conn.execute_batch("PRAGMA foreign_keys = OFF;").unwrap();
        for run in [&pending, &running] {
            let deleted = conn
                .execute(
                    "DELETE FROM agent_runs \
                     WHERE id = (SELECT parent_run_id FROM workflow_runs WHERE id = ?1)",
                    [run],
                )
                .unwrap();
            assert_eq!(deleted, 1);
        }

        assert_eq!(
            mgr.reap_workflow_runs_with_dead_parent_gated(long_awake())
                .unwrap(),
            0
        );
        assert_eq!(get_run_status(&conn, &pending), "pending");
        assert_eq!(get_run_status(&conn, &running), "running");

        // Just after a wake nothing is ended; the machine of a test may have woken just now.
        if super::ExpiredLeases::from_system() == super::ExpiredLeases::Deferred {
            return;
        }
        assert_eq!(mgr.fail_runs_that_never_started(t0()).unwrap(), 1);
        assert_eq!(get_run_status(&conn, &pending), "failed");
        assert_eq!(get_run_status(&conn, &running), "running");
    }
}
