//! Steps that take longer than usual, or stopped making progress (#4003).
//!
//! The rule that `queue wait` and `queue status` use. It answers for one run and the runs below
//! it, and knows nothing of the queue, so that other readers of a run's status can ask it too.
//!
//! - **The limit** of a step is the p95 of its recent runs times `[queue] stall_margin`, never
//!   below `stall_floor_minutes`. Its runs are the completed steps of the same name in completed
//!   runs of the same workflow: in the same repo, or in all repos when there are fewer than
//!   `stall_min_samples`. With fewer there too it is `stall_default_minutes`.
//! - **`slow`** is a step past its limit. **`stalled`** is one past its limit with no sign of
//!   progress for the floor time. For an agent that is no event and no growth of its log. For a
//!   script it is no new progress (`progress_at`), whatever it printed since, and it counts only
//!   for one that has reported progress in this attempt ([`super::step_progress`], #4123, #4616):
//!   any other script may just be quiet, so it is only ever `slow`. A retry has a row of its own
//!   and a resume clears the row, so a row's progress is always of this attempt.
//! - **What a script says it waits for** (`script_wait`, #4616): one that waits for a person isn't
//!   a delay at all while it waits. One that waits quietly is only `slow` until its `until`, and
//!   always without one; after `until`, its progress counts from `until` at the earliest.
//! - **Waits don't count**, for a pool place, an outside source, a usage limit or a person: neither
//!   in a step's time so far nor in the runs it is compared with. A step that waits for a person
//!   isn't looked at.
//! - A `call workflow` step isn't looked at either, only the steps of the child run, so one hang
//!   is one delay.
//!
//! [`claim`] records what was reported, in `step_delay_reports`, so that several watchers report
//! a delay once. Everything else only reads.
//!
//! This is not the stall of `conductor workflow wait`, which means that the run's engine died.

use std::collections::HashMap;
use std::time::Duration as StdDuration;

use chrono::{DateTime, Duration, SecondsFormat, Utc};
use runkon_stats::{percentile, Interval};
use rusqlite::{named_params, Connection, OptionalExtension};
use serde::Serialize;

use super::manager::{parse_script_wait, parse_step_progress};
use super::working_time::working_ms;
use super::{
    ScriptWait, StepProgress, WorkflowRun, ANCESTORS_SEEDED_CTE, ROOTS_RUNS_CTE, ROOTS_TREE_CTE,
    RUN_TREE_CTE,
};
use crate::agent::AgentManager;
use crate::config::QueueConfig;
use crate::db::query_collect;
use crate::error::Result;

/// SQL list of the roles whose steps do the work themselves. A `workflow`, `foreach` or `loop`
/// step only waits for others, and a gate waits for an answer.
const WORKING_ROLES_SQL: &str = "'actor', 'reviewer', 'script'";

const ROLE_SCRIPT: &str = "script";

/// The longest history looked at, so that any `stall_window_days` gives a valid date.
const MAX_WINDOW_DAYS: u32 = 36_500;

/// How far past its usual time a step is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum DelayLevel {
    /// Past its limit.
    Slow,
    /// Past its limit, with no progress for `[queue] stall_floor_minutes`: an agent step without
    /// an event, or a script step that reported progress and then no new progress, whatever it
    /// printed since.
    Stalled,
}

impl DelayLevel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Slow => "slow",
            Self::Stalled => "stalled",
        }
    }
}

/// Where a step's limit comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum LimitSource {
    /// The step's recent runs in the same repo.
    Repo,
    /// Its recent runs in all repos, because the repo has too few.
    AllRepos,
    /// `[queue] stall_default_minutes`, because there are too few in all repos.
    Default,
}

/// How long a step may take before it counts as slow, and why.
#[derive(Debug, Clone, PartialEq)]
pub struct StepLimit {
    pub limit_ms: i64,
    pub source: LimitSource,
    /// The p95 the limit was worked out from; `None` for the default.
    pub p95_ms: Option<i64>,
    /// The runs that `source` had: for the default, the too few in all repos.
    pub samples: usize,
    /// The slug of the step's repo and the runs it had there; `None` for a run without a repo.
    pub repo: Option<(String, usize)>,
    /// The fewest runs that give a p95.
    pub min_samples: usize,
    pub margin: f64,
    /// Whether the floor raised the limit.
    pub floored: bool,
}

/// What a [`LastChange`] is of.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeKind {
    /// An agent's events and its log.
    Agent,
    /// A script's reported progress.
    Progress,
}

/// When a step last made progress.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LastChange {
    pub kind: ChangeKind,
    pub at: DateTime<Utc>,
    /// How long ago, in time the machine was awake since it last woke.
    pub age_ms: i64,
}

/// A running step past its limit.
#[derive(Debug, Clone, PartialEq)]
pub struct StepDelay {
    pub level: DelayLevel,
    /// The run that has the step: the item's own, or a child's.
    pub run_id: String,
    pub workflow: String,
    pub step_id: String,
    pub step_name: String,
    pub started_at: String,
    /// The step's time so far, without its waits.
    pub elapsed_ms: i64,
    pub limit: StepLimit,
    /// `None` for a script that reported no progress.
    pub last_change: Option<LastChange>,
}

impl StepDelay {
    /// Why the step counts as delayed, such as `implement 41 min, limit 36.4 min (p95 18.2 × 2
    /// from 46 alpha runs)`.
    pub fn describe(&self) -> String {
        let mut text = format!(
            "{} {} min, limit {}",
            self.step_name,
            minutes(self.elapsed_ms),
            self.limit.describe()
        );
        if let (DelayLevel::Stalled, Some(change)) = (self.level, self.last_change) {
            let what = match change.kind {
                ChangeKind::Agent => "change",
                ChangeKind::Progress => "progress",
            };
            text.push_str(&format!(", no {what} for {} min", minutes(change.age_ms)));
        }
        text
    }

    fn over_ms(&self) -> i64 {
        self.elapsed_ms - self.limit.limit_ms
    }
}

impl StepLimit {
    fn describe(&self) -> String {
        let floor = match (self.floored, self.source) {
            (false, _) => "",
            (true, LimitSource::Default) => "the floor, above ",
            (true, _) => "the floor; ",
        };
        let usual = |from: String| {
            let p95 = minutes(self.p95_ms.unwrap_or_default());
            format!("p95 {p95} × {} from {from}", self.margin)
        };
        let why = match (self.source, &self.repo) {
            (LimitSource::Repo, repo) => {
                let slug = repo.as_ref().map_or("repo", |(slug, _)| slug.as_str());
                usual(format!("{} {slug} {}", self.samples, runs(self.samples)))
            }
            (LimitSource::AllRepos, repo) => {
                let few = repo
                    .as_ref()
                    .map(|(slug, n)| format!("; {slug} has {n}, under {}", self.min_samples))
                    .unwrap_or_default();
                let n = self.samples;
                usual(format!("{n} {} in all repos{few}", runs(n)))
            }
            (LimitSource::Default, _) => format!(
                "the default; {} {} in all repos, under {}",
                self.samples,
                runs(self.samples),
                self.min_samples
            ),
        };
        format!("{} min ({floor}{why})", minutes(self.limit_ms))
    }
}

fn runs(n: usize) -> &'static str {
    if n == 1 {
        "run"
    } else {
        "runs"
    }
}

/// Minutes with at most one decimal: `41`, `36.4`.
fn minutes(ms: i64) -> String {
    let text = format!("{:.1}", ms as f64 / 60_000.0);
    match text.strip_suffix(".0") {
        Some(whole) => whole.to_string(),
        None => text,
    }
}

fn minutes_ms(minutes: u32) -> i64 {
    i64::from(minutes) * 60_000
}

/// How long, in minutes, a step's limit is kept before its history is read again.
const LIMIT_TTL_MINUTES: i64 = 5;

/// The repo ID, workflow and step name that a limit is worked out for.
type LimitKey = (Option<String>, String, String);

/// A step past its limit, with its root, its working time in ms, its limit and when it last
/// could have changed.
type PastStep<'a> = (
    &'a str,
    &'a RunningStep,
    i64,
    StepLimit,
    Option<DateTime<Utc>>,
);

/// The limits worked out so far, each with when. A caller that polls keeps one, so that a step's
/// history isn't read on every poll.
#[derive(Debug, Default)]
pub struct StepLimits(HashMap<LimitKey, (DateTime<Utc>, StepLimit)>);

/// Finds the delayed steps of runs.
pub(crate) struct StepDelays<'a> {
    config: &'a QueueConfig,
    limits: &'a mut StepLimits,
}

impl<'a> StepDelays<'a> {
    pub(crate) fn new(config: &'a QueueConfig, limits: &'a mut StepLimits) -> Self {
        Self { config, limits }
    }

