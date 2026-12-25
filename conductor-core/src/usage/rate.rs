//! Points-per-dollar rate `k` (#3490).
//!
//! `k` says how many points of a usage window one dollar of recorded
//! `agent_runs.cost_usd` consumes. It is measured from consecutive readings and
//! the cost recorded between them, separately for each window.
//!
//! A run's cost is written once, when it ends, while its readings arrive during
//! the run. So a finished run's cost is spread uniformly over
//! `[started_at, ended_at]` ([`cost_between`]); runs still running have no cost
//! yet and count as 0.

use chrono::{DateTime, Duration, Utc};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};

use super::{parse_time, readings_since, StoredUsageReading, StoredWindow};
use crate::error::Result;

/// Fewer measured spans than this and the fallback rate is used.
pub const MIN_PAIRS: usize = 3;
/// The median is taken over this many most recent spans.
pub const MAX_PAIRS: usize = 20;
/// A span grows until it covers at least this much recorded cost, because
/// utilization is reported in whole percent.
pub const MIN_PAIR_COST_USD: f64 = 1.0;
/// Fallback points per dollar for the 5-hour window.
pub const FALLBACK_K_FIVE_HOUR: f64 = 2.5;
/// Fallback points per dollar for the 7-day window.
pub const FALLBACK_K_SEVEN_DAY: f64 = 0.25;
/// How far back readings are used for measuring `k`.
const LOOKBACK_DAYS: i64 = 7;

/// Which usage window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowKind {
    FiveHour,
    SevenDay,
}

impl WindowKind {
    pub fn fallback_k(self) -> f64 {
        match self {
            WindowKind::FiveHour => FALLBACK_K_FIVE_HOUR,
            WindowKind::SevenDay => FALLBACK_K_SEVEN_DAY,
        }
    }

