//! The run history that `runkon-stats` reads on conductor's database.
//!
//! runkon-flow's store gives the runs, their steps and the waits of `workflow_run_waits`. The
//! pauses for a usage limit are in conductor's own `conductor_usage_waits`
//! ([`super::run_figures`]), which that store doesn't know, so [`ConductorHistory`] adds them.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use runkon_flow::types::{RunSummary, WorkflowRunStep};
use runkon_pool::PoolKey;
use runkon_stats::{
    EndedRuns, FlowHistory, HistoryQuery, HistorySource, Interval, StatsError, UsageHolds,
    WaitKind, WaitRecord,
};
use rusqlite::Connection;

use super::engine_store::ConductorPersistence;
use super::run_figures::{self, UsageWait};
use super::WorkflowRun;

type Result<T> = std::result::Result<T, StatsError>;

/// [`FlowHistory`] over conductor's store, with conductor's usage-limit pauses among the waits.
pub(crate) struct ConductorHistory {
    flow: FlowHistory,
    conn: Arc<Mutex<Connection>>,
}

impl ConductorHistory {
    /// The history on `conn`. `holds` says when a pool was held for a usage limit.
    pub(crate) fn new(conn: Arc<Mutex<Connection>>, holds: UsageHolds) -> Self {
        let store = Arc::new(ConductorPersistence::new(Arc::clone(&conn)));
        ConductorHistory {
            flow: FlowHistory::new(store).with_usage_holds(holds),
            conn,
        }
    }
}

/// `None`, with a warning, when a time can't be read, as [`FlowHistory`] does for its own waits.
fn usage_wait_record(wait: UsageWait) -> Option<WaitRecord> {
    let read = |time: &str| {
        let parsed = WorkflowRun::parse_stored_time(time);
        if parsed.is_none() {
            tracing::warn!(
                run = %wait.run_id,
                "unreadable time '{time}' of a usage-limit pause, left out"
            );
        }
        parsed
    };
    let started_at = read(&wait.started_at)?;
    let ended_at = match &wait.ended_at {
        Some(ended) => Some(read(ended)?),
        None => None,
    };
    Some(WaitRecord {
        step_id: None,
        kind: WaitKind::UsageHold,
        detail: String::new(),
        started_at,
        ended_at,
        run_id: wait.run_id,
    })
}

impl HistorySource for ConductorHistory {
    fn ended_runs(&self, q: &HistoryQuery) -> Result<EndedRuns> {
        self.flow.ended_runs(q)
    }

    fn run(&self, run_id: &str) -> Result<Option<RunSummary>> {
        self.flow.run(run_id)
    }

    fn runs(&self, run_ids: &[String]) -> Result<HashMap<String, RunSummary>> {
        self.flow.runs(run_ids)
    }

    fn steps(&self, run_id: &str) -> Result<Vec<WorkflowRunStep>> {
        self.flow.steps(run_id)
    }

    fn children(&self, run_id: &str) -> Result<Vec<RunSummary>> {
        self.flow.children(run_id)
    }

    fn children_of(&self, run_ids: &[String]) -> Result<HashMap<String, Vec<RunSummary>>> {
        self.flow.children_of(run_ids)
    }

    fn steps_of(&self, run_ids: &[String]) -> Result<HashMap<String, Vec<WorkflowRunStep>>> {
        self.flow.steps_of(run_ids)
    }

    fn waits(&self, run_ids: &[String]) -> Result<Vec<WaitRecord>> {
        let mut waits = self.flow.waits(run_ids)?;
        // The flow store has released the shared connection by now.
        let usage = {
            let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
            run_figures::usage_waits(&conn, run_ids)
                .map_err(|e| StatsError::Source(e.to_string()))?
        };
        waits.extend(usage.into_iter().filter_map(usage_wait_record));
        waits.sort_by_key(|wait| wait.started_at);
        Ok(waits)
    }

    fn records_waits(&self) -> bool {
        self.flow.records_waits()
    }

    fn costs(&self, run_ids: &[String]) -> Result<HashMap<String, f64>> {
        self.flow.costs(run_ids)
    }

    fn usage_holds(&self, pool: &PoolKey, span: Interval) -> Result<Vec<Interval>> {
        self.flow.usage_holds(pool, span)
    }

    fn records_usage_holds(&self) -> bool {
        self.flow.records_usage_holds()
    }
}