    /// The steps past their limit in `run_id` and the runs below it, the worst first: a stalled
    /// one before a slow one, then the one longest past its limit. `awake` is how long the
    /// machine has been awake ([`crate::process_utils::awake_for`]): a step can't have made
    /// progress while it slept. [`Self::of_runs`] of the one run; the queue asks about many.
    #[cfg(test)]
    pub(crate) fn of_run(
        &mut self,
        conn: &Connection,
        run_id: &str,
        now: DateTime<Utc>,
        awake: Option<StdDuration>,
    ) -> Result<Vec<StepDelay>> {
        let steps = running_steps_in_trees(conn, &[run_id])?;
        Ok(self
            .of_runs(conn, &steps, now, awake)?
            .remove(run_id)
            .unwrap_or_default())
    }

    /// [`Self::of_run`] of each root of `steps_by_root`, given its running steps as
    /// [`running_steps_in_trees`] reads them: root → its delayed steps, the worst first. The
    /// working times and the last changes of all the steps are read in a fixed number of queries
    /// (#4666). The limits are not: each is kept in [`StepLimits`] by repo, workflow and step
    /// name, and read only for a step past the floor, so they grow with the step names, not with
    /// the runs. A root without running steps isn't in the map.
    pub(crate) fn of_runs(
        &mut self,
        conn: &Connection,
        steps_by_root: &HashMap<String, Vec<RunningStep>>,
        now: DateTime<Utc>,
        awake: Option<StdDuration>,
    ) -> Result<HashMap<String, Vec<StepDelay>>> {
        let floor_ms = minutes_ms(self.config.stall_floor_minutes);
        let all: Vec<&RunningStep> = steps_by_root.values().flatten().collect();
        let waits = WaitRows::read(
            conn,
            &crate::db::unique_ids(all.iter().map(|step| step.run_id.as_str())),
            &crate::db::unique_ids(all.iter().filter_map(|step| step.agent_run_id())),
        )?;
        // The steps past their limit, by root, each with when it last could have changed.
        // `None` for a script that is only ever slow for now.
        let mut past: Vec<PastStep> = Vec::new();
        // Roots in a fixed order, so that the limits are read in the same order every time.
        let mut roots: Vec<&String> = steps_by_root.keys().collect();
        roots.sort_unstable();
        for root in roots {
            for step in &steps_by_root[root] {
                // What the script says it waits for (#4616). One that waits for a person isn't
                // looked at, so its history isn't read.
                let rule = script_rule(step, now);
                if rule == ScriptRule::NotDelayed {
                    continue;
                }
                let time = WorkflowRun::parse_stored_time(&step.started_at).and_then(|start| {
                    waits
                        .working_time(&step.run_id, step.agent_run_id(), start, now)
                        .map(|time| (start, time))
                });
                let Some((start, time)) = time else {
                    tracing::warn!(
                        step_id = step.id.as_str(),
                        "unreadable time: not checked for a delay"
                    );
                    continue;
                };
                // No limit is below the floor, so the history of a younger step isn't read.
                if time.working_ms <= floor_ms {
                    continue;
                }
                let limit = self.limit(conn, step, now)?;
                if time.working_ms <= limit.limit_ms {
                    continue;
                }
                let since = time.last_wait_end.map_or(start, |end| end.max(start));
                let since = match rule {
                    ScriptRule::NotDelayed | ScriptRule::Slow => None,
                    ScriptRule::Progress { not_before } => {
                        Some(not_before.map_or(since, |at| at.max(since)))
                    }
                };
                past.push((root.as_str(), step, time.working_ms, limit, since));
            }
        }
        let agent_runs = crate::db::unique_ids(
            past.iter()
                .filter(|(_, step, ..)| !step.is_script())
                .filter_map(|(_, step, ..)| step.agent_run_id()),
        );
        let changes = agent_changes(conn, &agent_runs)?;
        let mut out: HashMap<String, Vec<StepDelay>> = HashMap::new();
        for (root, step, working_ms, limit, since) in past {
            let changed = match since {
                None => None,
                Some(since) if !step.is_script() => {
                    let at = step
                        .agent_run_id()
                        .and_then(|run| changes.get(run).copied().flatten())
                        .map_or(since, |at| at.max(since));
                    Some((ChangeKind::Agent, at))
                }
                Some(since) => Some((ChangeKind::Progress, step.last_progress(since))),
            };
            let last_change = changed.map(|(kind, at)| {
                let awake_ms = awake.map_or(i64::MAX, |a| {
                    i64::try_from(a.as_millis()).unwrap_or(i64::MAX)
                });
                let age_ms = (now - at).num_milliseconds().clamp(0, awake_ms);
                LastChange { kind, at, age_ms }
            });
            let level = match last_change {
                Some(change) if change.age_ms >= floor_ms => DelayLevel::Stalled,
                _ => DelayLevel::Slow,
            };
            out.entry(root.to_string()).or_default().push(StepDelay {
                level,
                run_id: step.run_id.clone(),
                workflow: step.workflow.clone(),
                step_id: step.id.clone(),
                step_name: step.name.clone(),
                started_at: step.started_at.clone(),
                elapsed_ms: working_ms,
                limit,
                last_change,
            });
        }
        for delays in out.values_mut() {
            delays.sort_by_key(|d| (d.level != DelayLevel::Stalled, -d.over_ms()));
        }
        Ok(out)
    }

    /// The limit of `step`: the kept one, unless it is `LIMIT_TTL_MINUTES` old.
    fn limit(
        &mut self,
        conn: &Connection,
        step: &RunningStep,
        now: DateTime<Utc>,
    ) -> Result<StepLimit> {
        let key = (
            step.repo.as_ref().map(|(id, _)| id.clone()),
            step.workflow.clone(),
            step.name.clone(),
        );
        if let Some((at, limit)) = self.limits.0.get(&key) {
            if now - *at < Duration::minutes(LIMIT_TTL_MINUTES) {
                return Ok(limit.clone());
            }
        }
        let limit = step_limit(conn, step, self.config, now)?;
        self.limits.0.insert(key, (now, limit.clone()));
        Ok(limit)
    }
}

/// A step that is working now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunningStep {
    pub id: String,
    /// The run that has the step: the one asked about, or one below it.
    pub run_id: String,
    pub workflow: String,
    /// The ID and slug of the run's repo.
    pub repo: Option<(String, String)>,
    pub name: String,
    pub role: String,
    pub started_at: String,
    pub child_run_id: Option<String>,
    /// What a script reported in this attempt, and when it last printed anything.
    pub progress: Option<StepProgress>,
    pub last_output_at: Option<String>,
    /// When the script's progress last changed; `None` before it reported any, and on a row an
    /// older engine wrote.
    pub progress_at: Option<String>,
    /// What the script says it waits for; `None` when it doesn't wait.
    pub script_wait: Option<ScriptWait>,
}

impl RunningStep {
    fn is_script(&self) -> bool {
        self.role == ROLE_SCRIPT
    }

    fn agent_run_id(&self) -> Option<&str> {
        agent_run_of(&self.role, self.child_run_id.as_deref())
    }

    /// When a script's progress last changed, but not before `since`: its start, the end of its
    /// last wait, or the `until` of a quiet wait that passed. A row an older engine wrote has no
    /// `progress_at`, and then it is when the script last printed.
    fn last_progress(&self, since: DateTime<Utc>) -> DateTime<Utc> {
        self.progress_at
            .as_deref()
            .or(self.last_output_at.as_deref())
            .and_then(WorkflowRun::parse_stored_time)
            .map_or(since, |at| at.max(since))
    }
}

/// How a step past its limit is judged, by what it says it waits for (#4616).
#[derive(Debug, PartialEq, Eq)]
enum ScriptRule {
    /// A script that waits for a person: not a delay while it waits.
    NotDelayed,
    /// Only ever `slow` for now: a script that reported no progress, or that waits quietly and
    /// hasn't reached its `until`, or has none.
    Slow,
    /// By its progress, counted from `not_before` at the earliest (a quiet wait's `until` that
    /// passed). An agent step is always judged so.
    Progress { not_before: Option<DateTime<Utc>> },
}

fn script_rule(step: &RunningStep, now: DateTime<Utc>) -> ScriptRule {
    if !step.is_script() {
        return ScriptRule::Progress { not_before: None };
    }
    let not_before = match &step.script_wait {
        Some(ScriptWait::Person { .. }) => return ScriptRule::NotDelayed,
        Some(ScriptWait::Quiet { until: None, .. }) => return ScriptRule::Slow,
        Some(ScriptWait::Quiet {
            until: Some(until), ..
        }) if *until > now => return ScriptRule::Slow,
        Some(ScriptWait::Quiet { until, .. }) => *until,
        // A kind this build doesn't know counts as no wait.
        _ => None,
    };
    if step.progress.is_none() {
        return ScriptRule::Slow;
    }
    ScriptRule::Progress { not_before }
}

/// The agent run of a step with `role`: its `child_run_id`, unless it is a script.
fn agent_run_of<'a>(role: &str, child_run_id: Option<&'a str>) -> Option<&'a str> {
    child_run_id.filter(|_| role != ROLE_SCRIPT)
}