    pub fn window(self, r: &StoredUsageReading) -> &StoredWindow {
        match self {
            WindowKind::FiveHour => &r.five_hour,
            WindowKind::SevenDay => &r.seven_day,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RateSource {
    Measured,
    Fallback,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RateEstimate {
    /// Points of the window per dollar.
    pub k: f64,
    /// Measured spans behind `k`.
    pub pairs: usize,
    pub source: RateSource,
}

/// A finished agent run's cost over its duration.
#[derive(Debug, Clone, PartialEq)]
pub struct RunCost {
    pub started: DateTime<Utc>,
    pub ended: DateTime<Utc>,
    pub cost_usd: f64,
}

/// Finished runs with a recorded cost that ended around or after `since`.
/// Timestamps are parsed here; rows that don't parse are skipped. A workflow
/// run's parent agent row is left out (see [`super::counted_agent_run`]): its
/// steps already carry the same spend.
pub fn load_run_costs(conn: &Connection, since: DateTime<Utc>) -> Result<Vec<RunCost>> {
    load_repo_run_costs(conn, since, None)
}

/// [`load_run_costs`] of the runs of the repo `repo_id` only, when one is given (`queue recap
/// --repo`, #4004).
pub fn load_repo_run_costs(
    conn: &Connection,
    since: DateTime<Utc>,
    repo_id: Option<&str>,
) -> Result<Vec<RunCost>> {
    // Coarse SQL bound on the date only (formats differ in their zone suffix);
    // the exact filtering happens on the parsed times.
    let bound = (since - Duration::days(1)).format("%Y-%m-%d").to_string();
    let in_repo = if repo_id.is_some() {
        " AND a.repo_id = ?2"
    } else {
        ""
    };
    let mut stmt = conn.prepare(&format!(
        "SELECT a.started_at, a.ended_at, a.cost_usd FROM agent_runs a \
         WHERE a.cost_usd IS NOT NULL AND a.ended_at IS NOT NULL AND a.ended_at >= ?1 \
         AND {}{in_repo}",
        super::counted_agent_run("a")
    ))?;
    let read = |r: &rusqlite::Row<'_>| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, f64>(2)?,
        ))
    };
    let rows = match repo_id {
        Some(repo_id) => stmt
            .query_map(rusqlite::params![bound, repo_id], read)?
            .collect::<std::result::Result<Vec<_>, _>>()?,
        None => stmt
            .query_map([bound], read)?
            .collect::<std::result::Result<Vec<_>, _>>()?,
    };
    let mut out = Vec::new();
    for (s, e, cost_usd) in rows {
        if let (Some(started), Some(ended)) = (parse_time(&s), parse_time(&e)) {
            if cost_usd > 0.0 {
                out.push(RunCost {
                    started,
                    ended,
                    cost_usd,
                });
            }
        }
    }
    Ok(out)
}

/// Recorded cost in `(t1, t2]`, prorating each run uniformly over its duration.
pub fn cost_between(runs: &[RunCost], t1: DateTime<Utc>, t2: DateTime<Utc>) -> f64 {
    if t2 <= t1 {
        return 0.0;
    }
    runs.iter()
        .map(|r| {
            let dur = (r.ended - r.started).num_milliseconds();
            if dur <= 0 {
                return if r.ended > t1 && r.ended <= t2 {
                    r.cost_usd
                } else {
                    0.0
                };
            }
            let lo = r.started.max(t1);
            let hi = r.ended.min(t2);
            let overlap = (hi - lo).num_milliseconds().max(0);
            r.cost_usd * overlap as f64 / dur as f64
        })
        .sum()
}

struct Point {
    at: DateTime<Utc>,
    pct: f64,
    resets_at: DateTime<Utc>,
}

/// Points-per-dollar spans (oldest first) for one window.
pub fn measure_spans(
    readings: &[StoredUsageReading],
    runs: &[RunCost],
    kind: WindowKind,
) -> Vec<f64> {
    let points: Vec<Point> = readings
        .iter()
        .filter_map(|r| {
            let w = kind.window(r);
            Some(Point {
                at: parse_time(&r.observed_at)?,
                pct: w.utilization? * 100.0,
                resets_at: parse_time(w.resets_at.as_deref()?)?,
            })
        })
        .collect();

    let mut spans = Vec::new();
    let mut i = 0;
    while i < points.len() {
        let a = &points[i];
        let Some(j) = (i + 1..points.len())
            .find(|&j| cost_between(runs, a.at, points[j].at) >= MIN_PAIR_COST_USD)
        else {
            break;
        };
        let b = &points[j];
        let crosses_reset = a.resets_at != b.resets_at || a.resets_at <= b.at;
        let delta = b.pct - a.pct;
        if !crosses_reset && delta >= 0.0 {
            spans.push(delta / cost_between(runs, a.at, b.at));
        }
        i = j;
    }
    spans
}

/// `k` from spans: the median of the most recent [`MAX_PAIRS`], or the
/// fallback with fewer than [`MIN_PAIRS`].
pub fn rate_from_spans(spans: &[f64], kind: WindowKind) -> RateEstimate {
    if spans.len() < MIN_PAIRS {
        return RateEstimate {
            k: kind.fallback_k(),
            pairs: spans.len(),
            source: RateSource::Fallback,
        };
    }
    let start = spans.len().saturating_sub(MAX_PAIRS);
    let recent = &spans[start..];
    RateEstimate {
        k: super::middle_value(recent.to_vec()).unwrap_or_else(|| kind.fallback_k()),
        pairs: recent.len(),
        source: RateSource::Measured,
    }
}

/// Readings used for measuring `k`: the last [`LOOKBACK_DAYS`] days up to `now`.
pub fn load_rate_readings(
    conn: &Connection,
    now: DateTime<Utc>,
) -> Result<Vec<StoredUsageReading>> {
    let since = (now - Duration::days(LOOKBACK_DAYS)).to_rfc3339();
    readings_since(conn, &since)
}

/// Measure `k` for a window from the loaded readings and run costs.
pub fn compute_rate(
    readings: &[StoredUsageReading],
    runs: &[RunCost],
    kind: WindowKind,
) -> RateEstimate {
    rate_from_spans(&measure_spans(readings, runs, kind), kind)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(secs: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(1_796_200_000 + secs, 0).unwrap()
    }

    fn run(start: i64, end: i64, cost: f64) -> RunCost {
        RunCost {
            started: t(start),
            ended: t(end),
            cost_usd: cost,
        }
    }

    fn reading(at: i64, five: f64, resets: i64) -> StoredUsageReading {
        StoredUsageReading {
            id: format!("r{at}"),
            observed_at: t(at).to_rfc3339(),
            agent_run_id: None,
            status: None,
            five_hour: StoredWindow::new(Some(five), Some(t(resets).to_rfc3339())),
            seven_day: StoredWindow::new(None, None),
        }
    }

    #[test]
    fn cost_between_prorates() {
        let runs = [run(0, 100, 10.0)];
        assert!((cost_between(&runs, t(0), t(100)) - 10.0).abs() < 1e-9);
        assert!((cost_between(&runs, t(50), t(100)) - 5.0).abs() < 1e-9);
        assert!((cost_between(&runs, t(-50), t(25)) - 2.5).abs() < 1e-9);
        assert_eq!(cost_between(&runs, t(100), t(200)), 0.0);
        assert_eq!(cost_between(&runs, t(60), t(60)), 0.0);
    }

    #[test]
    fn cost_between_zero_length_run() {
        let runs = [run(50, 50, 3.0)];
        assert_eq!(cost_between(&runs, t(0), t(50)), 3.0);
        assert_eq!(cost_between(&runs, t(50), t(100)), 0.0);
    }

    #[test]
    fn load_run_costs_ignores_unfinished_and_unparseable() {
        let conn = crate::test_helpers::create_test_conn_fk_off();
        let ins = |id: &str, s: &str, e: Option<&str>, c: Option<f64>| {
            conn.execute(
                "INSERT INTO agent_runs (id, worktree_id, prompt, status, started_at, ended_at, cost_usd) \
                 VALUES (?1, 'w', 'p', 'completed', ?2, ?3, ?4)",
                rusqlite::params![id, s, e, c],
            )
            .unwrap();
        };
        ins(
            "a",
            "2026-12-01T10:00:00Z",
            Some("2026-12-01T11:00:00+00:00"),
            Some(2.0),
        );
        ins("b", "2026-12-01T10:00:00Z", None, Some(2.0));
        ins(
            "c",
            "2026-12-01T10:00:00Z",
            Some("2026-12-01T11:00:00Z"),
            None,
        );
        ins("d", "garbage", Some("2026-12-01T11:00:00Z"), Some(1.0));
        let runs = load_run_costs(&conn, parse_time("2026-12-01T00:00:00Z").unwrap()).unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].cost_usd, 2.0);
    }

    #[test]
    fn load_run_costs_counts_workflow_cost_once() {
        let conn = crate::test_helpers::create_test_conn_fk_off();
        let ins_agent = |id: &str, parent: Option<&str>, c: f64| {
            conn.execute(
                "INSERT INTO agent_runs (id, worktree_id, prompt, status, started_at, ended_at, cost_usd, parent_run_id) \
                 VALUES (?1, 'w', 'p', 'completed', '2026-12-01T10:00:00Z', '2026-12-01T11:00:00Z', ?2, ?3)",
                rusqlite::params![id, c, parent],
            )
            .unwrap();
        };
        let ins_wf = |id: &str, parent_wf: Option<&str>, parent_run: &str| {
            conn.execute(
                "INSERT INTO workflow_runs (id, workflow_name, status, started_at, parent_run_id, parent_workflow_run_id) \
                 VALUES (?1, 'wf', 'completed', '2026-12-01T10:00:00Z', ?2, ?3)",
                rusqlite::params![id, parent_run, parent_wf],
            )
            .unwrap();
        };
        ins_wf("root", None, "P");
        ins_wf("child", Some("root"), "C");
        ins_agent("P", None, 5.0); // tree total
        ins_agent("C", None, 2.0); // child total
        ins_agent("s1", Some("P"), 3.0);
        ins_agent("s2", Some("C"), 2.0);
        ins_agent("x", None, 1.0); // plain run
        ins_agent("i", Some("x"), 0.5); // interactive take-over
        let since = parse_time("2026-12-01T00:00:00Z").unwrap();
        let runs = load_run_costs(&conn, since).unwrap();
        let total: f64 = runs.iter().map(|r| r.cost_usd).sum();
        assert_eq!(runs.len(), 4);
        assert!((total - 6.5).abs() < 1e-9, "{total}");
        let span = cost_between(
            &runs,
            parse_time("2026-12-01T09:00:00Z").unwrap(),
            parse_time("2026-12-01T12:00:00Z").unwrap(),
        );
        assert!((span - 6.5).abs() < 1e-9, "{span}");
    }

    #[test]
    fn k_is_median_of_spans() {
        // Four $2 runs back to back; each span covers one run: 5, 10, 4, 6 points.
        let runs: Vec<_> = (0..4).map(|i| run(i * 100, i * 100 + 100, 2.0)).collect();
        let pcts = [0.10, 0.15, 0.25, 0.29, 0.35];
        let readings: Vec<_> = pcts
            .iter()
            .enumerate()
            .map(|(i, p)| reading(i as i64 * 100, *p, 100_000))
            .collect();
        let spans = measure_spans(&readings, &runs, WindowKind::FiveHour);
        assert_eq!(spans.len(), 4);
        let rate = rate_from_spans(&spans, WindowKind::FiveHour);
        assert_eq!(rate.source, RateSource::Measured);
        assert_eq!(rate.pairs, 4);
        // spans 2.5, 5.0, 2.0, 3.0 → the lower middle one
        assert!((rate.k - 2.5).abs() < 1e-9, "{}", rate.k);
    }

    #[test]
    fn spans_aggregate_to_one_dollar() {
        // $0.5 per step, so a span needs two steps.
        let runs: Vec<_> = (0..4).map(|i| run(i * 100, i * 100 + 100, 0.5)).collect();
        let readings: Vec<_> = [0.0, 0.01, 0.03, 0.04, 0.06]
            .iter()
            .enumerate()
            .map(|(i, p)| reading(i as i64 * 100, *p, 100_000))
            .collect();
        let spans = measure_spans(&readings, &runs, WindowKind::FiveHour);
        assert_eq!(spans.len(), 2);
        assert!((spans[0] - 3.0).abs() < 1e-9);
        assert!((spans[1] - 3.0).abs() < 1e-9);
    }

    #[test]
    fn reset_and_negative_spans_are_ignored() {
        let runs: Vec<_> = (0..3).map(|i| run(i * 100, i * 100 + 100, 2.0)).collect();
        // Second reading has a different resets_at (a new window): span 1 ignored.
        // Third reading's value drops: span 2 ignored.
        let readings = vec![
            reading(0, 0.50, 150),
            reading(100, 0.01, 100_000),
            reading(200, 0.0, 100_000),
            reading(300, 0.10, 100_000),
        ];
        let spans = measure_spans(&readings, &runs, WindowKind::FiveHour);
        assert_eq!(spans.len(), 1);
        assert!((spans[0] - 5.0).abs() < 1e-9);

        // A span ending after its own resets_at straddles a reset.
        let readings = vec![reading(0, 0.1, 150), reading(200, 0.2, 150)];
        assert!(measure_spans(&readings, &runs, WindowKind::FiveHour).is_empty());
    }

    #[test]
    fn falls_back_with_fewer_than_three_pairs() {
        let rate = rate_from_spans(&[4.0, 4.0], WindowKind::FiveHour);
        assert_eq!(rate.source, RateSource::Fallback);
        assert_eq!(rate.k, 2.5);
        assert_eq!(rate.pairs, 2);
        assert_eq!(rate_from_spans(&[], WindowKind::SevenDay).k, 0.25);
        assert_eq!(
            rate_from_spans(&[1.0, 2.0, 3.0], WindowKind::FiveHour).source,
            RateSource::Measured
        );
    }

    #[test]
    fn only_the_most_recent_spans_count() {
        let mut spans = vec![100.0; 10];
        spans.extend(vec![2.0; 20]);
        let rate = rate_from_spans(&spans, WindowKind::FiveHour);
        assert_eq!(rate.pairs, MAX_PAIRS);
        assert_eq!(rate.k, 2.0);
    }
}
