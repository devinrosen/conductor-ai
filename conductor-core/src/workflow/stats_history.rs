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

/// What [`MemoHistory`] has read so far, by run ID. An ID that got nothing back is stored with an
/// empty (or `None`) entry, so it is never asked for again.
#[derive(Default)]
struct Memo {
    runs: HashMap<String, Option<RunSummary>>,
    children: HashMap<String, Vec<RunSummary>>,
    steps: HashMap<String, Vec<WorkflowRunStep>>,
    waits: HashMap<String, Vec<WaitRecord>>,
    costs: HashMap<String, Option<f64>>,
    /// For each pool, the widest span read and the holds it gave.
    holds: HashMap<String, (Interval, Vec<Interval>)>,
    /// Whether the store records waits and usage holds, which it checks in the database each time.
    records_waits: Option<bool>,
    records_usage_holds: Option<bool>,
}

/// The IDs of `ids` that `known` has no entry for, each once, in order.
fn missing<V>(known: &HashMap<String, V>, ids: &[String]) -> Vec<String> {
    distinct(ids)
        .into_iter()
        .filter(|id| !known.contains_key(*id))
        .cloned()
        .collect()
}

/// Each of `ids` once, in order.
fn distinct(ids: &[String]) -> Vec<&String> {
    let mut seen = std::collections::HashSet::new();
    ids.iter().filter(|id| seen.insert(id.as_str())).collect()
}

/// Make sure `memo(self)` has an entry for each of `ids`: read the ones it lacks with one call of
/// `read`, and store each one's part of the answer, or `default()` when it got none.
fn fill<V>(
    memo: &Mutex<Memo>,
    map: impl Fn(&mut Memo) -> &mut HashMap<String, V>,
    ids: &[String],
    read: impl FnOnce(&[String]) -> Result<HashMap<String, V>>,
    default: impl Fn() -> V,
) -> Result<()> {
    let wanted = missing(
        map(&mut memo.lock().unwrap_or_else(|e| e.into_inner())),
        ids,
    );
    if wanted.is_empty() {
        return Ok(());
    }
    let mut got = read(&wanted)?;
    let mut guard = memo.lock().unwrap_or_else(|e| e.into_inner());
    let known = map(&mut guard);
    for id in wanted {
        let value = got.remove(&id).unwrap_or_else(&default);
        known.insert(id, value);
    }
    Ok(())
}

/// What `cache` holds, read with `read` and kept when it holds nothing yet.
fn cached(
    cache: &Mutex<Memo>,
    field: fn(&mut Memo) -> &mut Option<bool>,
    read: impl FnOnce() -> bool,
) -> bool {
    if let Some(known) = *field(&mut cache.lock().unwrap_or_else(|e| e.into_inner())) {
        return known;
    }
    let known = read();
    *field(&mut cache.lock().unwrap_or_else(|e| e.into_inner())) = Some(known);
    known
}

/// [`ConductorHistory`] that keeps what it has read (#4497). Several answers over the same runs,
/// such as a milestone's report over all of its runs and then over each ticket's, read each run's
/// row, children, steps, waits and cost once: a call reads only the IDs it hasn't read yet, with
/// one call of the history below, and answers from what it keeps.
///
/// Usage holds are kept for each pool with the widest span read. A span inside it is answered by
/// cutting the kept holds down to it, which is what runkon-stats does with them anyway: it asks
/// once over the hull of a pool's waits and cuts the answer down to each wait. A hold that hadn't
/// ended is kept ending at the wider span's end, and the cut makes it end where the narrower span
/// does, as a read of the narrower span would. A span outside it is read again and kept instead.
///
/// It keeps everything it read until it is dropped, so it lives for one answer, never longer.
pub(crate) struct MemoHistory {
    inner: ConductorHistory,
    memo: Mutex<Memo>,
}

impl MemoHistory {
    pub(crate) fn new(inner: ConductorHistory) -> Self {
        MemoHistory {
            inner,
            memo: Mutex::new(Memo::default()),
        }
    }