/// The steps at work in each of `roots` and the runs below it, in one query however many there
/// are (#4666): root → its steps, by step ID. One whose agent waits for a person is left out. A
/// step that needs a pool place gets its row only once it has one. A step in the trees of two
/// roots is in each. A root without running steps isn't in the map; no roots read nothing.
pub(crate) fn running_steps_in_trees(
    conn: &Connection,
    roots: &[&str],
) -> Result<HashMap<String, Vec<RunningStep>>> {
    let roots = crate::db::unique_ids(roots.iter().copied());
    let mut out: HashMap<String, Vec<RunningStep>> = HashMap::new();
    if roots.is_empty() {
        return Ok(out);
    }
    // The steps are looked up by run, the trees' runs first (`CROSS JOIN` keeps that order), and
    // not by status (`+s.status`, #4339).
    let rows: Vec<(String, RunningStep)> = query_collect(
        conn,
        &format!(
            "{ROOTS_TREE_CTE}, {ROOTS_RUNS_CTE}
             SELECT {RUNNING_STEP_COLUMNS}, t.root \
             FROM runs t \
             CROSS JOIN workflow_run_steps s \
             {RUNNING_STEP_JOINS} \
             WHERE s.workflow_run_id = t.id AND r.status = 'running' \
               AND +s.status = 'running' AND s.role IN ({WORKING_ROLES_SQL}) \
               AND s.started_at IS NOT NULL \
               AND NOT EXISTS (SELECT 1 FROM agent_runs a WHERE a.id = s.child_run_id \
                               AND a.status = 'waiting_for_feedback') \
             ORDER BY s.id"
        ),
        named_params! { ":roots": crate::db::json_ids(&roots)? },
        |r| Ok((r.get(13)?, running_step_of(r)?)),
    )?;
    for (root, step) in rows {
        out.entry(root).or_default().push(step);
    }
    Ok(out)
}

/// Every running script step, of any run (#4123).
pub fn running_scripts(conn: &Connection) -> Result<Vec<RunningStep>> {
    select_running_steps(
        conn,
        &format!(
            "SELECT {RUNNING_STEP_COLUMNS} FROM workflow_run_steps s {RUNNING_STEP_JOINS} \
             WHERE s.status = 'running' AND s.role = '{ROLE_SCRIPT}' ORDER BY s.id"
        ),
        [],
    )
}

/// The columns of a [`RunningStep`], of the step `s`, its run `r` and that run's repo `p`
/// ([`RUNNING_STEP_JOINS`]), in the order [`running_step_of`] reads them.
const RUNNING_STEP_COLUMNS: &str = "s.id, s.workflow_run_id, r.workflow_name, p.id, p.slug, \
            s.step_name, s.role, s.started_at, s.child_run_id, s.progress, s.last_output_at, \
            s.progress_at, s.script_wait";

/// The run `r` and the repo `p` of the step `s`, for [`RUNNING_STEP_COLUMNS`].
const RUNNING_STEP_JOINS: &str = "JOIN workflow_runs r ON r.id = s.workflow_run_id \
     LEFT JOIN repos p ON p.id = r.repo_id";

fn select_running_steps(
    conn: &Connection,
    sql: &str,
    params: impl rusqlite::Params,
) -> Result<Vec<RunningStep>> {
    query_collect(conn, sql, params, running_step_of)
}

/// The [`RunningStep`] of a row that starts with [`RUNNING_STEP_COLUMNS`].
fn running_step_of(r: &rusqlite::Row<'_>) -> rusqlite::Result<RunningStep> {
    let repo_id: Option<String> = r.get(3)?;
    let slug: Option<String> = r.get(4)?;
    let id: String = r.get(0)?;
    let progress: Option<String> = r.get(9)?;
    let script_wait: Option<String> = r.get(12)?;
    Ok(RunningStep {
        progress: parse_step_progress(progress.as_deref(), &id),
        last_output_at: r.get(10)?,
        progress_at: r.get(11)?,
        script_wait: parse_script_wait(script_wait.as_deref(), &id),
        id,
        run_id: r.get(1)?,
        workflow: r.get(2)?,
        repo: repo_id.zip(slug),
        name: r.get(5)?,
        role: r.get(6)?,
        started_at: r.get(7)?,
        child_run_id: r.get(8)?,
    })
}

/// How long a step worked, and when its last wait ended.
struct WorkingTime {
    working_ms: i64,
    last_wait_end: Option<DateTime<Utc>>,
}

/// The time from `start` to `end` of a step of `run_id`, less its waits: those of its run, the
/// usage limits of the runs above it, and the questions its agent asked a person. A wait with no
/// end lasts until `end`. `None` when a time can't be read. [`WaitRows`] of the one step.
fn working_time(
    conn: &Connection,
    run_id: &str,
    agent_run_id: Option<&str>,
    start: DateTime<Utc>,
    end: DateTime<Utc>,
) -> Result<Option<WorkingTime>> {
    let agent_runs: Vec<&str> = agent_run_id.into_iter().collect();
    Ok(
        WaitRows::read(conn, &[run_id], &agent_runs)?.working_time(
            run_id,
            agent_run_id,
            start,
            end,
        ),
    )
}

/// A wait as stored: when it started, and when it ended, if it did.
type StoredWait = (String, Option<String>);

/// The waits that [`working_time`] takes out of a step's time, for the steps of many runs, read
/// in one query however many there are (#4666).
#[derive(Default)]
struct WaitRows {
    /// The waits of each run, by run ID.
    runs: HashMap<String, Vec<StoredWait>>,
    /// The usage limits of each run and the runs above it, by the run ID.
    usage: HashMap<String, Vec<StoredWait>>,
    /// The questions each agent run asked a person, by agent run ID.
    questions: HashMap<String, Vec<StoredWait>>,
}

impl WaitRows {
    /// The waits of the steps of `run_ids`, and of the agents `agent_run_ids`.
    fn read(conn: &Connection, run_ids: &[&str], agent_run_ids: &[&str]) -> Result<Self> {
        let mut out = Self::default();
        if run_ids.is_empty() && agent_run_ids.is_empty() {
            return Ok(out);
        }
        let rows: Vec<(String, String, String, Option<String>)> = query_collect(
            conn,
            &format!(
                "{ANCESTORS_SEEDED_CTE}
             SELECT 'run', w.run_id, w.started_at, w.ended_at FROM workflow_run_waits w \
             WHERE w.run_id IN (SELECT value FROM json_each(:runs)) \
             UNION ALL \
             SELECT 'usage', up.seed, u.started_at, u.ended_at \
             FROM up JOIN conductor_usage_waits u ON u.run_id = up.id \
             UNION ALL \
             SELECT 'question', f.run_id, f.created_at, f.responded_at FROM feedback_requests f \
             WHERE f.run_id IN (SELECT value FROM json_each(:agents))"
            ),
            named_params! {
                ":runs": crate::db::json_ids(run_ids)?,
                ":agents": crate::db::json_ids(agent_run_ids)?,
            },
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )?;
        for (kind, id, from, to) in rows {
            let of = match kind.as_str() {
                "run" => &mut out.runs,
                "usage" => &mut out.usage,
                _ => &mut out.questions,
            };
            of.entry(id).or_default().push((from, to));
        }
        Ok(out)
    }

    /// [`working_time`] of a step of `run_id` whose agent is `agent_run_id`, from the waits read.
    fn working_time(
        &self,
        run_id: &str,
        agent_run_id: Option<&str>,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> Option<WorkingTime> {
        fn of<'m>(map: &'m HashMap<String, Vec<StoredWait>>, id: Option<&str>) -> &'m [StoredWait] {
            id.and_then(|id| map.get(id)).map_or(&[], Vec::as_slice)
        }
        let stored = of(&self.runs, Some(run_id))
            .iter()
            .chain(of(&self.usage, Some(run_id)))
            .chain(of(&self.questions, agent_run_id));
        let mut waits = Vec::new();
        let mut last_wait_end: Option<DateTime<Utc>> = None;
        for (from, to) in stored {
            let from = WorkflowRun::parse_stored_time(from)?;
            let to = match to {
                Some(to) => {
                    let to = WorkflowRun::parse_stored_time(to)?;
                    last_wait_end = last_wait_end.max(Some(to));
                    to
                }
                None => end,
            };
            waits.push(Interval::new(from, to));
        }
        Some(WorkingTime {
            working_ms: working_ms(Interval::new(start, end), &waits),
            last_wait_end,
        })
    }
}

