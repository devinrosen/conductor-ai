//! The queued releases (#4454), the [`QueueDriver`]'s pass after the release watch.
//!
//! A `waiting` release starts once the release watch found it due
//! ([`start_due`](crate::queue::release_queue::start_due)) and no pause is in force: the launcher
//! starts the `release` workflow as a run outside the queue, so runkon's lanes aren't used and
//! items of other repos and bases go on beside it. A worktree that can't be used fails the
//! release. Then its run is followed: one that failed, stopped or was cancelled fails the
//! release, with the reason; one that runs again after that (a person resumed it) is `running`
//! again. A release the watch finds shipped is `done`, whatever its state.

use std::time::Duration;

use chrono::{DateTime, Utc};
use rusqlite::Connection;

use super::host::{host_error, ConductorQueueHost, Snapshot};
use super::launcher::ReleaseStart;
use super::passes::{DriverReport, QueueDriver};
use super::release_watch::RELEASE_LOOKUP_GRACE;
use crate::error::{ConductorError, Result};
use crate::queue::install_pause::ended_badly;
use crate::queue::release_queue::{
    list_open, reason_of_failed_run, set_done, set_failed, set_running, start_due, QueueReleaseRow,
    RowState,
};
use crate::queue::runner::READINESS_EVERY;
use crate::workflow::get_workflow_run;

type HostResult<T> = std::result::Result<T, runkon_queue::QueueError>;

impl QueueDriver {
    /// Read which queued releases aren't done, so that the release watch looks them up.
    pub(super) fn read_queued_releases(&mut self, conn: &Connection, report: &mut DriverReport) {
        match list_open(conn) {
            Ok(rows) => {
                self.queued_releases = rows.into_iter().map(|r| (r.repo_id, r.version)).collect();
            }
            Err(e) => report
                .errors
                .push(format!("reading the queued releases: {e}")),
        }
    }

    /// Start each queued release that is due, and follow the runs of those started.
    pub(super) fn follow_queued_releases(
        &mut self,
        conn: &Connection,
        now: DateTime<Utc>,
        report: &mut DriverReport,
    ) -> HostResult<()> {
        let rows = list_open(conn).map_err(host_error)?;
        self.release_start_tries
            .retain(|id, _| rows.iter().any(|r| r.id == *id));
        self.release_starts
            .retain_rows(|id| rows.iter().any(|r| r.id == id));
        if rows.is_empty() {
            return Ok(());
        }
        let host = self.host.clone();
        let paused = crate::queue::read_pause_at(conn, now)
            .map_err(host_error)?
            .is_some();
        let snapshot = host.snapshot(conn)?;
        for row in rows {
            if let Err(e) = self.follow_one(conn, &host, &snapshot, &row, paused, now) {
                report
                    .errors
                    .push(format!("the queued release {}: {e}", row.version));
                tracing::warn!("queue: the queued release {}: {e}", row.version);
            }
        }
        Ok(())
    }

    fn follow_one(
        &mut self,
        conn: &Connection,
        host: &ConductorQueueHost,
        snapshot: &Snapshot,
        row: &QueueReleaseRow,
        paused: bool,
        now: DateTime<Utc>,
    ) -> Result<()> {
        let key = (row.repo_id.clone(), row.version.clone());
        let found = self.release_found.get(&key).map(|(found, _)| found.clone());
        if found.as_ref().is_some_and(|f| f.shipped) {
            set_done(conn, &row.id, now)?;
            tracing::info!("queue: the queued release {} shipped", row.version);
            return Ok(());
        }
        match &row.state {
            RowState::Waiting => {
                // A start in flight: its result is applied here, never waited for.
                if self.release_starts.is_running(&row.id) {
                    return match self.release_starts.take(&row.id, Duration::ZERO) {
                        Some(result) => self.applied_start(conn, host, row, result, now),
                        None => Ok(()),
                    };
                }
                let Some(found) = found else {
                    return Ok(());
                };
                // Nothing new starts while the queue is paused.
                if paused || !start_due(&found, &snapshot.views, &row.repo_id, &row.version) {
                    return Ok(());
                }
                let every = chrono::Duration::seconds(READINESS_EVERY.as_secs() as i64);
                let tried = self.release_start_tries.get(&row.id);
                if tried.is_some_and(|at| now - *at < every) {
                    return Ok(());
                }
                self.start_release(conn, host, row, now)
            }
            RowState::Running { run_id }
            | RowState::Failed {
                run_id: Some(run_id),
                ..
            } => {
                let status = get_workflow_run(conn, run_id)?.map(|run| run.run.status);
                let failed = match &status {
                    None => Some(format!("its run {run_id} is gone")),
                    Some(s) if ended_badly(s) => Some(reason_of_failed_run(conn, run_id)?),
                    Some(_) => None,
                };
                match (&row.state, failed) {
                    (RowState::Running { .. }, Some(reason)) => {
                        set_failed(conn, &row.id, Some(run_id.as_str()), &reason, now)?;
                        tracing::info!(
                            "queue: the queued release {} failed: {reason}",
                            row.version
                        );
                    }
                    // A person resumed it: it is followed again.
                    (RowState::Failed { .. }, None) => {
                        set_running(conn, &row.id, run_id, now)?;
                    }
                    _ => {}
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }

    /// Start the release on a thread: its git and network work doesn't hold the poll. A start
    /// that is quick is applied in this poll, a slower one in a later.
    fn start_release(
        &mut self,
        conn: &Connection,
        host: &ConductorQueueHost,
        row: &QueueReleaseRow,
        now: DateTime<Utc>,
    ) -> Result<()> {
        let repo = host.repo(conn, &row.repo_id)?;
        self.release_starts
            .start(host, &row.id, repo, row.version.clone())
            .map_err(|e| ConductorError::Workflow(format!("starting a thread: {e}")))?;
        match self.release_starts.take(&row.id, RELEASE_LOOKUP_GRACE) {
            Some(result) => self.applied_start(conn, host, row, result, now),
            None => Ok(()),
        }
    }

    /// Apply what the thread of a start found.
    fn applied_start(
        &mut self,
        conn: &Connection,
        host: &ConductorQueueHost,
        row: &QueueReleaseRow,
        result: Result<ReleaseStart>,
        now: DateTime<Utc>,
    ) -> Result<()> {
        let slug = host.repo(conn, &row.repo_id)?.slug;
        match result {
            Ok(ReleaseStart::Started { run_id }) => {
                self.release_start_tries.remove(&row.id);
                set_running(conn, &row.id, &run_id, now)?;
                tracing::info!(
                    "queue: started release {} of {slug} (run {run_id})",
                    row.version
                );
                Ok(())
            }
            Ok(ReleaseStart::Refused { reason }) => {
                self.release_start_tries.remove(&row.id);
                set_failed(conn, &row.id, None, &reason, now)?;
                Ok(())
            }
            Err(e) => {
                self.release_start_tries.insert(row.id.clone(), now);
                match e {
                    // It starts once usage admits it.
                    ConductorError::UsageAdmissionRefused(_) => {
                        tracing::info!(
                            "queue: release {} of {slug} waits for usage: {e}",
                            row.version
                        );
                        Ok(())
                    }
                    e => Err(e),
                }
            }
        }
    }
}
