//! Estimate of the current usage between readings (#3490).
//!
//! `estimate = reading + k × cost recorded since the reading`, never below the
//! reading, restarted from 0 once the window's `resets_at` has passed. When the
//! latest reading is stale, a probe ([`UsageProber`]) records a fresh one first.

use chrono::{DateTime, Duration, Utc};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};

use super::rate::{
    compute_rate, cost_between, load_rate_readings, load_run_costs, RateSource, RunCost, WindowKind,
};
use super::{
    latest_reading, parse_time, record_reading, usage_report, StoredUsageReading, UsageProber,
    UsageReport,
};
use crate::config::UsageConfig;
use crate::error::{ConductorError, Result};

/// Whether to probe for a fresh reading.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeMode {
    /// Never probe.
    Off,
    /// Probe when `[usage] probe` is on and the reading is stale (or missing).
    Auto,
    /// Probe regardless of config (`conductor usage --refresh`).
    Force,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WindowEstimate {
    /// The stored reading, in percent; `None` when the window was unknown.
    pub reading_pct: Option<f64>,
    /// Estimated current usage, in percent (capped at 100).
    pub estimated_pct: Option<f64>,
    /// Points per dollar used.
    pub k: f64,
    pub k_pairs: usize,
    pub k_source: RateSource,
    /// Recorded cost since the reading (or since the reset), in dollars.
    pub cost_since_usd: f64,
    /// The window's `resets_at` has passed, so the estimate restarted from 0.
    pub reset: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsageEstimate {
    pub five_hour: Option<WindowEstimate>,
    pub seven_day: Option<WindowEstimate>,
    /// Some window's number differs from its reading because of cost or a reset.
    pub estimated: bool,
    /// A probe ran and its reading was recorded.
    pub probed: bool,
    pub probe_error: Option<String>,
}

/// The reading's `observed_at`, or an error naming the reading: a corrupt row
/// must not silently pass for "observed just now".
fn observed_at(reading: &StoredUsageReading) -> Result<DateTime<Utc>> {
    parse_time(&reading.observed_at).ok_or_else(|| {
        ConductorError::InvalidInput(format!(
            "usage reading {} has an unparseable observed_at {:?}",
            reading.id, reading.observed_at
        ))
    })
}

fn estimate_window(
    readings: &[StoredUsageReading],
    runs: &[RunCost],
    reading: &StoredUsageReading,
    observed: DateTime<Utc>,
    kind: WindowKind,
    now: DateTime<Utc>,
) -> Result<WindowEstimate> {
    let rate = compute_rate(readings, runs, kind);
    let w = kind.window(reading);
    let resets = w.resets_at.as_deref().and_then(parse_time);
    let reset_at = resets.filter(|r| *r <= now);
    let reset = reset_at.is_some();

    // `None` while the window's usage is unknown (and it hasn't reset).
    let est = match (reset_at, w.used_percentage) {
        (Some(r), _) => Some((r, 0.0)),
        (None, Some(p)) => Some((observed, p)),
        (None, None) => None,
    };
    let cost_since = est.map_or(0.0, |(from, _)| cost_between(runs, from, now));
    let estimated_pct = est.map(|(_, base)| {
        // Never below the reading, which `base` is when the window hasn't reset.
        let e = (base + rate.k * cost_since).min(100.0);
        (e * 10.0).round() / 10.0
    });
    Ok(WindowEstimate {
        reading_pct: w.used_percentage,
        estimated_pct,
        k: rate.k,
        k_pairs: rate.pairs,
        k_source: rate.source,
        cost_since_usd: cost_since,
        reset,
    })
}

/// The current usage estimate, probing first according to `mode`.
pub fn current_usage(
    conn: &Connection,
    config: &UsageConfig,
    now: DateTime<Utc>,
    mode: ProbeMode,
    prober: &dyn UsageProber,
) -> Result<UsageEstimate> {
    let mut latest = latest_reading(conn)?;
    let stale = match &latest {
        None => true,
        Some(r) => parse_time(&r.observed_at)
            .map(|t| (now - t).num_seconds() > config.probe_after_secs as i64)
            .unwrap_or(true),
    };
    let should_probe = match mode {
        ProbeMode::Off => false,
        ProbeMode::Auto => config.probe && stale,
        ProbeMode::Force => true,
    };

    let mut probed = false;
    let mut probe_error = None;
    if should_probe {
        match prober.probe() {
            Ok(reading) => {
                record_reading(conn, None, &reading, now)?;
                probed = true;
                latest = latest_reading(conn)?;
            }
            Err(e) => probe_error = Some(e.to_string()),
        }
    }

    let (mut five_hour, mut seven_day) = (None, None);
    if let Some(reading) = &latest {
        let observed = observed_at(reading)?;
        let lower = (now - Duration::days(7)).min(observed);
        let runs = load_run_costs(conn, lower)?;
        let readings = load_rate_readings(conn, now)?;
        let window = |kind| estimate_window(&readings, &runs, reading, observed, kind, now);
        five_hour = Some(window(WindowKind::FiveHour)?);
        seven_day = Some(window(WindowKind::SevenDay)?);
    }
    let estimated = [&five_hour, &seven_day]
        .iter()
        .filter_map(|w| w.as_ref())
        .any(|w| w.reset || w.cost_since_usd > 0.0);
    Ok(UsageEstimate {
        five_hour,
        seven_day,
        estimated,
        probed,
        probe_error,
    })
}

/// [`usage_report`] plus the estimate, built after the (possible) probe so the
/// reading and its age reflect the probe's reading.
pub fn usage_report_with_estimate(
    conn: &Connection,
    config: &UsageConfig,
    now: DateTime<Utc>,
    mode: ProbeMode,
    prober: &dyn UsageProber,
) -> Result<UsageReport> {
    let estimate = current_usage(conn, config, now, mode, prober)?;
    let mut report = usage_report(conn, now)?;
    report.estimate = Some(estimate);
    Ok(report)
}

/// The indented estimate line under a window in the text output.
pub(super) fn render_estimate_line(w: &WindowEstimate) -> String {
    let src = match w.k_source {
        RateSource::Measured => format!("from {} pairs", w.k_pairs),
        RateSource::Fallback => "fallback".to_string(),
    };
    let pct = w
        .estimated_pct
        .map(|p| format!("{p}%"))
        .unwrap_or_else(|| "unknown".to_string());
    let what = if w.reset { "window reset; " } else { "" };
    format!(
        "  estimate {pct} ({what}k {:.2} pts/$ {src}, ${:.2} since the {})",
        w.k,
        w.cost_since_usd,
        if w.reset { "reset" } else { "reading" }
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::ConductorError;
    use crate::test_helpers::create_test_conn_fk_off as create_test_conn;
    use crate::usage::{parse_rate_limit_event, render_usage_text};
    use serde_json::json;
    use std::cell::Cell;

    const BASE: i64 = 1_796_200_000;

    fn at(secs: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(BASE + secs, 0).unwrap()
    }

    fn event(five: f64) -> crate::usage::UsageReading {
        parse_rate_limit_event(&json!({"type":"rate_limit_event","rate_limit_info":{
            "status":"allowed","unifiedWindows":{
                "five_hour":{"utilization":five,"resetsAt":BASE + 10_000},
                "seven_day":{"utilization":0.3,"resetsAt":BASE + 400_000}}}}))
        .unwrap()
    }

    struct Fake {
        calls: Cell<u32>,
        fail: bool,
    }

    impl Fake {
        fn new(fail: bool) -> Self {
            Self {
                calls: Cell::new(0),
                fail,
            }
        }
    }

    impl UsageProber for Fake {
        fn probe(&self) -> Result<crate::usage::UsageReading> {
            self.calls.set(self.calls.get() + 1);
            if self.fail {
                Err(ConductorError::Agent("boom".into()))
            } else {
                Ok(event(0.5))
            }
        }
    }

    fn add_run(conn: &Connection, start: i64, end: i64, cost: f64) {
        conn.execute(
            "INSERT INTO agent_runs (id, worktree_id, prompt, status, started_at, ended_at, cost_usd) \
             VALUES (?1, 'w', 'p', 'completed', ?2, ?3, ?4)",
            rusqlite::params![
                crate::new_id(),
                at(start).to_rfc3339(),
                at(end).to_rfc3339(),
                cost
            ],
        )
        .unwrap();
    }

    fn cfg(probe: bool) -> UsageConfig {
        UsageConfig {
            probe,
            probe_after_secs: 600,
            ..UsageConfig::default()
        }
    }

    #[test]
    fn no_probe_when_disabled() {
        let conn = create_test_conn();
        let fake = Fake::new(false);
        let e = current_usage(&conn, &cfg(false), at(0), ProbeMode::Auto, &fake).unwrap();
        assert_eq!(fake.calls.get(), 0);
        assert!(!e.probed && e.five_hour.is_none());
    }

    #[test]
    fn probes_when_stale_and_records() {
        let conn = create_test_conn();
        record_reading(&conn, None, &event(0.1), at(0)).unwrap();
        let fake = Fake::new(false);
        // Fresh: no probe.
        current_usage(&conn, &cfg(true), at(100), ProbeMode::Auto, &fake).unwrap();
        assert_eq!(fake.calls.get(), 0);
        // Stale: probe, reading recorded.
        let e = current_usage(&conn, &cfg(true), at(1000), ProbeMode::Auto, &fake).unwrap();
        assert_eq!(fake.calls.get(), 1);
        assert!(e.probed);
        assert_eq!(e.five_hour.unwrap().reading_pct, Some(50.0));
        assert_eq!(
            latest_reading(&conn)
                .unwrap()
                .unwrap()
                .five_hour
                .utilization,
            Some(0.5)
        );
        // Off never probes.
        current_usage(&conn, &cfg(true), at(9000), ProbeMode::Off, &fake).unwrap();
        assert_eq!(fake.calls.get(), 1);
    }

    #[test]
    fn force_probes_regardless_of_config() {
        let conn = create_test_conn();
        record_reading(&conn, None, &event(0.1), at(0)).unwrap();
        let fake = Fake::new(false);
        current_usage(&conn, &cfg(false), at(1), ProbeMode::Force, &fake).unwrap();
        assert_eq!(fake.calls.get(), 1);
    }

    #[test]
    fn failed_probe_is_not_fatal() {
        let conn = create_test_conn();
        record_reading(&conn, None, &event(0.1), at(0)).unwrap();
        let fake = Fake::new(true);
        let e = current_usage(&conn, &cfg(true), at(5000), ProbeMode::Auto, &fake).unwrap();
        assert!(!e.probed);
        assert!(e.probe_error.unwrap().contains("boom"));
        assert_eq!(e.five_hour.unwrap().reading_pct, Some(10.0));
    }

    #[test]
    fn estimate_adds_k_times_cost_and_is_never_below_reading() {
        let conn = create_test_conn();
        record_reading(&conn, None, &event(0.10), at(0)).unwrap();
        // No cost since: equals the reading.
        let e = current_usage(
            &conn,
            &cfg(false),
            at(100),
            ProbeMode::Off,
            &Fake::new(false),
        )
        .unwrap();
        let w = e.five_hour.unwrap();
        assert_eq!(w.estimated_pct, Some(10.0));
        assert!(!e.estimated);
        assert_eq!(w.k, 2.5);
        assert_eq!(w.k_source, RateSource::Fallback);

        // $2 spread over [100, 200]; at 200, 2.5 * 2 = 5 points more.
        add_run(&conn, 100, 200, 2.0);
        let e = current_usage(
            &conn,
            &cfg(false),
            at(200),
            ProbeMode::Off,
            &Fake::new(false),
        )
        .unwrap();
        let w = e.five_hour.unwrap();
        assert_eq!(w.estimated_pct, Some(15.0));
        assert!(e.estimated);
        assert!(w.estimated_pct.unwrap() >= w.reading_pct.unwrap());
    }

    #[test]
    fn estimate_is_capped_at_100() {
        let conn = create_test_conn();
        record_reading(&conn, None, &event(0.9), at(0)).unwrap();
        add_run(&conn, 0, 100, 50.0);
        let e = current_usage(
            &conn,
            &cfg(false),
            at(100),
            ProbeMode::Off,
            &Fake::new(false),
        )
        .unwrap();
        assert_eq!(e.five_hour.unwrap().estimated_pct, Some(100.0));
    }

    #[test]
    fn restarts_after_resets_at() {
        let conn = create_test_conn();
        record_reading(&conn, None, &event(0.8), at(0)).unwrap();
        // The 5-hour window resets at BASE + 10_000; $1 of cost after the reset.
        add_run(&conn, 10_000, 10_100, 1.0);
        let e = current_usage(
            &conn,
            &cfg(false),
            at(10_100),
            ProbeMode::Off,
            &Fake::new(false),
        )
        .unwrap();
        let w = e.five_hour.unwrap();
        assert!(w.reset);
        assert_eq!(w.estimated_pct, Some(2.5));
        assert_eq!(w.reading_pct, Some(80.0));
        // The 7-day window has not reset.
        assert!(!e.seven_day.unwrap().reset);
    }

    #[test]
    fn unparseable_observed_at_is_an_error_naming_the_reading() {
        let conn = create_test_conn();
        record_reading(&conn, None, &event(0.1), at(0)).unwrap();
        conn.execute("UPDATE usage_readings SET observed_at = 'garbage'", [])
            .unwrap();
        let err = current_usage(
            &conn,
            &cfg(false),
            at(10),
            ProbeMode::Off,
            &Fake::new(false),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("garbage"), "{err}");
    }

    #[test]
    fn report_json_and_text_include_the_estimate() {
        let conn = create_test_conn();
        record_reading(&conn, Some("r1"), &event(0.14), at(0)).unwrap();
        let report = usage_report_with_estimate(
            &conn,
            &cfg(false),
            at(60),
            ProbeMode::Off,
            &Fake::new(false),
        )
        .unwrap();
        let v = serde_json::to_value(&report).unwrap();
        assert_eq!(v["reading"]["five_hour"]["used_percentage"], json!(14.0));
        assert_eq!(v["age_seconds"], json!(60));
        assert_eq!(v["estimate"]["five_hour"]["k"], json!(2.5));
        assert_eq!(v["estimate"]["five_hour"]["k_source"], json!("fallback"));
        let text = render_usage_text(&report, at(60));
        assert!(text.contains("estimate 14%"), "{text}");
        assert!(text.contains("k 2.50 pts/$ fallback"), "{text}");
    }
}