/// The latest sign of progress of each of the agent runs `agent_run_ids`, by run: the newest of
/// its events and the last write to its log; `None` for a run with neither. One query for the
/// events and one for the runs, however many there are (#4666); a step's last change is the
/// later of this and when it started or its last wait ended.
fn agent_changes(
    conn: &Connection,
    agent_run_ids: &[&str],
) -> Result<HashMap<String, Option<DateTime<Utc>>>> {
    if agent_run_ids.is_empty() {
        return Ok(HashMap::new());
    }
    // `strftime` gives every stored format the same one, so that MAX compares times.
    let events: Vec<(String, Option<String>, Option<String>)> = query_collect(
        conn,
        "SELECT run_id, MAX(strftime('%Y-%m-%dT%H:%M:%fZ', started_at)), \
                MAX(strftime('%Y-%m-%dT%H:%M:%fZ', ended_at)) \
         FROM agent_run_events WHERE run_id IN (SELECT value FROM json_each(:runs)) \
         GROUP BY run_id",
        named_params! { ":runs": crate::db::json_ids(agent_run_ids)? },
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    let mut events: HashMap<String, (Option<String>, Option<String>)> = events
        .into_iter()
        .map(|(run, started, ended)| (run, (started, ended)))
        .collect();
    let runs = AgentManager::new(conn).get_runs_by_ids(agent_run_ids)?;
    Ok(agent_run_ids
        .iter()
        .map(|&id| {
            let (started, ended) = events.remove(id).unwrap_or_default();
            // A run without a log, or with one that can't be read, has only its events.
            let written = runs
                .get(id)
                .and_then(|run| run.log_path().ok())
                .and_then(|path| std::fs::metadata(path).ok())
                .and_then(|meta| meta.modified().ok())
                .map(DateTime::<Utc>::from);
            let latest = [started, ended]
                .into_iter()
                .flatten()
                .filter_map(|t| WorkflowRun::parse_stored_time(&t))
                .chain(written)
                .max();
            (id.to_string(), latest)
        })
        .collect())
}

/// The limit of `step`, from its runs in its repo, else in all repos, else the default.
fn step_limit(
    conn: &Connection,
    step: &RunningStep,
    config: &QueueConfig,
    now: DateTime<Utc>,
) -> Result<StepLimit> {
    let min_samples = config.stall_min_samples as usize;
    let floor_ms = minutes_ms(config.stall_floor_minutes);
    let limit = |source, samples: &[i64], repo| {
        let p95_ms = (source != LimitSource::Default)
            .then(|| {
                let mut sorted = samples.to_vec();
                sorted.sort_unstable();
                percentile(&sorted, 95)
            })
            .flatten();
        let wanted = match p95_ms {
            Some(p95) => (p95 as f64 * config.stall_margin).round() as i64,
            None => minutes_ms(config.stall_default_minutes),
        };
        StepLimit {
            limit_ms: wanted.max(floor_ms),
            source,
            p95_ms,
            samples: samples.len(),
            repo,
            min_samples,
            margin: config.stall_margin,
            floored: wanted < floor_ms,
        }
    };
    let mut repo = None;
    if let Some((repo_id, slug)) = &step.repo {
        let samples = samples(conn, step, Some(repo_id), config, now)?;
        repo = Some((slug.clone(), samples.len()));
        if samples.len() >= min_samples {
            return Ok(limit(LimitSource::Repo, &samples, repo));
        }
    }
    let samples = samples(conn, step, None, config, now)?;
    let source = if samples.len() >= min_samples {
        LimitSource::AllRepos
    } else {
        LimitSource::Default
    };
    Ok(limit(source, &samples, repo))
}

/// How long the latest runs of `step` took, in ms, newest first: its completed rows in completed
/// runs of the same workflow, in repo `repo_id` or in all. Each retry and loop round has a row of
/// its own. Runs that a usage limit stopped, that were resumed or that were dry are left out.
fn samples(
    conn: &Connection,
    step: &RunningStep,
    repo_id: Option<&str>,
    config: &QueueConfig,
    now: DateTime<Utc>,
) -> Result<Vec<i64>> {
    let max = config.stall_max_samples as usize;
    let from = now - Duration::days(i64::from(config.stall_window_days.min(MAX_WINDOW_DAYS)));
    // As in `run_figures`: stored times differ in format, so `datetime()` decides, and the plain
    // comparison with a day lets the index narrow the rows down.
    let mut stmt = conn.prepare_cached(&format!(
        "SELECT s.workflow_run_id, s.role, s.child_run_id, s.started_at, s.ended_at, r.generation \
         FROM workflow_runs r JOIN workflow_run_steps s ON s.workflow_run_id = r.id \
         WHERE r.workflow_name = :workflow AND r.started_at >= :from_day \
           AND datetime(r.started_at) >= datetime(:from) \
           AND r.status = 'completed' AND r.dry_run = 0 AND r.usage_limit_resumes = 0 \
           AND (:repo IS NULL OR r.repo_id = :repo) \
           AND NOT EXISTS (SELECT 1 FROM conductor_usage_waits u WHERE u.run_id = r.id) \
           AND s.step_name = :step AND s.status = 'completed' \
           AND s.role IN ({WORKING_ROLES_SQL}) \
           AND s.started_at IS NOT NULL AND s.ended_at IS NOT NULL \
         ORDER BY datetime(s.started_at) DESC, s.id DESC"
    ))?;
    let mut rows = stmt.query(named_params! {
        ":workflow": step.workflow,
        ":from_day": (from - Duration::days(1)).format("%Y-%m-%d").to_string(),
        ":from": from.to_rfc3339(),
        ":repo": repo_id,
        ":step": step.name,
    })?;
    let mut resumed: HashMap<String, bool> = HashMap::new();
    let mut samples = Vec::new();
    while samples.len() < max {
        let Some(row) = rows.next()? else { break };
        let run_id: String = row.get(0)?;
        let role: String = row.get(1)?;
        let child_run_id: Option<String> = row.get(2)?;
        let (started, ended): (String, String) = (row.get(3)?, row.get(4)?);
        let generation: i64 = row.get(5)?;
        let was_resumed = match resumed.get(&run_id) {
            Some(known) => *known,
            None => {
                let was = was_resumed(conn, &run_id, generation)?;
                resumed.insert(run_id.clone(), was);
                was
            }
        };
        if was_resumed {
            continue;
        }
        let (Some(start), Some(end)) = (
            WorkflowRun::parse_stored_time(&started),
            WorkflowRun::parse_stored_time(&ended),
        ) else {
            continue;
        };
        let agent_run_id = agent_run_of(&role, child_run_id.as_deref());
        if let Some(time) = working_time(conn, &run_id, agent_run_id, start, end)? {
            samples.push(time.working_ms);
        }
    }
    Ok(samples)
}

/// Whether `run_id` was resumed after it ended or its engine died. A `stopped` wait is the gap
/// before a resume. A run that was resumed before conductor recorded those (#4286), or whose
/// engine died, has none, but every start of its engine raises `generation`. So does the start
/// after a wait for a pool place, which ends no step: those are the `pool` waits of the run and
/// the runs below it.
fn was_resumed(conn: &Connection, run_id: &str, generation: i64) -> Result<bool> {
    let has_gap: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM workflow_run_waits \
                        WHERE run_id = :run AND kind = 'stopped')",
        named_params! { ":run": run_id },
        |r| r.get(0),
    )?;
    if has_gap || generation <= 1 {
        return Ok(has_gap);
    }
    let pool_waits: i64 = conn.query_row(
        &format!(
            "{RUN_TREE_CTE}
             SELECT COUNT(*) FROM workflow_run_waits \
             WHERE kind = 'pool' AND run_id IN (SELECT id FROM tree)"
        ),
        named_params! { ":root": run_id },
        |r| r.get(0),
    )?;
    Ok(generation - 1 > pool_waits)
}

/// Holds while a step may be reported as stalled: it never was, the last report is old enough, or
/// the step made progress since.
const STALLED_IS_NEWS: &str = "(stalled_reported_at IS NULL \
     OR julianday(stalled_reported_at) <= julianday(:repeat_before) \
     OR julianday(:change) > julianday(stalled_last_change_at))";

/// Record that the caller reports `delay`. False when there is nothing new to report: `slow` is
/// reported once per step, and not after `stalled`; `stalled` again after
/// `[queue] stall_repeat_minutes`, or once the step made progress and stalled again. Of several
/// callers at the same moment only one gets true.
pub(crate) fn claim(
    conn: &Connection,
    delay: &StepDelay,
    config: &QueueConfig,
    now: DateTime<Utc>,
) -> Result<bool> {
    let text = |t: DateTime<Utc>| t.to_rfc3339_opts(SecondsFormat::Millis, true);
    let step = delay.step_id.as_str();
    // Each claim looks first: a watcher polls, and the write would take the database's write lock
    // every time. The upsert tests again, so that only one caller wins.
    let changed = match delay.level {
        DelayLevel::Slow => {
            let known = conn
                .query_row(
                    "SELECT 1 FROM step_delay_reports \
                     WHERE step_id = :step AND slow_reported_at IS NOT NULL",
                    named_params! { ":step": step },
                    |_| Ok(()),
                )
                .optional()?;
            if known.is_some() {
                return Ok(false);
            }
            conn.execute(
                "INSERT INTO step_delay_reports (step_id, slow_reported_at) VALUES (:step, :now) \
                 ON CONFLICT (step_id) DO UPDATE SET slow_reported_at = excluded.slow_reported_at \
                 WHERE slow_reported_at IS NULL",
                named_params! { ":step": step, ":now": text(now) },
            )?
        }
        DelayLevel::Stalled => {
            let change = text(delay.last_change.map_or(now, |c| c.at));
            let repeat = Duration::minutes(i64::from(config.stall_repeat_minutes));
            let repeat_before = text(now - repeat);
            let known = conn
                .query_row(
                    &format!(
                        "SELECT 1 FROM step_delay_reports \
                         WHERE step_id = :step AND NOT {STALLED_IS_NEWS}"
                    ),
                    named_params! {
                        ":step": step,
                        ":repeat_before": repeat_before,
                        ":change": change,
                    },
                    |_| Ok(()),
                )
                .optional()?;
            if known.is_some() {
                return Ok(false);
            }
            conn.execute(
                &format!(
                    "INSERT INTO step_delay_reports \
                       (step_id, slow_reported_at, stalled_reported_at, stalled_last_change_at) \
                     VALUES (:step, :now, :now, :change) \
                     ON CONFLICT (step_id) DO UPDATE SET \
                       slow_reported_at = COALESCE(slow_reported_at, excluded.slow_reported_at), \
                       stalled_reported_at = excluded.stalled_reported_at, \
                       stalled_last_change_at = excluded.stalled_last_change_at \
                     WHERE {STALLED_IS_NEWS}"
                ),
                named_params! {
                    ":step": step,
                    ":now": text(now),
                    ":repeat_before": repeat_before,
                    ":change": change,
                },
            )?
        }
    };
    Ok(changed > 0)
}

