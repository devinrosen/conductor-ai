//! Usage admission check (#3491): does a run fit in the Claude usage windows?
//!
//! `projected = current estimate (#3490) + k × run size`, where the run size is
//! the median agent cost of the workflow's recent completed top-level runs. One
//! function, [`decide`], makes the decision; every way of starting a run and
//! `conductor usage check` call it, so they can't disagree.

use std::collections::HashSet;

use chrono::{DateTime, Duration, Utc};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use super::{
    current_usage, latest_reading, parse_time, ProbeMode, UsageEstimate, UsageProber,
    WindowEstimate,
};
use crate::config::{Config, UsageConfig};
use crate::error::{ConductorError, Result};

/// Fewer completed runs than this and the next fallback is used for the run size.
pub const MIN_SIZE_SAMPLES: usize = 3;

/// What is being admitted.
#[derive(Debug, Clone)]
pub struct AdmissionRequest<'a> {
    pub workflow_name: &'a str,
    pub repo_id: Option<&'a str>,
    /// The workflow (or one it calls) has an agent step. A workflow without one
    /// uses no Claude usage and is always admitted.
    pub has_agent_steps: bool,
    /// Start even if the check refuses; recorded as `forced`.
    pub force: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum AdmissionReason {
    /// The projection is within the thresholds.
    Fits,
    /// The 5-hour projection is over the threshold but the window resets before
    /// the run would end.
    ResetsBeforeEnd,
    /// `[usage] enabled = false`.
    Disabled,
    NoAgentSteps,
    /// Neither window has a reading and the probe gave none: admitted rather than
    /// blocking all work.
    UnknownUsage,
    /// The 7-day estimate is within its threshold and there is no 5-hour figure to
    /// project against.
    NoFiveHourReading,
    FiveHourOver,
    SevenDayOver,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum RunSizeSource {
    /// Median of the workflow's runs in this repo.
    Repo,
    /// Median of the workflow's runs in every repo.
    AllRepos,
    /// `[usage] default_run_cost_usd` / `default_run_minutes`.
    Default,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct RunSize {
    pub cost_usd: f64,
    pub duration_secs: i64,
    pub samples: usize,
    pub source: RunSizeSource,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct WindowCheck {
    pub estimated_pct: f64,
    /// Points per dollar.
    pub k: f64,
    pub projected_points: f64,
    pub projected_pct: f64,
    pub threshold_pct: f64,
    /// RFC 3339.
    pub resets_at: Option<String>,
    /// `resets_at` in local time, as shown to the user.
    pub resets_at_local: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct AdmissionDecision {
    pub admitted: bool,
    /// Admitted only because of `force`: the check would have refused.
    pub forced: bool,
    pub reason: AdmissionReason,
    pub workflow: String,
    pub repo_id: Option<String>,
    pub size: RunSize,
    pub five_hour: Option<WindowCheck>,
    pub seven_day: Option<WindowCheck>,
    pub checked_at: String,
    pub probed: bool,
    pub probe_error: Option<String>,
    /// The human sentence; the text of the refusal error.
    pub message: String,
}

/// Cost and duration of one completed run's whole tree: the agent runs of every
/// workflow run in it. Agents are matched by the `parent_run_id` the workflow
/// runs create them under, and the workflow's own parent agent row (which
/// carries the total) is left out by [`super::counted_agent_run`], the rule
/// `rate::load_run_costs` uses too, so nothing is counted twice. Same source
/// as `run_stats`.
fn tree_cost(conn: &Connection, root_id: &str) -> Result<f64> {
    Ok(conn.query_row(
        &format!(
            "WITH RECURSIVE tree(id, parent_run_id) AS ( \
             SELECT id, parent_run_id FROM workflow_runs WHERE id = ?1 \
             UNION ALL \
             SELECT w.id, w.parent_run_id FROM workflow_runs w \
             JOIN tree t ON w.parent_workflow_run_id = t.id) \
         SELECT COALESCE(SUM(a.cost_usd), 0.0) FROM agent_runs a \
         WHERE a.parent_run_id IN (SELECT parent_run_id FROM tree) \
         AND {}",
            super::counted_agent_run("a")
        ),
        params![root_id],
        |r| r.get::<_, f64>(0),
    )?)
}

/// `(cost_usd, duration_secs)` of the last `limit` completed top-level runs of
/// `workflow_name` (in `repo_id` when given), newest first. Runs with no
/// recorded cost (from before costs were recorded) are left out.
fn sample_runs(
    conn: &Connection,
    workflow_name: &str,
    repo_id: Option<&str>,
    limit: usize,
) -> Result<Vec<(f64, i64)>> {
    let mut stmt = conn.prepare(
        "SELECT w.id, w.started_at, w.ended_at FROM workflow_runs w \
         WHERE w.workflow_name = ?1 AND w.parent_workflow_run_id IS NULL \
           AND w.status = 'completed' AND w.dry_run = 0 AND w.ended_at IS NOT NULL \
           AND (?2 IS NULL OR COALESCE(w.repo_id, \
                (SELECT wt.repo_id FROM worktrees wt WHERE wt.id = w.worktree_id)) = ?2) \
         ORDER BY w.started_at DESC LIMIT 200",
    )?;
    let rows = stmt
        .query_map(params![workflow_name, repo_id], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut out = Vec::new();
    for (id, started, ended) in rows {
        if out.len() >= limit {
            break;
        }
        let cost = tree_cost(conn, &id)?;
        if cost <= 0.0 {
            continue;
        }
        let secs = match (parse_time(&started), parse_time(&ended)) {
            (Some(s), Some(e)) => (e - s).num_seconds().max(0),
            _ => 0,
        };
        out.push((cost, secs));
    }
    Ok(out)
}

fn size_from(samples: &[(f64, i64)], source: RunSizeSource) -> RunSize {
    let mut durations: Vec<i64> = samples.iter().map(|s| s.1).collect();
    durations.sort_unstable();
    RunSize {
        cost_usd: super::middle_value(samples.iter().map(|s| s.0).collect()).unwrap_or(0.0),
        duration_secs: runkon_stats::median(&durations).unwrap_or(0),
        samples: samples.len(),
        source,
    }
}

/// The expected size of a run of `workflow_name`: the median of its last
/// `[usage] size_runs` completed top-level runs in this repo, else in all repos
/// (each needing at least [`MIN_SIZE_SAMPLES`]), else the configured default.
pub fn run_size(
    conn: &Connection,
    cfg: &UsageConfig,
    workflow_name: &str,
    repo_id: Option<&str>,
) -> Result<RunSize> {
    let limit = cfg.size_runs.max(1);
    if repo_id.is_some() {
        let s = sample_runs(conn, workflow_name, repo_id, limit)?;
        if s.len() >= MIN_SIZE_SAMPLES {
            return Ok(size_from(&s, RunSizeSource::Repo));
        }
    }
    let s = sample_runs(conn, workflow_name, None, limit)?;
    if s.len() >= MIN_SIZE_SAMPLES {
        return Ok(size_from(&s, RunSizeSource::AllRepos));
    }
    Ok(RunSize {
        cost_usd: cfg.default_run_cost_usd,
        duration_secs: cfg.default_run_minutes as i64 * 60,
        samples: 0,
        source: RunSizeSource::Default,
    })
}

pub(crate) fn local_time(d: &DateTime<Utc>) -> String {
    d.with_timezone(&chrono::Local)
        .format("%Y-%m-%d %H:%M local")
        .to_string()
}

fn window_check(
    w: &WindowEstimate,
    est: f64,
    cost_usd: f64,
    threshold: f64,
    resets_at: Option<&str>,
) -> WindowCheck {
    let points = ((w.k * cost_usd) * 10.0).round() / 10.0;
    let parsed = resets_at.and_then(parse_time);
    WindowCheck {
        estimated_pct: est,
        k: w.k,
        projected_points: points,
        projected_pct: ((est + w.k * cost_usd) * 10.0).round() / 10.0,
        threshold_pct: threshold,
        resets_at: parsed.map(|d| d.to_rfc3339()),
        resets_at_local: parsed.as_ref().map(local_time),
    }
}

fn size_phrase(size: &RunSize) -> String {
    match size.source {
        RunSizeSource::Repo => format!("median of {} runs in this repo", size.samples),
        RunSizeSource::AllRepos => format!("median of {} runs across repos", size.samples),
        RunSizeSource::Default => "the configured default; no run history".to_string(),
    }
}

fn message(
    reason: AdmissionReason,
    forced: bool,
    workflow: &str,
    size: &RunSize,
    five: Option<&WindowCheck>,
    seven: Option<&WindowCheck>,
) -> String {
    let resets = |w: &WindowCheck| {
        w.resets_at_local
            .as_deref()
            .map(|l| format!("The window resets {l}."))
            .unwrap_or_else(|| "The reset time is unknown.".to_string())
    };
    let refusal = match (reason, five, seven) {
        (AdmissionReason::FiveHourOver, Some(w), _) => Some(format!(
            "5-hour usage is ~{}% now; this run is projected at +{} points (${:.2}, {}, \
             x {:.2} pts/$) = {}%, over the {}% threshold. {}",
            w.estimated_pct,
            w.projected_points,
            size.cost_usd,
            size_phrase(size),
            w.k,
            w.projected_pct,
            w.threshold_pct,
            resets(w)
        )),
        (AdmissionReason::SevenDayOver, _, Some(w)) => Some(format!(
            "7-day usage is ~{}%, over the {}% threshold. {}",
            w.estimated_pct,
            w.threshold_pct,
            resets(w)
        )),
        _ => None,
    };
    match (refusal, forced) {
        (Some(r), false) => format!(
            "Not starting '{workflow}': {r} Re-run with --force (MCP and web API: force: true) \
             to start it anyway."
        ),
        (Some(r), true) => format!("Starting '{workflow}' with --force although {r}"),
        (None, _) => match reason {
            AdmissionReason::Disabled => "usage admission check is disabled".to_string(),
            AdmissionReason::NoAgentSteps => {
                "no agent steps, so the run uses no Claude usage".to_string()
            }
            AdmissionReason::UnknownUsage => {
                "usage is unknown (no reading and the probe gave none); admitted".to_string()
            }
            AdmissionReason::NoFiveHourReading => match seven {
                Some(w) => format!(
                    "there is no 5-hour reading; 7-day usage is ~{}%, within the {}% \
                     threshold; admitted",
                    w.estimated_pct, w.threshold_pct
                ),
                None => "there is no 5-hour reading; admitted".to_string(),
            },
            AdmissionReason::ResetsBeforeEnd => match five {
                Some(w) => format!(
                    "5-hour projection {}% is over {}%, but the window resets {} before \
                     the run would end",
                    w.projected_pct,
                    w.threshold_pct,
                    w.resets_at_local.as_deref().unwrap_or("soon")
                ),
                None => "the window resets before the run would end".to_string(),
            },
            _ => match five {
                Some(w) => format!(
                    "5-hour usage ~{}% + {} points = {}%, within {}%",
                    w.estimated_pct, w.projected_points, w.projected_pct, w.threshold_pct
                ),
                None => "fits".to_string(),
            },
        },
    }
}

fn unchecked(
    req: &AdmissionRequest<'_>,
    reason: AdmissionReason,
    now: DateTime<Utc>,
) -> AdmissionDecision {
    let size = RunSize {
        cost_usd: 0.0,
        duration_secs: 0,
        samples: 0,
        source: RunSizeSource::Default,
    };
    AdmissionDecision {
        admitted: true,
        forced: false,
        reason,
        workflow: req.workflow_name.to_string(),
        repo_id: req.repo_id.map(str::to_string),
        message: message(reason, false, req.workflow_name, &size, None, None),
        size,
        five_hour: None,
        seven_day: None,
        checked_at: now.to_rfc3339(),
        probed: false,
        probe_error: None,
    }
}

/// Decide whether the run fits. Pure of side effects except a probe's recorded
/// reading. See the module docs and the ticket for the rules, applied in order:
/// disabled, no agent steps, 7-day estimate over its threshold (with or without a
/// 5-hour reading), 5-hour projection over its threshold unless the window resets
/// before the run would end. With no 5-hour reading, a 7-day estimate within its
/// threshold admits the run; with neither, usage is unknown (fail open). `force`
/// turns a refusal into `forced`.
pub fn decide(
    conn: &Connection,
    config: &Config,
    req: &AdmissionRequest<'_>,
    now: DateTime<Utc>,
    mode: ProbeMode,
    prober: &dyn UsageProber,
) -> Result<AdmissionDecision> {
    let cfg = &config.usage;
    if !cfg.enabled {
        return Ok(unchecked(req, AdmissionReason::Disabled, now));
    }
    if !req.has_agent_steps {
        return Ok(unchecked(req, AdmissionReason::NoAgentSteps, now));
    }

    let size = run_size(conn, cfg, req.workflow_name, req.repo_id)?;
    let usage: UsageEstimate = current_usage(conn, cfg, now, mode, prober)?;
    // After the (possible) probe, so resets_at comes from the probe's reading.
    let latest = latest_reading(conn)?;

    let check = |w: &Option<WindowEstimate>, resets_at: Option<&str>, max: f64| {
        let w = w.as_ref()?;
        let est = w.estimated_pct?;
        Some(window_check(w, est, size.cost_usd, max, resets_at))
    };
    let five = check(
        &usage.five_hour,
        latest
            .as_ref()
            .and_then(|r| r.five_hour.resets_at.as_deref()),
        cfg.five_hour_max,
    );
    let seven = check(
        &usage.seven_day,
        latest
            .as_ref()
            .and_then(|r| r.seven_day.resets_at.as_deref()),
        cfg.seven_day_max,
    );

    let reason = match (&five, &seven) {
        (_, Some(s)) if s.estimated_pct > cfg.seven_day_max => AdmissionReason::SevenDayOver,
        (Some(f), _) => {
            if f.projected_pct > cfg.five_hour_max {
                let resets = f.resets_at.as_deref().and_then(parse_time);
                let end = now + Duration::seconds(size.duration_secs);
                // A reset already in the past has been folded into the estimate.
                if resets.is_some_and(|r| r > now && r <= end) {
                    AdmissionReason::ResetsBeforeEnd
                } else {
                    AdmissionReason::FiveHourOver
                }
            } else {
                AdmissionReason::Fits
            }
        }
        (None, Some(_)) => AdmissionReason::NoFiveHourReading,
        (None, None) => AdmissionReason::UnknownUsage,
    };

    let would_refuse = matches!(
        reason,
        AdmissionReason::FiveHourOver | AdmissionReason::SevenDayOver
    );
    let forced = would_refuse && req.force;
    let msg = message(
        reason,
        forced,
        req.workflow_name,
        &size,
        five.as_ref(),
        seven.as_ref(),
    );
    Ok(AdmissionDecision {
        admitted: !would_refuse || forced,
        forced,
        reason,
        workflow: req.workflow_name.to_string(),
        repo_id: req.repo_id.map(str::to_string),
        size,
        five_hour: five,
        seven_day: seven,
        checked_at: now.to_rfc3339(),
        probed: usage.probed,
        probe_error: usage.probe_error,
        message: msg,
    })
}

/// [`decide`] with the automatic probe mode, returning
/// [`ConductorError::UsageAdmissionRefused`] when the run is not admitted.
pub fn admit(
    conn: &Connection,
    config: &Config,
    req: &AdmissionRequest<'_>,
    prober: &dyn UsageProber,
) -> Result<AdmissionDecision> {
    admit_at(conn, config, req, prober, Utc::now())
}

/// [`admit`] at `now`.
pub fn admit_at(
    conn: &Connection,
    config: &Config,
    req: &AdmissionRequest<'_>,
    prober: &dyn UsageProber,
    now: DateTime<Utc>,
) -> Result<AdmissionDecision> {
    let d = decide(conn, config, req, now, ProbeMode::Auto, prober)?;
    if d.admitted {
        Ok(d)
    } else {
        Err(ConductorError::UsageAdmissionRefused(Box::new(d)))
    }
}

/// [`admit`] a start of `workflow` with the real prober: the one call every host
/// (CLI, MCP, web, and core's own `Check` mode) makes, so they all see the same
/// decision. `repo_path` and `working_dir` locate called workflows.
pub fn admit_workflow(
    conn: &Connection,
    config: &Config,
    workflow: &runkon_flow::dsl::WorkflowDef,
    repo_id: Option<&str>,
    repo_path: &str,
    working_dir: &str,
    force: bool,
) -> Result<AdmissionDecision> {
    admit_workflow_at(
        conn,
        config,
        workflow,
        repo_id,
        repo_path,
        working_dir,
        force,
        Utc::now(),
    )
}

/// [`admit_workflow`] at `now`.
#[allow(clippy::too_many_arguments)]
pub fn admit_workflow_at(
    conn: &Connection,
    config: &Config,
    workflow: &runkon_flow::dsl::WorkflowDef,
    repo_id: Option<&str>,
    repo_path: &str,
    working_dir: &str,
    force: bool,
    now: DateTime<Utc>,
) -> Result<AdmissionDecision> {
    let req = AdmissionRequest {
        workflow_name: &workflow.name,
        repo_id,
        has_agent_steps: workflow_has_agent_steps(workflow, repo_path, working_dir),
        force,
    };
    let prober = super::ClaudeProber::from_config(config);
    admit_at(conn, config, &req, &prober, now)
}

/// What a resume's admission check needs: the run's definition and where it runs.
#[derive(Debug)]
pub struct ResumeAdmissionTarget {
    pub def: runkon_flow::dsl::WorkflowDef,
    pub repo_id: String,
    pub repo_path: String,
    pub working_dir: String,
}

/// The one rule for whether and how a resume is admission-checked, shared by the
/// coordinator and [`admit_run_resume`]. `None` (no check) for a child run, a dry
/// run, a run with no definition snapshot or a run with no repo: the resume itself
/// reports those. A corrupt snapshot or a failed worktree lookup is an error, so
/// the guard never turns itself off silently.
pub fn resume_admission_target(
    conn: &Connection,
    config: &Config,
    run: &crate::workflow::ConductorWorkflowRun,
) -> Result<Option<ResumeAdmissionTarget>> {
    if run.parent_workflow_run_id.is_some() || run.dry_run {
        return Ok(None);
    }
    let Some(snapshot) = run.definition_snapshot.as_deref() else {
        return Ok(None);
    };
    let def = serde_json::from_str::<runkon_flow::dsl::WorkflowDef>(snapshot).map_err(|e| {
        ConductorError::Workflow(format!(
            "Failed to deserialize workflow definition of run '{}': {e}",
            run.id
        ))
    })?;
    let worktree = run
        .worktree_id
        .as_deref()
        .map(|id| crate::worktree::WorktreeManager::new(conn, config).get_by_id(id))
        .transpose()?;
    let Some(repo_id) = run
        .repo_id
        .clone()
        .or_else(|| worktree.as_ref().map(|w| w.repo_id.clone()))
    else {
        return Ok(None);
    };
    let repo = crate::repo::RepoManager::new(conn, config).get_by_id(&repo_id)?;
    let working_dir = worktree
        .map(|w| w.path)
        .unwrap_or_else(|| repo.local_path.clone());
    Ok(Some(ResumeAdmissionTarget {
        def,
        repo_id: repo.id,
        repo_path: repo.local_path,
        working_dir,
    }))
}

/// [`admit_workflow`] for resuming `run`, from its definition snapshot and its
/// own repo (see [`resume_admission_target`]). The size is the whole run's, which
/// is conservative when part of it is already done.
pub fn admit_run_resume(
    conn: &Connection,
    config: &Config,
    run: &crate::workflow::ConductorWorkflowRun,
    force: bool,
) -> Result<Option<AdmissionDecision>> {
    admit_run_resume_at(conn, config, run, force, Utc::now())
}

/// [`admit_run_resume`] at `now`.
pub fn admit_run_resume_at(
    conn: &Connection,
    config: &Config,
    run: &crate::workflow::ConductorWorkflowRun,
    force: bool,
    now: DateTime<Utc>,
) -> Result<Option<AdmissionDecision>> {
    let Some(t) = resume_admission_target(conn, config, run)? else {
        return Ok(None);
    };
    admit_workflow_at(
        conn,
        config,
        &t.def,
        Some(&t.repo_id),
        &t.repo_path,
        &t.working_dir,
        force,
        now,
    )
    .map(Some)
}

/// Whether the workflow or a workflow it calls has an agent step. A called
/// workflow that fails to load counts as having one (the conservative answer).
pub fn workflow_has_agent_steps(
    def: &runkon_flow::dsl::WorkflowDef,
    repo_path: &str,
    working_dir: &str,
) -> bool {
    fn walk(
        def: &runkon_flow::dsl::WorkflowDef,
        repo_path: &str,
        working_dir: &str,
        seen: &mut HashSet<String>,
    ) -> bool {
        if !seen.insert(def.name.clone()) {
            return false;
        }
        if !runkon_flow::dsl::collect_agent_names(&def.body).is_empty()
            || !runkon_flow::dsl::collect_agent_names(&def.always).is_empty()
        {
            return true;
        }
        let mut refs = runkon_flow::dsl::collect_workflow_refs(&def.body);
        refs.extend(runkon_flow::dsl::collect_workflow_refs(&def.always));
        refs.into_iter().any(|name| {
            match crate::workflow::manager::definitions::load_def_by_name(
                working_dir,
                repo_path,
                &name,
            ) {
                Ok(child) => walk(&child, repo_path, working_dir, seen),
                Err(e) => {
                    tracing::warn!(
                        workflow = %name,
                        "usage admission: cannot load called workflow, assuming it has agent steps: {e}"
                    );
                    true
                }
            }
        })
    }
    walk(def, repo_path, working_dir, &mut HashSet::new())
}

/// Record the decision on the run.
pub fn set_run_admission(
    conn: &Connection,
    run_id: &str,
    decision: &AdmissionDecision,
) -> Result<()> {
    let json = serde_json::to_string(decision)
        .map_err(|e| ConductorError::InvalidInput(format!("usage admission: {e}")))?;
    conn.execute(
        "UPDATE workflow_runs SET usage_admission = ?1 WHERE id = ?2",
        params![json, run_id],
    )?;
    Ok(())
}

/// The decision recorded on the run, if any (and readable).
pub fn get_run_admission(conn: &Connection, run_id: &str) -> Result<Option<AdmissionDecision>> {
    let json: Option<Option<String>> = conn
        .query_row(
            "SELECT usage_admission FROM workflow_runs WHERE id = ?1",
            params![run_id],
            |r| r.get(0),
        )
        .optional()?;
    Ok(json.flatten().and_then(|j| match serde_json::from_str(&j) {
        Ok(d) => Some(d),
        Err(e) => {
            tracing::warn!(run_id = %run_id, "unreadable usage_admission on run: {e}");
            None
        }
    }))
}

/// One line for `workflow run-show`.
pub fn render_run_admission(d: &AdmissionDecision) -> String {
    let what = serde_json::to_value(d.reason)
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_else(|| "unknown".to_string());
    let forced = if d.forced { ", forced" } else { "" };
    match (&d.five_hour, &d.seven_day) {
        (Some(w), _) => format!(
            "usage admission: {what}{forced} ({}% projected, threshold {}%)",
            w.projected_pct, w.threshold_pct
        ),
        (None, Some(w)) => format!(
            "usage admission: {what}{forced} (7-day ~{}%, threshold {}%)",
            w.estimated_pct, w.threshold_pct
        ),
        (None, None) => format!("usage admission: {what}{forced}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::ConductorError;
    use crate::test_helpers::create_test_conn_fk_off as create_test_conn;
    use crate::usage::{parse_rate_limit_event, record_reading, UsageReading};
    use serde_json::json;
    use std::cell::Cell;

    const BASE: i64 = 1_796_200_000;

    fn at(secs: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(BASE + secs, 0).unwrap()
    }

    fn event(five: f64, seven: f64, five_resets: i64) -> UsageReading {
        parse_rate_limit_event(&json!({"type":"rate_limit_event","rate_limit_info":{
            "status":"allowed","unifiedWindows":{
                "five_hour":{"utilization":five,"resetsAt":BASE + five_resets},
                "seven_day":{"utilization":seven,"resetsAt":BASE + 400_000}}}}))
        .unwrap()
    }

    struct NoProbe(Cell<u32>);

    impl UsageProber for NoProbe {
        fn probe(&self) -> Result<UsageReading> {
            self.0.set(self.0.get() + 1);
            Err(ConductorError::Agent("no probe".into()))
        }
    }

    fn config() -> Config {
        let mut c = Config::default();
        c.usage.probe = false;
        c
    }

    /// A completed top-level run with `n` agent runs costing `cost` in total.
    fn add_run(conn: &Connection, id: &str, wf: &str, repo: &str, cost: f64, start: i64, dur: i64) {
        conn.execute(
            "INSERT INTO workflow_runs (id, workflow_name, worktree_id, parent_run_id, status, \
             dry_run, started_at, ended_at, repo_id) \
             VALUES (?1, ?2, 'w', ?3, 'completed', 0, ?4, ?5, ?6)",
            params![
                id,
                wf,
                format!("{id}-parent"),
                at(start).to_rfc3339(),
                at(start + dur).to_rfc3339(),
                repo
            ],
        )
        .unwrap();
        add_agent(conn, &format!("{id}-parent"), cost);
    }

    fn add_agent(conn: &Connection, parent: &str, cost: f64) {
        conn.execute(
            "INSERT INTO agent_runs (id, worktree_id, prompt, status, started_at, ended_at, \
             cost_usd, parent_run_id) VALUES (?1, 'w', 'p', 'completed', ?2, ?2, ?3, ?4)",
            params![crate::new_id(), at(0).to_rfc3339(), cost, parent],
        )
        .unwrap();
    }

    fn seed_runs(conn: &Connection, wf: &str, repo: &str, costs: &[f64]) {
        for (i, c) in costs.iter().enumerate() {
            add_run(
                conn,
                &format!("{wf}-{repo}-{i}"),
                wf,
                repo,
                *c,
                i as i64,
                600,
            );
        }
    }

    fn req<'a>(wf: &'a str, repo: Option<&'a str>, force: bool) -> AdmissionRequest<'a> {
        AdmissionRequest {
            workflow_name: wf,
            repo_id: repo,
            has_agent_steps: true,
            force,
        }
    }

    fn run_decide(
        conn: &Connection,
        cfg: &Config,
        r: &AdmissionRequest<'_>,
        now: i64,
    ) -> AdmissionDecision {
        decide(
            conn,
            cfg,
            r,
            at(now),
            ProbeMode::Off,
            &NoProbe(Cell::new(0)),
        )
        .unwrap()
    }

    #[test]
    fn size_uses_repo_then_all_repos_then_default() {
        let conn = create_test_conn();
        let cfg = config();
        seed_runs(&conn, "wf", "r1", &[2.0, 4.0, 6.0]);
        seed_runs(&conn, "wf", "r2", &[10.0, 20.0, 30.0]);
        let s = run_size(&conn, &cfg.usage, "wf", Some("r1")).unwrap();
        assert_eq!(
            (s.source, s.cost_usd, s.samples),
            (RunSizeSource::Repo, 4.0, 3)
        );
        // r3 has no runs: all repos' median of [2,4,6,10,20,30] = 6, the lower
        // middle one.
        let s = run_size(&conn, &cfg.usage, "wf", Some("r3")).unwrap();
        assert_eq!(
            (s.source, s.cost_usd, s.samples),
            (RunSizeSource::AllRepos, 6.0, 6)
        );
        // Unknown workflow: the default.
        let s = run_size(&conn, &cfg.usage, "other", Some("r1")).unwrap();
        assert_eq!(s.source, RunSizeSource::Default);
        assert_eq!(s.cost_usd, 5.0);
        assert_eq!(s.duration_secs, 3600);
    }

    #[test]
    fn size_excludes_zero_cost_dry_and_child_runs() {
        let conn = create_test_conn();
        let cfg = config();
        seed_runs(&conn, "wf", "r1", &[4.0, 4.0, 4.0]);
        add_run(&conn, "zero", "wf", "r1", 0.0, 50, 10);
        add_run(&conn, "dry", "wf", "r1", 100.0, 51, 10);
        conn.execute("UPDATE workflow_runs SET dry_run = 1 WHERE id = 'dry'", [])
            .unwrap();
        add_run(&conn, "child", "wf", "r1", 100.0, 52, 10);
        conn.execute(
            "UPDATE workflow_runs SET parent_workflow_run_id = 'wf-r1-0' WHERE id = 'child'",
            [],
        )
        .unwrap();
        let s = run_size(&conn, &cfg.usage, "wf", Some("r1")).unwrap();
        // The child's cost counts toward its root's tree (via the CTE), not as a run.
        assert_eq!(s.samples, 3);
        assert_eq!(s.source, RunSizeSource::Repo);
    }

    #[test]
    fn tree_cost_sums_child_runs_and_matches_run_stats() {
        let conn = create_test_conn();
        add_run(&conn, "root", "wf", "r1", 3.0, 0, 100);
        add_run(&conn, "kid", "wf2", "r1", 2.0, 10, 50);
        conn.execute(
            "UPDATE workflow_runs SET parent_workflow_run_id = 'root' WHERE id = 'kid'",
            [],
        )
        .unwrap();
        let cost = tree_cost(&conn, "root").unwrap();
        assert_eq!(cost, 5.0);
        let stats =
            crate::workflow::run_stats::collect_run_stats(&conn, &["root".to_string()]).unwrap();
        assert_eq!(stats.usage.cost_usd, cost);
    }

    fn setup_usage(conn: &Connection, five: f64, seven: f64, five_resets: i64) {
        record_reading(conn, None, &event(five, seven, five_resets), at(0)).unwrap();
    }

    #[test]
    fn fits_when_projection_is_under_threshold() {
        let conn = create_test_conn();
        seed_runs(&conn, "wf", "r1", &[4.0, 4.0, 4.0]);
        setup_usage(&conn, 0.50, 0.10, 10_000);
        let d = run_decide(&conn, &config(), &req("wf", Some("r1"), false), 10);
        // 50 + 2.5 * 4 = 60
        assert!(d.admitted && !d.forced);
        assert_eq!(d.reason, AdmissionReason::Fits);
        assert_eq!(d.five_hour.unwrap().projected_pct, 60.0);
    }

    #[test]
    fn refuses_over_five_hour_threshold_with_numbers() {
        let conn = create_test_conn();
        seed_runs(&conn, "wf", "r1", &[8.0, 8.0, 8.0]);
        setup_usage(&conn, 0.80, 0.10, 18_000);
        let d = run_decide(&conn, &config(), &req("wf", Some("r1"), false), 10);
        // 80 + 2.5 * 8 = 100 > 90; resets (18000s) after run end (10 + 600).
        assert!(!d.admitted);
        assert_eq!(d.reason, AdmissionReason::FiveHourOver);
        let w = d.five_hour.as_ref().unwrap();
        assert_eq!(w.projected_points, 20.0);
        assert!(d.message.contains("80"), "{}", d.message);
        assert!(d.message.contains("+20 points"), "{}", d.message);
        assert!(d.message.contains("90%"), "{}", d.message);
        assert!(d.message.contains(w.resets_at_local.as_ref().unwrap()));
        assert!(d.message.contains("--force"));
    }

    #[test]
    fn admits_when_window_resets_before_run_ends() {
        let conn = create_test_conn();
        seed_runs(&conn, "wf", "r1", &[8.0, 8.0, 8.0]);
        // Resets 300 s from the reading; the run takes 600 s.
        setup_usage(&conn, 0.80, 0.10, 300);
        let d = run_decide(&conn, &config(), &req("wf", Some("r1"), false), 10);
        assert!(d.admitted);
        assert_eq!(d.reason, AdmissionReason::ResetsBeforeEnd);
    }

    #[test]
    fn refuses_over_seven_day_estimate() {
        let conn = create_test_conn();
        seed_runs(&conn, "wf", "r1", &[0.1, 0.1, 0.1]);
        setup_usage(&conn, 0.10, 0.96, 10_000);
        let d = run_decide(&conn, &config(), &req("wf", Some("r1"), false), 10);
        assert!(!d.admitted);
        assert_eq!(d.reason, AdmissionReason::SevenDayOver);
        assert!(d.message.contains("7-day"));
    }

    #[test]
    fn force_admits_and_records_forced() {
        let conn = create_test_conn();
        seed_runs(&conn, "wf", "r1", &[8.0, 8.0, 8.0]);
        setup_usage(&conn, 0.80, 0.10, 18_000);
        let d = run_decide(&conn, &config(), &req("wf", Some("r1"), true), 10);
        assert!(d.admitted && d.forced);
        assert_eq!(d.reason, AdmissionReason::FiveHourOver);
    }

    #[test]
    fn disabled_and_no_agent_steps_skip_the_check() {
        let conn = create_test_conn();
        seed_runs(&conn, "wf", "r1", &[8.0, 8.0, 8.0]);
        setup_usage(&conn, 0.99, 0.99, 18_000);
        let mut cfg = config();
        cfg.usage.enabled = false;
        let d = run_decide(&conn, &cfg, &req("wf", Some("r1"), false), 10);
        assert!(d.admitted);
        assert_eq!(d.reason, AdmissionReason::Disabled);

        let mut r = req("wf", Some("r1"), false);
        r.has_agent_steps = false;
        let d = run_decide(&conn, &config(), &r, 10);
        assert!(d.admitted);
        assert_eq!(d.reason, AdmissionReason::NoAgentSteps);
    }

    #[test]
    fn unknown_usage_fails_open() {
        let conn = create_test_conn();
        let d = run_decide(&conn, &config(), &req("wf", None, false), 10);
        assert!(d.admitted && !d.forced);
        assert_eq!(d.reason, AdmissionReason::UnknownUsage);
        assert!(d.five_hour.is_none() && d.seven_day.is_none());
        assert!(d.message.contains("usage is unknown"), "{}", d.message);
    }

    #[test]
    fn reading_with_neither_window_is_unknown_usage() {
        let conn = create_test_conn();
        let reading = parse_rate_limit_event(&json!({
            "type":"rate_limit_event","rate_limit_info":{
                "status":"allowed","unifiedWindows":{}}}))
        .unwrap();
        record_reading(&conn, None, &reading, at(0)).unwrap();
        let d = run_decide(&conn, &config(), &req("wf", None, false), 10);
        assert!(d.admitted && !d.forced);
        assert_eq!(d.reason, AdmissionReason::UnknownUsage);
    }

    /// A reading with a 7-day figure and no 5-hour window.
    fn setup_seven_day_only(conn: &Connection, seven: f64) {
        let reading = parse_rate_limit_event(&json!({
            "type":"rate_limit_event","rate_limit_info":{
                "status":"allowed","unifiedWindows":{
                    "seven_day":{"utilization":seven,"resetsAt":BASE + 400_000}}}}))
        .unwrap();
        record_reading(conn, None, &reading, at(0)).unwrap();
    }

    #[test]
    fn refuses_over_seven_day_estimate_without_a_five_hour_reading() {
        let conn = create_test_conn();
        setup_seven_day_only(&conn, 0.96);
        let d = run_decide(&conn, &config(), &req("wf", Some("r1"), false), 10);
        assert!(!d.admitted && !d.forced);
        assert_eq!(d.reason, AdmissionReason::SevenDayOver);
        assert!(d.five_hour.is_none());
        let w = d.seven_day.as_ref().unwrap();
        assert_eq!(w.resets_at, Some(at(400_000).to_rfc3339()));
        assert!(d.message.contains("7-day usage is ~96%"), "{}", d.message);
        assert!(
            d.message.contains(w.resets_at_local.as_ref().unwrap()),
            "{}",
            d.message
        );
    }

    #[test]
    fn force_admits_over_seven_day_estimate_without_a_five_hour_reading() {
        let conn = create_test_conn();
        setup_seven_day_only(&conn, 0.96);
        let d = run_decide(&conn, &config(), &req("wf", Some("r1"), true), 10);
        assert!(d.admitted && d.forced);
        assert_eq!(d.reason, AdmissionReason::SevenDayOver);
        assert_eq!(
            render_run_admission(&d),
            "usage admission: seven_day_over, forced (7-day ~96%, threshold 95%)"
        );
    }

    #[test]
    fn admits_under_seven_day_threshold_without_a_five_hour_reading() {
        let conn = create_test_conn();
        add_run(&conn, "r", "wf", "r1", 1.0, -100, 10);
        setup_seven_day_only(&conn, 0.20);
        let d = run_decide(&conn, &config(), &req("wf", Some("r1"), false), 10);
        assert!(d.admitted && !d.forced);
        assert_eq!(d.reason, AdmissionReason::NoFiveHourReading);
        assert!(d.message.contains("no 5-hour reading"), "{}", d.message);
        assert!(d.message.contains("~20%"), "{}", d.message);
        assert!(!d.message.contains("unknown"), "{}", d.message);

        set_run_admission(&conn, "r", &d).unwrap();
        assert_eq!(get_run_admission(&conn, "r").unwrap(), Some(d.clone()));
        assert_eq!(
            render_run_admission(&d),
            "usage admission: no_five_hour_reading (7-day ~20%, threshold 95%)"
        );
    }

    #[test]
    fn run_admission_round_trips() {
        let conn = create_test_conn();
        add_run(&conn, "r", "wf", "r1", 1.0, 0, 10);
        assert!(get_run_admission(&conn, "r").unwrap().is_none());
        let d = run_decide(&conn, &config(), &req("wf", None, false), 10);
        set_run_admission(&conn, "r", &d).unwrap();
        assert_eq!(get_run_admission(&conn, "r").unwrap(), Some(d.clone()));
        assert!(render_run_admission(&d).starts_with("usage admission: unknown_usage"));
    }

    /// A stored top-level run, updated with `set` (a SQL `SET` list), loaded back.
    fn stored_run(conn: &Connection, id: &str, set: &str) -> crate::workflow::ConductorWorkflowRun {
        crate::test_helpers::insert_test_wf_run(conn, id, "wf", "failed", None);
        conn.execute(
            &format!("UPDATE workflow_runs SET {set} WHERE id = ?1"),
            [id],
        )
        .unwrap();
        crate::workflow::get_workflow_run(conn, id)
            .unwrap()
            .unwrap()
    }

    fn snapshot_json() -> String {
        let def = runkon_flow::dsl::WorkflowDef {
            name: "wf".into(),
            title: None,
            description: "test".into(),
            trigger: runkon_flow::dsl::WorkflowTrigger::Manual,
            targets: vec![],
            group: None,
            inputs: vec![],
            body: vec![],
            always: vec![],
            source_path: "test.wf".into(),
            schedule: None,
        };
        serde_json::to_string(&def).unwrap()
    }

    fn snapshot_set(extra: &str) -> String {
        format!(
            "definition_snapshot = '{}'{extra}",
            snapshot_json().replace('\'', "''")
        )
    }

    #[test]
    fn resume_target_skips_child_and_dry_runs() {
        let conn = create_test_conn();
        let cfg = config();
        let child = stored_run(
            &conn,
            "child",
            &snapshot_set(", repo_id = 'r1', parent_workflow_run_id = 'parent'"),
        );
        assert!(resume_admission_target(&conn, &cfg, &child)
            .unwrap()
            .is_none());
        assert!(admit_run_resume(&conn, &cfg, &child, false)
            .unwrap()
            .is_none());

        let dry = stored_run(&conn, "dry", &snapshot_set(", repo_id = 'r1', dry_run = 1"));
        assert!(resume_admission_target(&conn, &cfg, &dry)
            .unwrap()
            .is_none());
    }

    #[test]
    fn resume_target_uses_run_repo_and_repo_path() {
        let conn = create_test_conn();
        crate::test_helpers::insert_test_repo(&conn, "r1", "repo-one", "/tmp/repo-one");
        let run = stored_run(&conn, "top", &snapshot_set(", repo_id = 'r1'"));
        let t = resume_admission_target(&conn, &config(), &run)
            .unwrap()
            .unwrap();
        assert_eq!(t.repo_id, "r1");
        assert_eq!(t.repo_path, "/tmp/repo-one");
        assert_eq!(t.working_dir, "/tmp/repo-one");
    }

    #[test]
    fn resume_target_falls_back_to_worktree_repo() {
        let conn = create_test_conn();
        crate::test_helpers::insert_test_repo(&conn, "r1", "repo-one", "/tmp/repo-one");
        crate::test_helpers::insert_test_worktree(&conn, "w1", "r1", "feat-x", "/tmp/ws/feat-x");
        let run = stored_run(&conn, "top", &snapshot_set(", worktree_id = 'w1'"));
        assert!(run.repo_id.is_none());
        let t = resume_admission_target(&conn, &config(), &run)
            .unwrap()
            .unwrap();
        assert_eq!(t.repo_id, "r1");
        assert_eq!(t.repo_path, "/tmp/repo-one");
        assert_eq!(t.working_dir, "/tmp/ws/feat-x");
    }

    #[test]
    fn resume_target_none_without_snapshot_or_repo_and_errors_on_corrupt_snapshot() {
        let conn = create_test_conn();
        let cfg = config();
        let no_snapshot = stored_run(&conn, "a", "repo_id = 'r1'");
        assert!(resume_admission_target(&conn, &cfg, &no_snapshot)
            .unwrap()
            .is_none());
        let no_repo = stored_run(&conn, "b", &snapshot_set(""));
        assert!(resume_admission_target(&conn, &cfg, &no_repo)
            .unwrap()
            .is_none());
        let corrupt = stored_run(
            &conn,
            "c",
            "definition_snapshot = '{not json', repo_id = 'r1'",
        );
        let err = resume_admission_target(&conn, &cfg, &corrupt).unwrap_err();
        assert!(err.to_string().contains("'c'"), "{err}");
    }
}