    fn memo(&self) -> std::sync::MutexGuard<'_, Memo> {
        self.memo.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl HistorySource for MemoHistory {
    fn ended_runs(&self, q: &HistoryQuery) -> Result<EndedRuns> {
        self.inner.ended_runs(q)
    }

    fn run(&self, run_id: &str) -> Result<Option<RunSummary>> {
        Ok(self.runs(&[run_id.to_string()])?.remove(run_id))
    }

    fn runs(&self, run_ids: &[String]) -> Result<HashMap<String, RunSummary>> {
        fill(
            &self.memo,
            |m| &mut m.runs,
            run_ids,
            |ids| {
                Ok(self
                    .inner
                    .runs(ids)?
                    .into_iter()
                    .map(|(id, run)| (id, Some(run)))
                    .collect())
            },
            || None,
        )?;
        let memo = self.memo();
        Ok(distinct(run_ids)
            .into_iter()
            .filter_map(|id| Some((id.clone(), memo.runs.get(id)?.clone()?)))
            .collect())
    }

    fn steps(&self, run_id: &str) -> Result<Vec<WorkflowRunStep>> {
        Ok(self
            .steps_of(&[run_id.to_string()])?
            .remove(run_id)
            .unwrap_or_default())
    }

    fn children(&self, run_id: &str) -> Result<Vec<RunSummary>> {
        Ok(self
            .children_of(&[run_id.to_string()])?
            .remove(run_id)
            .unwrap_or_default())
    }

    fn children_of(&self, run_ids: &[String]) -> Result<HashMap<String, Vec<RunSummary>>> {
        fill(
            &self.memo,
            |m| &mut m.children,
            run_ids,
            |ids| self.inner.children_of(ids),
            Vec::new,
        )?;
        let memo = self.memo();
        Ok(distinct(run_ids)
            .into_iter()
            .filter_map(|id| {
                let children = memo.children.get(id)?;
                (!children.is_empty()).then(|| (id.clone(), children.clone()))
            })
            .collect())
    }

    fn steps_of(&self, run_ids: &[String]) -> Result<HashMap<String, Vec<WorkflowRunStep>>> {
        fill(
            &self.memo,
            |m| &mut m.steps,
            run_ids,
            |ids| self.inner.steps_of(ids),
            Vec::new,
        )?;
        let memo = self.memo();
        Ok(distinct(run_ids)
            .into_iter()
            .filter_map(|id| {
                let steps = memo.steps.get(id)?;
                (!steps.is_empty()).then(|| (id.clone(), steps.clone()))
            })
            .collect())
    }

    /// The waits of the runs, by start as [`ConductorHistory::waits`] has them. Waits that start
    /// at the same moment keep the order of the runs asked for.
    fn waits(&self, run_ids: &[String]) -> Result<Vec<WaitRecord>> {
        fill(
            &self.memo,
            |m| &mut m.waits,
            run_ids,
            |ids| {
                Ok(crate::db::group_by_key(
                    self.inner
                        .waits(ids)?
                        .into_iter()
                        .map(|wait| (wait.run_id.clone(), wait)),
                ))
            },
            Vec::new,
        )?;
        let memo = self.memo();
        let mut waits: Vec<WaitRecord> = distinct(run_ids)
            .into_iter()
            .flat_map(|id| memo.waits.get(id).into_iter().flatten().cloned())
            .collect();
        waits.sort_by_key(|wait| wait.started_at);
        Ok(waits)
    }

    fn records_waits(&self) -> bool {
        cached(
            &self.memo,
            |m| &mut m.records_waits,
            || self.inner.records_waits(),
        )
    }

    fn costs(&self, run_ids: &[String]) -> Result<HashMap<String, f64>> {
        fill(
            &self.memo,
            |m| &mut m.costs,
            run_ids,
            |ids| {
                Ok(self
                    .inner
                    .costs(ids)?
                    .into_iter()
                    .map(|(id, cost)| (id, Some(cost)))
                    .collect())
            },
            || None,
        )?;
        let memo = self.memo();
        Ok(distinct(run_ids)
            .into_iter()
            .filter_map(|id| Some((id.clone(), (*memo.costs.get(id)?)?)))
            .collect())
    }

    fn usage_holds(&self, pool: &PoolKey, span: Interval) -> Result<Vec<Interval>> {
        if let Some((read, holds)) = self.memo().holds.get(pool.as_str()) {
            if read.start <= span.start && span.end <= read.end {
                return Ok(runkon_stats::interval::clip(holds, span));
            }
        }
        let holds = self.inner.usage_holds(pool, span)?;
        self.memo()
            .holds
            .insert(pool.as_str().to_string(), (span, holds.clone()));
        Ok(holds)
    }

    fn records_usage_holds(&self) -> bool {
        cached(
            &self.memo,
            |m| &mut m.records_usage_holds,
            || self.inner.records_usage_holds(),
        )
    }
}