#[cfg(test)]
mod tests {
    use rusqlite::params;

    use super::*;
    use crate::test_helpers::{create_test_conn_fk_off, insert_test_repo, open_test_db_file};

    /// The agent run of the step under test. Its log path needs a ULID.
    const AGENT: &str = "01KTEST000000000000000AG01";

    struct Fixture {
        conn: Connection,
        config: QueueConfig,
        now: DateTime<Utc>,
    }

    impl Fixture {
        /// Repos `alpha` (r1) and `beta` (r2), and run `live` of `ticket-to-pr` in `alpha`.
        fn new() -> Self {
            Self::on(create_test_conn_fk_off())
        }

        fn on(conn: Connection) -> Self {
            insert_test_repo(&conn, "r1", "alpha", "/tmp/step-delay-alpha");
            insert_test_repo(&conn, "r2", "beta", "/tmp/step-delay-beta");
            let f = Fixture {
                conn,
                config: QueueConfig::default(),
                // In whole milliseconds, as the events' times are compared.
                now: crate::test_helpers::t0(),
            };
            f.run("live", "ticket-to-pr", Some("r1"), "running", 0.0);
            f
        }

        /// `minutes` before now, as stored.
        fn ago(&self, minutes: f64) -> String {
            (self.now - Duration::milliseconds(min(minutes))).to_rfc3339()
        }

        fn exec(&self, sql: &str, params: impl rusqlite::Params) {
            self.conn.execute(sql, params).unwrap();
        }

        fn run(&self, id: &str, workflow: &str, repo: Option<&str>, status: &str, days_ago: f64) {
            self.exec(
                "INSERT INTO workflow_runs (id, workflow_name, parent_run_id, status, dry_run, \
                 trigger, started_at, iteration, repo_id, generation) \
                 VALUES (?1, ?2, 'agent', ?3, 0, 'manual', ?4, 0, ?5, 1)",
                params![id, workflow, status, self.ago(days_ago * 1440.0), repo],
            );
        }

        /// A step of `run` that started `from` minutes ago and ended `to` minutes ago.
        #[allow(clippy::too_many_arguments)]
        fn step(
            &self,
            id: &str,
            run: &str,
            name: &str,
            role: &str,
            status: &str,
            from: f64,
            to: Option<f64>,
        ) {
            self.exec(
                "INSERT INTO workflow_run_steps (id, workflow_run_id, step_name, role, position, \
                 status, started_at, ended_at) VALUES (?1, ?2, ?3, ?4, 0, ?5, ?6, ?7)",
                params![
                    id,
                    run,
                    name,
                    role,
                    status,
                    self.ago(from),
                    to.map(|t| self.ago(t))
                ],
            );
        }

        /// `n` completed runs of `workflow` in `repo`, the first a day ago and each a minute
        /// older than the one before, whose script step `step` took `minutes(i)` for i in 1..=n.
        fn history(
            &self,
            workflow: &str,
            repo: &str,
            step: &str,
            n: usize,
            minutes: impl Fn(usize) -> f64,
        ) {
            for i in 1..=n {
                let id = format!("{workflow}-{repo}-{step}-{i}");
                self.sample(
                    &id,
                    workflow,
                    repo,
                    step,
                    1.0 + i as f64 / 1440.0,
                    minutes(i),
                );
            }
        }

        fn sample(&self, id: &str, workflow: &str, repo: &str, step: &str, days: f64, took: f64) {
            self.run(id, workflow, Some(repo), "completed", days);
            let from = days * 1440.0;
            let step_id = format!("{id}-step");
            let to = Some(from - took);
            self.step(&step_id, id, step, "script", "completed", from, to);
        }

        /// Script step `s` of the live run, started `minutes` ago.
        fn script(&self, name: &str, minutes: f64) {
            self.step("s", "live", name, "script", "running", minutes, None);
        }

        /// Script step `s` last printed `minutes` ago, and `reported` progress or didn't.
        fn output(&self, minutes: f64, reported: bool) {
            let progress = reported.then_some(r#"{"doing":"UI tests","done":43,"total":74}"#);
            self.exec(
                "UPDATE workflow_run_steps SET last_output_at = ?1, progress = ?2 WHERE id = 's'",
                params![self.ago(minutes), progress],
            );
        }

        /// Script step `s`'s progress last changed `minutes` ago.
        fn progress_at(&self, minutes: f64) {
            self.exec(
                "UPDATE workflow_run_steps SET progress_at = ?1 WHERE id = 's'",
                [self.ago(minutes)],
            );
        }

        /// Script step `s` says it waits: a `person`, or `quiet` until `until` minutes from now
        /// (`None` without an `until`). The wait started 30 minutes ago.
        fn script_wait(&self, kind: &str, until: Option<f64>) {
            let mut wait = serde_json::json!({
                "kind": kind,
                "message": "Allow access in the dialog on this Mac",
                "since_at": self.ago(30.0),
            });
            if kind == "quiet" {
                wait["until"] = until.map(|m| self.ago(-m)).into();
            }
            self.exec(
                "UPDATE workflow_run_steps SET script_wait = ?1 WHERE id = 's'",
                [wait.to_string()],
            );
        }

        /// Agent step `s` of the live run, started `minutes` ago, with [`AGENT`] at work.
        fn agent(&self, minutes: f64) {
            self.step("s", "live", "implement", "actor", "running", minutes, None);
            self.exec(
                "UPDATE workflow_run_steps SET child_run_id = ?1 WHERE id = 's'",
                [AGENT],
            );
            self.exec(
                "INSERT INTO agent_runs (id, prompt, status, started_at) \
                 VALUES (?1, 'p', 'running', ?2)",
                params![AGENT, self.ago(minutes)],
            );
        }

        fn event(&self, minutes: f64) {
            self.exec(
                "INSERT INTO agent_run_events (id, run_id, kind, summary, started_at) \
                 VALUES (?1, ?2, 'tool', 'x', ?3)",
                params![crate::new_id(), AGENT, self.ago(minutes)],
            );
        }

        /// A wait of `kind`: one of runkon's, or `usage_limit`.
        fn wait(&self, run: &str, kind: &str, from: f64, to: Option<f64>) {
            let (id, from, to) = (crate::new_id(), self.ago(from), to.map(|t| self.ago(t)));
            if kind == "usage_limit" {
                self.exec(
                    "INSERT INTO conductor_usage_waits (id, run_id, started_at, ended_at) \
                     VALUES (?1, ?2, ?3, ?4)",
                    params![id, run, from, to],
                );
            } else {
                self.exec(
                    "INSERT INTO workflow_run_waits \
                     (id, run_id, kind, detail, started_at, ended_at) \
                     VALUES (?1, ?2, ?3, 'agent', ?4, ?5)",
                    params![id, run, kind, from, to],
                );
            }
        }

        fn question(&self, status: &str, from: f64, to: Option<f64>) {
            self.exec(
                "INSERT INTO feedback_requests (id, run_id, prompt, status, created_at, \
                 responded_at) VALUES (?1, ?2, 'q', ?3, ?4, ?5)",
                params![
                    crate::new_id(),
                    AGENT,
                    status,
                    self.ago(from),
                    to.map(|t| self.ago(t))
                ],
            );
        }

        fn delays_when(&self, now: DateTime<Utc>, awake: Option<StdDuration>) -> Vec<StepDelay> {
            StepDelays::new(&self.config, &mut StepLimits::default())
                .of_run(&self.conn, "live", now, awake)
                .unwrap()
        }

        fn delays(&self) -> Vec<StepDelay> {
            self.delays_when(self.now, None)
        }

        fn delay(&self) -> StepDelay {
            let mut delays = self.delays();
            assert_eq!(delays.len(), 1, "{delays:?}");
            delays.remove(0)
        }

        /// The limit of script step `name` of the live run.
        fn limit(&self, name: &str) -> StepLimit {
            let step = RunningStep {
                id: "x".into(),
                run_id: "live".into(),
                workflow: "ticket-to-pr".into(),
                repo: Some(("r1".into(), "alpha".into())),
                name: name.into(),
                role: "script".into(),
                started_at: String::new(),
                child_run_id: None,
                progress: None,
                last_output_at: None,
                progress_at: None,
                script_wait: None,
            };
            step_limit(&self.conn, &step, &self.config, self.now).unwrap()
        }
    }

    fn min(minutes: f64) -> i64 {
        (minutes * 60_000.0).round() as i64
    }

    #[test]
    fn the_limit_is_the_p95_times_the_margin() {
        let f = Fixture::new();
        f.history("ticket-to-pr", "r1", "verify", 20, |i| i as f64);
        let limit = f.limit("verify");
        assert_eq!(limit.source, LimitSource::Repo);
        assert_eq!((limit.p95_ms, limit.samples), (Some(min(19.0)), 20));
        assert_eq!((limit.limit_ms, limit.floored), (min(38.0), false));

        f.script("verify", 38.0);
        assert!(f.delays().is_empty(), "at its limit");
        f.exec(
            "UPDATE workflow_run_steps SET started_at = ?1 WHERE id = 's'",
            [f.ago(41.0)],
        );
        let delay = f.delay();
        assert_eq!(delay.level, DelayLevel::Slow);
        assert_eq!(
            (delay.run_id.as_str(), delay.step_id.as_str()),
            ("live", "s"),
        );
        assert_eq!(
            delay.describe(),
            "verify 41 min, limit 38 min (p95 19 × 2 from 20 alpha runs)"
        );
    }

    #[test]
    fn a_kept_limit_is_read_again_once_it_is_old() {
        let f = Fixture::new();
        f.history("ticket-to-pr", "r1", "verify", 20, |i| i as f64);
        f.script("verify", 41.0);
        let mut limits = StepLimits::default();
        let mut limit_after = |age: Duration| {
            let delays = StepDelays::new(&f.config, &mut limits)
                .of_run(&f.conn, "live", f.now + age, None)
                .unwrap();
            delays.first().map(|d| d.limit.limit_ms)
        };
        assert_eq!(limit_after(Duration::zero()), Some(min(38.0)));

        for i in 0..20 {
            let id = format!("longer-{i}");
            f.sample(&id, "ticket-to-pr", "r1", "verify", 0.5, 100.0);
        }
        let ttl = Duration::minutes(LIMIT_TTL_MINUTES);
        assert_eq!(
            limit_after(ttl - Duration::seconds(1)),
            Some(min(38.0)),
            "the history isn't read again"
        );
        assert_eq!(limit_after(ttl), None, "the new limit is 200 min");
    }

    #[test]
    fn the_limit_is_never_below_the_floor() {
        let mut f = Fixture::new();
        f.history("ticket-to-pr", "r1", "verify", 50, |_| 0.6);
        f.script("verify", 10.5);
        let delay = f.delay();
        assert!(delay.limit.floored);
        assert_eq!(
            delay.describe(),
            "verify 10.5 min, limit 10 min (the floor; p95 0.6 × 2 from 50 alpha runs)"
        );

        // So is the default.
        f.config.stall_floor_minutes = 60;
        let limit = f.limit("other");
        assert_eq!(limit.limit_ms, min(60.0));
        assert_eq!(
            limit.describe(),
            "60 min (the floor, above the default; 0 runs in all repos, under 20)"
        );
    }

    #[test]
    fn only_recent_runs_count() {
        let f = Fixture::new();
        f.history("ticket-to-pr", "r1", "verify", 60, |i| {
            if i > 50 {
                99.0
            } else {
                8.0
            }
        });
        let limit = f.limit("verify");
        assert_eq!((limit.samples, limit.p95_ms), (50, Some(min(8.0))));

        // 20 runs, one of them too old.
        f.history("ticket-to-pr", "r1", "plan", 19, |_| 8.0);
        f.sample("old", "ticket-to-pr", "r1", "plan", 91.0, 8.0);
        assert_eq!(f.limit("plan").samples, 19);
        f.sample("newer", "ticket-to-pr", "r1", "plan", 89.0, 8.0);
        assert_eq!(f.limit("plan").samples, 20);
    }

    #[test]
    fn the_same_step_of_another_workflow_does_not_count() {
        let f = Fixture::new();
        f.history("ticket-to-pr", "r1", "verify", 20, |_| 10.0);
        f.history("iterate-pr", "r1", "verify", 30, |_| 50.0);
        f.history("ticket-to-pr", "r1", "plan", 30, |_| 50.0);
        let limit = f.limit("verify");
        assert_eq!((limit.samples, limit.p95_ms), (20, Some(min(10.0))));
    }

    #[test]
    fn bad_samples_are_left_out() {
        let f = Fixture::new();
        f.history("ticket-to-pr", "r1", "verify", 25, |_| 10.0);
        let run = |i: usize| format!("ticket-to-pr-r1-verify-{i}");
        let set = |i: usize, what: &str| {
            f.exec(
                &format!("UPDATE workflow_runs SET {what} WHERE id = ?1"),
                [run(i)],
            );
        };
        assert_eq!(f.limit("verify").samples, 25);
        set(1, "status = 'failed'");
        set(2, "status = 'stopped'");
        set(3, "dry_run = 1");
        set(4, "usage_limit_resumes = 1");
        f.wait(&run(5), "usage_limit", 1500.0, Some(1490.0));
        assert_eq!(f.limit("verify").samples, 20);

        // Resumed by hand or after its engine died.
        set(6, "generation = 2");
        // One engine start per wait for a place, also a child run's: not a resume.
        set(7, "generation = 3");
        f.wait(&run(7), "pool", 1500.0, Some(1499.0));
        f.run("child", "review-pr", Some("r1"), "completed", 1.0);
        f.exec(
            "UPDATE workflow_runs SET parent_workflow_run_id = ?1 WHERE id = 'child'",
            [run(7)],
        );
        f.wait("child", "pool", 1480.0, Some(1479.0));
        // A failed attempt of a step in a run that completed.
        f.exec(
            "UPDATE workflow_run_steps SET status = 'failed' WHERE workflow_run_id = ?1",
            [run(8)],
        );
        // 20, less the runs 6 and 8.
        let limit = f.limit("verify");
        assert_eq!((limit.source, limit.samples), (LimitSource::Default, 18));
    }

    /// Its two engine starts would pass for a wait for a place, but its gap says otherwise.
    #[test]
    fn a_run_with_a_gap_before_a_resume_is_left_out() {
        let f = Fixture::new();
        f.history("ticket-to-pr", "r1", "verify", 21, |_| 10.0);
        let run = "ticket-to-pr-r1-verify-1";
        f.exec(
            "UPDATE workflow_runs SET generation = 2 WHERE id = ?1",
            [run],
        );
        f.wait(run, "pool", 1500.0, Some(1499.0));
        assert_eq!(f.limit("verify").samples, 21);
        f.wait(run, "stopped", 1480.0, Some(1470.0));
        assert_eq!(f.limit("verify").samples, 20);
    }

    #[test]
    fn with_few_runs_in_the_repo_all_repos_count() {
        let f = Fixture::new();
        f.history("ticket-to-pr", "r1", "verify", 6, |_| 3.0);
        f.history("ticket-to-pr", "r2", "verify", 28, |_| 9.1);
        f.script("verify", 20.0);
        let delay = f.delay();
        assert_eq!(delay.limit.source, LimitSource::AllRepos);
        assert_eq!(
            delay.describe(),
            "verify 20 min, limit 18.2 min (p95 9.1 × 2 from 34 runs in all repos; alpha has 6, \
             under 20)"
        );
    }

    #[test]
    fn with_few_runs_anywhere_the_default_applies() {
        let f = Fixture::new();
        assert_eq!(
            f.limit("verify").describe(),
            "45 min (the default; 0 runs in all repos, under 20)"
        );
        f.history("ticket-to-pr", "r1", "verify", 1, |_| 3.0);
        assert_eq!(
            f.limit("verify").describe(),
            "45 min (the default; 1 run in all repos, under 20)"
        );
        f.history("ticket-to-pr", "r2", "verify", 2, |_| 3.0);
        f.script("verify", 46.0);
        let delay = f.delay();
        assert_eq!(
            (delay.limit.source, delay.limit.p95_ms),
            (LimitSource::Default, None),
        );
        assert_eq!(
            delay.describe(),
            "verify 46 min, limit 45 min (the default; 3 runs in all repos, under 20)"
        );
    }

    #[test]
    fn a_run_without_a_repo_is_compared_with_all_repos() {
        let f = Fixture::new();
        f.exec(
            "UPDATE workflow_runs SET repo_id = NULL WHERE id = 'live'",
            [],
        );
        f.history("ticket-to-pr", "r2", "verify", 20, |_| 10.0);
        f.script("verify", 21.0);
        assert_eq!(
            f.delay().describe(),
            "verify 21 min, limit 20 min (p95 10 × 2 from 20 runs in all repos)"
        );
    }

    #[test]
    fn waits_count_neither_in_the_time_so_far_nor_in_the_samples() {
        let f = Fixture::new();
        f.history("ticket-to-pr", "r1", "implement", 20, |_| 100.0);
        for i in 1..=20 {
            // 90 of the 100 minutes, in two waits that overlap.
            let run = format!("ticket-to-pr-r1-implement-{i}");
            let from = 1440.0 + i as f64;
            f.wait(&run, "pool", from - 5.0, Some(from - 60.0));
            f.wait(&run, "pool", from - 50.0, Some(from - 95.0));
        }
        assert_eq!(f.limit("implement").p95_ms, Some(min(10.0)));

        // 60 minutes, of which the run above waited 20 for a usage limit, a person took 15 to
        // answer and 10 went by before a dismissed question.
        f.run("root", "outer", Some("r1"), "running", 0.0);
        f.exec(
            "UPDATE workflow_runs SET parent_workflow_run_id = 'root' WHERE id = 'live'",
            [],
        );
        f.agent(60.0);
        f.event(1.0);
        f.wait("root", "usage_limit", 55.0, Some(35.0));
        // A place the run above waited for is its own matter.
        f.wait("root", "pool", 60.0, Some(1.0));
        f.question("responded", 30.0, Some(15.0));
        assert_eq!(f.delay().elapsed_ms, min(25.0));
        f.question("dismissed", 12.0, Some(2.0));
        assert!(f.delays().is_empty(), "15 minutes of work are in its limit");
    }

    #[test]
    fn a_wait_for_an_outside_source_counts_neither_in_the_time_so_far_nor_in_the_samples() {
        let f = Fixture::new();
        f.history("ticket-to-pr", "r1", "verify", 20, |_| 100.0);
        for i in 1..=20 {
            let from = 1440.0 + i as f64;
            let run = format!("ticket-to-pr-r1-verify-{i}");
            f.wait(&run, "external", from - 5.0, Some(from - 95.0));
        }
        assert_eq!(f.limit("verify").p95_ms, Some(min(10.0)));

        // 21 of its 60 minutes were work, a minute over the limit.
        f.script("verify", 60.0);
        f.wait("live", "external", 50.0, Some(11.0));
        assert_eq!(f.delay().elapsed_ms, min(21.0));
        // It waits again, since 5 minutes ago.
        f.wait("live", "external", 5.0, None);
        assert!(f.delays().is_empty(), "16 minutes of work are in its limit");
    }

    #[test]
    fn a_step_that_waits_for_a_person_is_not_reported() {
        let f = Fixture::new();
        f.agent(300.0);
        assert_eq!(f.delays().len(), 1);
        f.question("pending", 100.0, None);
        f.exec("UPDATE agent_runs SET status = 'waiting_for_feedback'", []);
        assert!(f.delays().is_empty());

        // Nor is one whose run stopped for a place or a gate.
        f.exec("DELETE FROM feedback_requests", []);
        f.exec("UPDATE agent_runs SET status = 'running'", []);
        assert_eq!(f.delays().len(), 1);
        f.exec(
            "UPDATE workflow_runs SET status = 'waiting' WHERE id = 'live'",
            [],
        );
        assert!(f.delays().is_empty());
    }

    #[test]
    fn an_agent_without_progress_is_stalled() {
        let f = Fixture::new();
        f.agent(60.0);
        f.event(14.0);
        let delay = f.delay();
        assert_eq!(delay.level, DelayLevel::Stalled);
        assert_eq!(delay.last_change.unwrap().age_ms, min(14.0));
        assert_eq!(
            delay.describe(),
            "implement 60 min, limit 45 min (the default; 0 runs in all repos, under 20), no \
             change for 14 min"
        );

        // The end of an event is progress too.
        f.exec("UPDATE agent_run_events SET ended_at = ?1", [f.ago(3.0)]);
        let delay = f.delay();
        assert_eq!(delay.level, DelayLevel::Slow);
        assert_eq!(delay.last_change.unwrap().age_ms, min(3.0));
        assert!(!delay.describe().contains("no change"));
    }

    #[test]
    fn an_agent_that_just_got_its_answer_is_not_stalled() {
        let f = Fixture::new();
        f.agent(200.0);
        f.event(150.0);
        f.question("responded", 149.0, Some(5.0));
        let delay = f.delay();
        assert_eq!(delay.level, DelayLevel::Slow);
        assert_eq!(delay.last_change.unwrap().age_ms, min(5.0));
    }

    #[test]
    fn an_agent_whose_log_grows_is_never_stalled() {
        let f = Fixture::new();
        f.agent(300.0);
        assert_eq!(f.delay().level, DelayLevel::Stalled);
        let log = crate::config::agent_log_path(AGENT).unwrap();
        std::fs::create_dir_all(log.parent().unwrap()).unwrap();
        std::fs::write(&log, "a line").unwrap();
        let level = f.delay().level;
        std::fs::remove_file(&log).unwrap();
        assert_eq!(level, DelayLevel::Slow);
    }

    #[test]
    fn a_script_is_never_stalled() {
        let f = Fixture::new();
        f.script("verify", 3000.0);
        let delay = f.delay();
        assert_eq!((delay.level, delay.last_change), (DelayLevel::Slow, None));
    }

    #[test]
    fn a_script_that_reported_progress_and_went_silent_is_stalled() {
        let f = Fixture::new();
        f.script("verify", 60.0);
        f.output(14.0, true);
        f.progress_at(14.0);
        let delay = f.delay();
        assert_eq!(delay.level, DelayLevel::Stalled);
        let change = delay.last_change.unwrap();
        assert_eq!(
            (change.kind, change.age_ms),
            (ChangeKind::Progress, min(14.0))
        );
        assert_eq!(
            delay.describe(),
            "verify 60 min, limit 45 min (the default; 0 runs in all repos, under 20), no \
             progress for 14 min"
        );
        // Not when the machine slept since.
        let awake = Some(StdDuration::from_secs(120));
        assert_eq!(f.delays_when(f.now, awake)[0].level, DelayLevel::Slow);
    }

    #[test]
    fn a_script_whose_progress_moved_recently_is_only_slow() {
        let f = Fixture::new();
        f.script("verify", 60.0);
        f.output(3.0, true);
        f.progress_at(3.0);
        let delay = f.delay();
        assert_eq!(delay.level, DelayLevel::Slow);
        assert_eq!(delay.last_change.unwrap().age_ms, min(3.0));
        assert!(!delay.describe().contains("no progress"));
    }

    #[test]
    fn a_script_that_prints_still_running_while_its_progress_stands_still_is_stalled() {
        let f = Fixture::new();
        f.script("verify", 60.0);
        // It printed "still running" a minute ago; its progress last moved 20 minutes ago.
        f.output(1.0, true);
        f.progress_at(20.0);
        let delay = f.delay();
        assert_eq!(delay.level, DelayLevel::Stalled);
        let change = delay.last_change.unwrap();
        assert_eq!(
            (change.kind, change.age_ms),
            (ChangeKind::Progress, min(20.0))
        );
        assert!(
            delay.describe().ends_with(", no progress for 20 min"),
            "{}",
            delay.describe()
        );
    }

    #[test]
    fn a_row_without_progress_at_falls_back_to_the_last_output() {
        let f = Fixture::new();
        f.script("verify", 60.0);
        f.output(2.0, true);
        let delay = f.delay();
        assert_eq!(delay.level, DelayLevel::Slow);
        assert_eq!(delay.last_change.unwrap().age_ms, min(2.0));
    }

    #[test]
    fn a_script_that_waits_for_a_person_is_neither_slow_nor_stalled() {
        let f = Fixture::new();
        f.script("verify", 3000.0);
        f.output(50.0, true);
        f.progress_at(50.0);
        f.script_wait("person", None);
        assert!(f.delays().is_empty(), "{:?}", f.delays());
        // Once it clears the wait, it is judged by its progress again.
        f.exec(
            "UPDATE workflow_run_steps SET script_wait = NULL WHERE id = 's'",
            [],
        );
        assert_eq!(f.delay().level, DelayLevel::Stalled);
    }

    #[test]
    fn a_script_that_waits_quietly_before_its_until_is_only_slow() {
        let f = Fixture::new();
        f.script("verify", 60.0);
        f.output(50.0, true);
        f.progress_at(50.0);
        f.script_wait("quiet", Some(10.0));
        let delay = f.delay();
        assert_eq!((delay.level, delay.last_change), (DelayLevel::Slow, None));
    }

    #[test]
    fn a_script_that_waits_quietly_without_an_until_is_only_slow() {
        let f = Fixture::new();
        f.script("verify", 600.0);
        f.output(500.0, true);
        f.progress_at(500.0);
        f.script_wait("quiet", None);
        let delay = f.delay();
        assert_eq!((delay.level, delay.last_change), (DelayLevel::Slow, None));
    }

    #[test]
    fn a_quiet_wait_past_its_until_counts_the_progress_from_the_until() {
        let f = Fixture::new();
        f.script("verify", 60.0);
        f.output(50.0, true);
        f.progress_at(50.0);
        // Just past its until: the old progress counts from the until, so it is only slow.
        f.script_wait("quiet", Some(-5.0));
        let delay = f.delay();
        assert_eq!(delay.level, DelayLevel::Slow);
        let change = delay.last_change.unwrap();
        assert_eq!(
            (change.kind, change.age_ms),
            (ChangeKind::Progress, min(5.0))
        );
        // The floor past its until, it is stalled.
        f.script_wait("quiet", Some(-10.0));
        let delay = f.delay();
        assert_eq!(delay.level, DelayLevel::Stalled);
        assert!(delay.describe().ends_with(", no progress for 10 min"));
    }

    #[test]
    fn a_quiet_wait_past_its_until_without_progress_is_only_slow() {
        let f = Fixture::new();
        f.script("verify", 60.0);
        f.script_wait("quiet", Some(-30.0));
        let delay = f.delay();
        assert_eq!((delay.level, delay.last_change), (DelayLevel::Slow, None));
    }

    #[test]
    fn a_silent_script_that_never_reported_progress_is_only_slow() {
        let f = Fixture::new();
        f.script("verify", 60.0);
        f.output(50.0, false);
        let delay = f.delay();
        assert_eq!((delay.level, delay.last_change), (DelayLevel::Slow, None));
    }

    #[test]
    fn a_silent_script_within_its_limit_is_no_delay() {
        let f = Fixture::new();
        f.script("verify", 44.0);
        f.output(40.0, true);
        assert!(f.delays().is_empty());
    }

    #[test]
    fn a_scripts_silence_counts_from_the_end_of_its_last_wait() {
        let f = Fixture::new();
        f.script("verify", 200.0);
        f.output(120.0, true);
        f.wait("live", "pool", 119.0, Some(5.0));
        let delay = f.delay();
        assert_eq!(delay.level, DelayLevel::Slow);
        assert_eq!(delay.last_change.unwrap().age_ms, min(5.0));
    }

    #[test]
    fn time_asleep_is_not_a_stall() {
        let f = Fixture::new();
        f.agent(600.0);
        let awake = |minutes: u64| Some(StdDuration::from_secs(minutes * 60));
        let delay = f.delays_when(f.now, awake(2)).remove(0);
        assert_eq!(delay.level, DelayLevel::Slow);
        assert_eq!(delay.last_change.unwrap().age_ms, min(2.0));
        assert_eq!(
            f.delays_when(f.now, awake(11))[0].level,
            DelayLevel::Stalled
        );
    }

    #[test]
    fn a_hang_in_a_child_run_is_one_delay() {
        let f = Fixture::new();
        f.run("child", "review-pr", Some("r1"), "running", 0.0);
        f.exec(
            "UPDATE workflow_runs SET parent_workflow_run_id = 'live' WHERE id = 'child'",
            [],
        );
        f.step("call", "live", "review", "workflow", "running", 100.0, None);
        f.step("each", "live", "each", "foreach", "running", 100.0, None);
        f.step("gate", "live", "checks", "gate", "running", 100.0, None);
        f.step(
            "inner",
            "child",
            "review-tests",
            "reviewer",
            "running",
            90.0,
            None,
        );
        let delay = f.delay();
        assert_eq!(delay.step_name, "review-tests");
        assert_eq!(
            (delay.run_id.as_str(), delay.workflow.as_str()),
            ("child", "review-pr"),
        );
    }

    #[test]
    fn the_worst_step_comes_first() {
        let f = Fixture::new();
        f.step("a", "live", "slow", "script", "running", 60.0, None);
        f.step("b", "live", "slower", "script", "running", 600.0, None);
        f.step("c", "live", "hung", "actor", "running", 50.0, None);
        let delays = f.delays();
        let names: Vec<&str> = delays.iter().map(|d| d.step_name.as_str()).collect();
        assert_eq!(names, ["hung", "slower", "slow"]);
    }

    #[test]
    fn slow_is_claimed_once() {
        let f = Fixture::new();
        f.script("verify", 60.0);
        let delay = f.delay();
        let day = Duration::days(1);
        assert!(claim(&f.conn, &delay, &f.config, f.now).unwrap());
        assert!(!claim(&f.conn, &delay, &f.config, f.now).unwrap());
        assert!(!claim(&f.conn, &delay, &f.config, f.now + day).unwrap());
    }

    #[test]
    fn stalled_is_claimed_again_after_a_while_or_after_progress() {
        let f = Fixture::new();
        f.agent(60.0);
        let stalled = f.delay();
        assert_eq!(stalled.level, DelayLevel::Stalled);
        let claim_at = |delay: &StepDelay, minutes: i64| {
            let at = f.now + Duration::minutes(minutes);
            claim(&f.conn, delay, &f.config, at).unwrap()
        };
        // First as slow, then as stalled: the news is worse.
        let slow = StepDelay {
            level: DelayLevel::Slow,
            ..stalled.clone()
        };
        assert!(claim_at(&slow, 0));
        assert!(claim_at(&stalled, 0));
        assert!(!claim_at(&stalled, 29));
        assert!(claim_at(&stalled, 30));
        assert!(!claim_at(&stalled, 59));

        // It went on after the report, and stopped again.
        let again = StepDelay {
            last_change: Some(LastChange {
                kind: ChangeKind::Agent,
                at: f.now + Duration::minutes(31),
                age_ms: min(10.0),
            }),
            ..stalled
        };
        assert!(claim_at(&again, 41));
        assert!(!claim_at(&again, 42));
    }

    #[test]
    fn a_step_reported_as_stalled_is_not_slow_news_later() {
        let f = Fixture::new();
        f.agent(60.0);
        let stalled = f.delay();
        assert!(claim(&f.conn, &stalled, &f.config, f.now).unwrap());
        f.event(0.0);
        let slow = f.delay();
        assert_eq!(slow.level, DelayLevel::Slow);
        assert!(!claim(&f.conn, &slow, &f.config, f.now).unwrap());
    }

    #[test]
    fn a_second_watcher_does_not_repeat_a_report() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("conductor.db");
        let conn = open_test_db_file(&path);
        conn.execute_batch("PRAGMA foreign_keys = OFF;").unwrap();
        let f = Fixture::on(conn);
        f.step("s", "live", "implement", "actor", "running", 60.0, None);
        let other = crate::db::open_database(&path).unwrap();
        let delay = f.delay();
        assert!(claim(&f.conn, &delay, &f.config, f.now).unwrap());
        assert!(!claim(&other, &delay, &f.config, f.now).unwrap());

        // The record goes with the step.
        f.conn.execute_batch("PRAGMA foreign_keys = ON;").unwrap();
        f.exec("DELETE FROM workflow_run_steps WHERE id = 's'", []);
        let left: i64 = other
            .query_row("SELECT COUNT(*) FROM step_delay_reports", [], |r| r.get(0))
            .unwrap();
        assert_eq!(left, 0);
    }

    /// The running steps and the delays of many runs, read at once for the queue (#4666), are
    /// those of each run on its own: a run in two trees, as a child of one root and a root
    /// itself, is in both, and no roots read nothing.
    #[test]
    fn the_steps_and_delays_of_many_runs_are_those_of_each_run() {
        let f = Fixture::new();
        f.run("child", "implement-wf", Some("r1"), "running", 0.0);
        f.exec(
            "UPDATE workflow_runs SET parent_workflow_run_id = 'live' WHERE id = 'child'",
            [],
        );
        f.run("other", "ticket-to-pr", Some("r2"), "running", 0.0);
        f.step("s1", "live", "implement", "actor", "running", 60.0, None);
        f.step("s2", "child", "review", "reviewer", "running", 120.0, None);
        f.step("s3", "other", "build", "script", "running", 5.0, None);
        f.wait("child", "pool", 100.0, Some(90.0));
        f.wait("live", "usage_limit", 110.0, Some(105.0));

        let roots = ["live", "child", "other", "none"];
        let trees = running_steps_in_trees(&f.conn, &roots).unwrap();
        let ids = |root: &str| -> Vec<String> {
            trees[root].iter().map(|step| step.id.clone()).collect()
        };
        assert_eq!(ids("live"), ["s1", "s2"]);
        assert_eq!(ids("child"), ["s2"]);
        assert_eq!(ids("other"), ["s3"]);
        assert!(!trees.contains_key("none"));

        let limits = &mut StepLimits::default();
        let many = StepDelays::new(&f.config, limits)
            .of_runs(&f.conn, &trees, f.now, None)
            .unwrap();
        for root in roots {
            let one = StepDelays::new(&f.config, &mut StepLimits::default())
                .of_run(&f.conn, root, f.now, None)
                .unwrap();
            assert_eq!(many.get(root).cloned().unwrap_or_default(), one, "{root}");
        }
        // Past the default limit, in both trees: the shared child's step less its pool wait and
        // the usage limit of the run above it.
        assert_eq!(many["live"].len(), 2);
        assert_eq!(many["child"][0].elapsed_ms, min(105.0));
        assert!(!many.contains_key("other"));

        let sink = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        let none = crate::db::with_statement_sink(&sink, || {
            let steps = running_steps_in_trees(&f.conn, &[]).unwrap();
            let limits = &mut StepLimits::default();
            let delays = StepDelays::new(&f.config, limits).of_runs(&f.conn, &steps, f.now, None);
            (steps, delays.unwrap())
        });
        assert!(none.0.is_empty() && none.1.is_empty());
        assert_eq!(sink.load(std::sync::atomic::Ordering::Relaxed), 0);
    }
}
