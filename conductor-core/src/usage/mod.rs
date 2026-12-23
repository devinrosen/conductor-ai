//! Claude usage-window readings (#3489).
//!
//! Every Claude agent run's stream-json carries `rate_limit_event` lines. This
//! module parses them into a [`UsageReading`], stores them in `usage_readings`
//! (the last reading per run plus at most one row per minute) and builds the
//! report shown by `conductor usage` and the `conductor_usage` MCP tool.

use std::io::BufRead;
use std::path::Path;

use chrono::{DateTime, Utc};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::Result;

pub mod admission;
pub mod estimate;
pub mod limit;
pub mod probe;
pub mod rate;
pub mod waiter;

pub use estimate::{
    current_usage, usage_report_with_estimate, ProbeMode, UsageEstimate, WindowEstimate,
};
pub use probe::{ClaudeProber, UsageProber};
pub use rate::{RateEstimate, RateSource};

/// SQL predicate on an `agent_runs` alias: true unless the row is some workflow
/// run's parent agent run. Those rows carry the workflow's total
/// (`LlmRunMetrics.total_cost_usd`), which its step agent runs already record,
/// so summing them counts the cost twice (more for nested workflows). Step
/// rows, plain runs and interactive take-over rows are all counted. Every query
/// that sums `agent_runs.cost_usd` as spend uses this one rule.
pub(crate) fn counted_agent_run(alias: &str) -> String {
    format!("NOT EXISTS (SELECT 1 FROM workflow_runs wr_x WHERE wr_x.parent_run_id = {alias}.id)")
}

/// Parse an RFC 3339 timestamp; `None` when it doesn't parse.
pub(crate) fn parse_time(s: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|d| d.with_timezone(&Utc))
}

/// The shared median ([`runkon_stats::median`], which takes whole numbers) of decimal values.
/// Each value goes in as the whole number that orders the same way (the bit pattern of
/// [`f64::total_cmp`]) and the median comes back out as that value unchanged, so nothing is
/// rounded and the rule (the lower middle one for an even count) stays runkon's. `None` when
/// there are no values.
fn middle_value(values: Vec<f64>) -> Option<f64> {
    // Flipping the low bits of a negative number's pattern makes whole-number order match
    // `f64::total_cmp`; flipping again gives the value back.
    fn order_key(bits: i64) -> i64 {
        bits ^ (((bits >> 63) as u64) >> 1) as i64
    }
    let mut keys: Vec<i64> = values
        .into_iter()
        .map(|v| order_key(v.to_bits() as i64))
        .collect();
    keys.sort_unstable();
    let key = runkon_stats::median(&keys)?;
    Some(f64::from_bits(order_key(key) as u64))
}

/// A reading less than this many seconds after a run's newest row updates that
/// row instead of adding one.
const THROTTLE_SECS: i64 = 60;

/// One usage window (5-hour or 7-day) as far as the event said.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct WindowReading {
    /// Fraction used, 0.0–1.0.
    pub utilization: Option<f64>,
    /// ISO 8601.
    pub resets_at: Option<String>,
    pub status: Option<String>,
}

impl WindowReading {
    fn is_empty(&self) -> bool {
        self.utilization.is_none() && self.resets_at.is_none() && self.status.is_none()
    }
}

/// A parsed `rate_limit_event`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct UsageReading {
    pub five_hour: WindowReading,
    pub seven_day: WindowReading,
    pub status: Option<String>,
    /// The `rate_limit_info` JSON.
    pub raw: String,
    /// The line's `written_at` (log replay); `None` for a live line.
    pub observed_at: Option<String>,
}

fn epoch_to_iso(v: &Value) -> Option<String> {
    let secs = v.as_i64().or_else(|| v.as_f64().map(|f| f as i64))?;
    DateTime::from_timestamp(secs, 0).map(|d| d.to_rfc3339())
}

fn str_field(v: &Value, key: &str) -> Option<String> {
    v.get(key).and_then(Value::as_str).map(str::to_string)
}

fn window_from(v: &Value) -> WindowReading {
    WindowReading {
        utilization: v.get("utilization").and_then(Value::as_f64),
        resets_at: v.get("resetsAt").and_then(epoch_to_iso),
        status: str_field(v, "status"),
    }
}

/// Parse a `rate_limit_event` stream value. Returns `None` for any other line.
pub fn parse_rate_limit_event(value: &Value) -> Option<UsageReading> {
    if value.get("type").and_then(Value::as_str) != Some("rate_limit_event") {
        return None;
    }
    let info = value.get("rate_limit_info")?;
    if !info.is_object() {
        return None;
    }

    let mut five_hour = WindowReading::default();
    let mut seven_day = WindowReading::default();
    if let Some(windows) = info.get("unifiedWindows").filter(|w| w.is_object()) {
        if let Some(w) = windows.get("five_hour") {
            five_hour = window_from(w);
        }
        if let Some(w) = windows.get("seven_day") {
            seven_day = window_from(w);
        }
    }
    // Older events (and a window `unifiedWindows` omits) carry the window named
    // by `rateLimitType` at the top level.
    match info.get("rateLimitType").and_then(Value::as_str) {
        Some("five_hour") if five_hour.is_empty() => five_hour = window_from(info),
        Some("seven_day") if seven_day.is_empty() => seven_day = window_from(info),
        _ => {}
    }

    Some(UsageReading {
        five_hour,
        seven_day,
        status: str_field(info, "status"),
        raw: info.to_string(),
        observed_at: str_field(value, "written_at"),
    })
}

/// Parse one stream/log line; cheap pre-check before JSON parsing.
pub fn parse_rate_limit_line(line: &str) -> Option<UsageReading> {
    if !line.contains("rate_limit_event") {
        return None;
    }
    parse_rate_limit_event(&serde_json::from_str::<Value>(line.trim()).ok()?)
}

/// The last reading in a stream-json agent log. Unreadable or invalid lines and
/// a missing file are skipped.
pub fn last_reading_in_log(path: &Path) -> Option<UsageReading> {
    let file = std::fs::File::open(path).ok()?;
    let mut last = None;
    for line in std::io::BufReader::new(file).lines() {
        let Ok(line) = line else { continue };
        if let Some(r) = parse_rate_limit_line(&line) {
            last = Some(r);
        }
    }
    last
}

/// Record a reading for `agent_run_id`. If the run's newest row is less than 60 s
/// older than this reading, that row is updated in place (a missing value in a
/// partial reading keeps the old one); otherwise a new row is added. So a run
/// keeps its last reading plus at most one row per minute, with no in-memory
/// state to lose if the process is killed.
pub fn record_reading(
    conn: &Connection,
    agent_run_id: Option<&str>,
    reading: &UsageReading,
    now: DateTime<Utc>,
) -> Result<()> {
    let observed = reading
        .observed_at
        .as_deref()
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|d| d.with_timezone(&Utc))
        .unwrap_or(now);
    let observed_at = observed.to_rfc3339();

    let newest: Option<(String, String)> = match agent_run_id {
        Some(run_id) => conn
            .query_row(
                "SELECT id, observed_at FROM usage_readings WHERE agent_run_id = ?1 \
                 ORDER BY observed_at DESC, id DESC LIMIT 1",
                [run_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?,
        None => None,
    };
    let recent_id = newest.and_then(|(id, at)| {
        let prev = DateTime::parse_from_rfc3339(&at).ok()?.with_timezone(&Utc);
        let gap = (observed - prev).num_seconds();
        (0..THROTTLE_SECS).contains(&gap).then_some(id)
    });

    if let Some(id) = recent_id {
        conn.execute(
            "UPDATE usage_readings SET observed_at = ?1, status = ?2, raw = ?3, \
             five_hour_utilization = COALESCE(?4, five_hour_utilization), \
             five_hour_resets_at = COALESCE(?5, five_hour_resets_at), \
             seven_day_utilization = COALESCE(?6, seven_day_utilization), \
             seven_day_resets_at = COALESCE(?7, seven_day_resets_at) \
             WHERE id = ?8",
            params![
                observed_at,
                reading.status,
                reading.raw,
                reading.five_hour.utilization,
                reading.five_hour.resets_at,
                reading.seven_day.utilization,
                reading.seven_day.resets_at,
                id
            ],
        )?;
    } else {
        conn.execute(
            "INSERT INTO usage_readings (id, observed_at, agent_run_id, five_hour_utilization, \
             five_hour_resets_at, seven_day_utilization, seven_day_resets_at, status, raw) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                crate::new_id(),
                observed_at,
                agent_run_id,
                reading.five_hour.utilization,
                reading.five_hour.resets_at,
                reading.seven_day.utilization,
                reading.seven_day.resets_at,
                reading.status,
                reading.raw
            ],
        )?;
    }
    Ok(())
}

/// Record the reading in `value` if it is a `rate_limit_event`. Returns whether
/// one was recorded.
pub fn observe_stream_value(
    conn: &Connection,
    agent_run_id: &str,
    value: &Value,
    now: DateTime<Utc>,
) -> Result<bool> {
    match parse_rate_limit_event(value) {
        Some(r) => {
            record_reading(conn, Some(agent_run_id), &r, now)?;
            Ok(true)
        }
        None => Ok(false),
    }
}

/// A stored window, with the percentage derived for output.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StoredWindow {
    pub utilization: Option<f64>,
    pub used_percentage: Option<f64>,
    pub resets_at: Option<String>,
}

impl StoredWindow {
    fn new(utilization: Option<f64>, resets_at: Option<String>) -> Self {
        Self {
            utilization,
            used_percentage: utilization.map(|u| (u * 1000.0).round() / 10.0),
            resets_at,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StoredUsageReading {
    pub id: String,
    pub observed_at: String,
    pub agent_run_id: Option<String>,
    pub status: Option<String>,
    pub five_hour: StoredWindow,
    pub seven_day: StoredWindow,
}

fn row_to_reading(r: &rusqlite::Row<'_>) -> rusqlite::Result<StoredUsageReading> {
    Ok(StoredUsageReading {
        id: r.get(0)?,
        observed_at: r.get(1)?,
        agent_run_id: r.get(2)?,
        status: r.get(3)?,
        five_hour: StoredWindow::new(r.get(4)?, r.get(5)?),
        seven_day: StoredWindow::new(r.get(6)?, r.get(7)?),
    })
}

const READING_COLUMNS: &str = "id, observed_at, agent_run_id, status, five_hour_utilization, \
     five_hour_resets_at, seven_day_utilization, seven_day_resets_at";

/// The newest reading across all runs.
pub fn latest_reading(conn: &Connection) -> Result<Option<StoredUsageReading>> {
    Ok(conn
        .query_row(
            &format!(
                "SELECT {READING_COLUMNS} FROM usage_readings \
                 ORDER BY observed_at DESC, id DESC LIMIT 1"
            ),
            [],
            row_to_reading,
        )
        .optional()?)
}

/// Readings observed at or after `since` (RFC 3339), oldest first.
pub fn readings_since(conn: &Connection, since: &str) -> Result<Vec<StoredUsageReading>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {READING_COLUMNS} FROM usage_readings WHERE observed_at >= ?1 \
         ORDER BY observed_at ASC, id ASC"
    ))?;
    let rows = stmt
        .query_map([since], row_to_reading)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// What `conductor usage` and `conductor_usage` report.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsageReport {
    pub reading: Option<StoredUsageReading>,
    pub age_seconds: Option<i64>,
    /// Estimate of the current usage (#3490); absent from plain readings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimate: Option<UsageEstimate>,
}

pub fn usage_report(conn: &Connection, now: DateTime<Utc>) -> Result<UsageReport> {
    let reading = latest_reading(conn)?;
    let age_seconds = reading
        .as_ref()
        .and_then(|r| DateTime::parse_from_rfc3339(&r.observed_at).ok())
        .map(|d| (now - d.with_timezone(&Utc)).num_seconds().max(0));
    Ok(UsageReport {
        reading,
        age_seconds,
        estimate: None,
    })
}

/// `5h55m`, `23m05s` or `42s`.
pub(crate) fn fmt_duration(secs: i64) -> String {
    let secs = secs.max(0);
    let (h, m, s) = (secs / 3600, (secs % 3600) / 60, secs % 60);
    if h > 0 {
        format!("{h}h{m:02}m")
    } else if m > 0 {
        format!("{m}m{s:02}s")
    } else {
        format!("{s}s")
    }
}

fn render_window(label: &str, w: &StoredWindow, now: DateTime<Utc>) -> String {
    let pct = w
        .used_percentage
        .map(|p| format!("{p}%"))
        .unwrap_or_else(|| "unknown".to_string());
    let resets = match w
        .resets_at
        .as_deref()
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
    {
        Some(d) => {
            let local = d
                .with_timezone(&chrono::Local)
                .format("%Y-%m-%d %H:%M local");
            let left = (d.with_timezone(&Utc) - now).num_seconds();
            if left >= 0 {
                format!("resets {local}, in {}", fmt_duration(left))
            } else {
                format!("reset {local}, {} ago", fmt_duration(-left))
            }
        }
        None => "resets unknown".to_string(),
    };
    format!("{label}: {pct} ({resets})")
}

/// Human-readable form of a [`UsageReport`].
pub fn render_usage_text(report: &UsageReport, now: DateTime<Utc>) -> String {
    let Some(r) = &report.reading else {
        let mut text = "No usage readings recorded yet.".to_string();
        if let Some(err) = report
            .estimate
            .as_ref()
            .and_then(|e| e.probe_error.as_ref())
        {
            text.push_str(&format!("\nprobe failed: {err}"));
        }
        return text;
    };
    let age = report
        .age_seconds
        .map(|a| format!("{} ago", fmt_duration(a)))
        .unwrap_or_else(|| "at an unknown time".to_string());
    let by = r
        .agent_run_id
        .as_deref()
        .map(|id| format!(" by agent run {id}"))
        .unwrap_or_default();
    let mut out = render_window("5-hour", &r.five_hour, now);
    if let Some(w) = report.estimate.as_ref().and_then(|e| e.five_hour.as_ref()) {
        out.push('\n');
        out.push_str(&estimate::render_estimate_line(w));
    }
    out.push('\n');
    out.push_str(&render_window("7-day", &r.seven_day, now));
    if let Some(w) = report.estimate.as_ref().and_then(|e| e.seven_day.as_ref()) {
        out.push('\n');
        out.push_str(&estimate::render_estimate_line(w));
    }
    out.push_str(&format!("\nobserved {age}{by}"));
    if let Some(e) = &report.estimate {
        if e.probed {
            out.push_str("\nprobed just now");
        }
        if let Some(err) = &e.probe_error {
            out.push_str(&format!("\nprobe failed: {err}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    #[test]
    fn middle_value_is_the_shared_median_without_rounding() {
        assert_eq!(super::middle_value(vec![]), None);
        assert_eq!(super::middle_value(vec![0.3]), Some(0.3));
        assert_eq!(super::middle_value(vec![0.9, 0.1, 0.5]), Some(0.5));
        assert_eq!(super::middle_value(vec![0.4, 0.1, 0.3, 0.2]), Some(0.2));
        assert_eq!(super::middle_value(vec![-1.5, 2.5, -0.5]), Some(-0.5));
    }

    use super::*;
    use crate::test_helpers::create_test_conn_fk_off as create_test_conn;
    use serde_json::json;

    fn full_event(five: f64, seven: f64) -> Value {
        json!({"type":"rate_limit_event","rate_limit_info":{
            "status":"allowed","resetsAt":1796227800,"rateLimitType":"five_hour",
            "unifiedWindows":{
                "five_hour":{"utilization":five,"resetsAt":1796227800,"status":"allowed"},
                "seven_day":{"utilization":seven,"resetsAt":1796248800,"status":"allowed"}}}})
    }

    fn at(secs: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(1_796_200_000 + secs, 0).unwrap()
    }

    fn count(conn: &Connection) -> i64 {
        conn.query_row("SELECT COUNT(*) FROM usage_readings", [], |r| r.get(0))
            .unwrap()
    }

    #[test]
    fn parses_unified_windows() {
        let r = parse_rate_limit_event(&full_event(0.14, 0.34)).unwrap();
        assert_eq!(r.five_hour.utilization, Some(0.14));
        assert_eq!(r.seven_day.utilization, Some(0.34));
        assert_eq!(
            r.five_hour.resets_at.as_deref(),
            Some(
                &*DateTime::from_timestamp(1796227800, 0)
                    .unwrap()
                    .to_rfc3339()
            )
        );
        assert_eq!(r.seven_day.status.as_deref(), Some("allowed"));
        assert_eq!(r.status.as_deref(), Some("allowed"));
    }

    #[test]
    fn parses_old_format_for_named_window() {
        let v = json!({"type":"rate_limit_event","rate_limit_info":{
            "status":"allowed_warning","rateLimitType":"five_hour","utilization":0.9,"resetsAt":1796227800}});
        let r = parse_rate_limit_event(&v).unwrap();
        assert_eq!(r.five_hour.utilization, Some(0.9));
        assert!(r.five_hour.resets_at.is_some());
        assert!(r.seven_day.is_empty());
    }

    #[test]
    fn old_format_status_only_and_other_types() {
        let v = json!({"type":"rate_limit_event","rate_limit_info":{"status":"allowed"}});
        let r = parse_rate_limit_event(&v).unwrap();
        assert!(r.five_hour.is_empty() && r.seven_day.is_empty());
        let v = json!({"type":"rate_limit_event","rate_limit_info":{
            "status":"allowed","rateLimitType":"seven_day_opus","utilization":0.5,"resetsAt":1796227800}});
        let r = parse_rate_limit_event(&v).unwrap();
        assert!(r.five_hour.is_empty() && r.seven_day.is_empty());
    }

    #[test]
    fn non_events_and_wrong_types() {
        assert!(parse_rate_limit_event(&json!({"type":"assistant"})).is_none());
        assert!(parse_rate_limit_line("not json rate_limit_event").is_none());
        assert!(parse_rate_limit_line(r#"{"type":"result"}"#).is_none());
        let v = json!({"type":"rate_limit_event","rate_limit_info":{
            "status":5,"unifiedWindows":{"five_hour":{"utilization":"x","resetsAt":"y"}}}});
        let r = parse_rate_limit_event(&v).unwrap();
        assert!(r.five_hour.is_empty());
        assert_eq!(r.status, None);
    }

    #[test]
    fn log_scan_returns_last_reading() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("run.log");
        let lines = [
            json!({"type":"assistant"}).to_string(),
            full_event(0.1, 0.2).to_string(),
            "garbage".to_string(),
            full_event(0.3, 0.4).to_string(),
            json!({"type":"result","result":"ok"}).to_string(),
        ];
        std::fs::write(&p, lines.join("\n")).unwrap();
        let r = last_reading_in_log(&p).unwrap();
        assert_eq!(r.five_hour.utilization, Some(0.3));
        assert_eq!(r.seven_day.utilization, Some(0.4));
        assert!(last_reading_in_log(&dir.path().join("missing.log")).is_none());
    }

    #[test]
    fn log_scan_old_format_only() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("old.log");
        std::fs::write(
            &p,
            r#"{"type":"rate_limit_event","rate_limit_info":{"status":"allowed","rateLimitType":"five_hour","resetsAt":1796227800}}"#,
        )
        .unwrap();
        let r = last_reading_in_log(&p).unwrap();
        assert!(r.five_hour.resets_at.is_some());
        assert_eq!(r.five_hour.utilization, None);
    }

    #[test]
    fn throttle_updates_within_a_minute() {
        let conn = create_test_conn();
        let a = parse_rate_limit_event(&full_event(0.1, 0.2)).unwrap();
        let b = parse_rate_limit_event(&full_event(0.3, 0.4)).unwrap();
        record_reading(&conn, Some("r1"), &a, at(0)).unwrap();
        record_reading(&conn, Some("r1"), &b, at(10)).unwrap();
        assert_eq!(count(&conn), 1);
        let l = latest_reading(&conn).unwrap().unwrap();
        assert_eq!(l.five_hour.utilization, Some(0.3));
        assert_eq!(l.seven_day.utilization, Some(0.4));
    }

    #[test]
    fn throttle_inserts_after_a_minute_and_per_run() {
        let conn = create_test_conn();
        let a = parse_rate_limit_event(&full_event(0.1, 0.2)).unwrap();
        record_reading(&conn, Some("r1"), &a, at(0)).unwrap();
        record_reading(&conn, Some("r1"), &a, at(70)).unwrap();
        assert_eq!(count(&conn), 2);
        record_reading(&conn, Some("r2"), &a, at(71)).unwrap();
        assert_eq!(count(&conn), 3);
    }

    #[test]
    fn partial_reading_keeps_full_values() {
        let conn = create_test_conn();
        let full = parse_rate_limit_event(&full_event(0.1, 0.2)).unwrap();
        let partial = parse_rate_limit_event(&json!({"type":"rate_limit_event",
            "rate_limit_info":{"status":"allowed_warning"}}))
        .unwrap();
        record_reading(&conn, Some("r1"), &full, at(0)).unwrap();
        record_reading(&conn, Some("r1"), &partial, at(5)).unwrap();
        assert_eq!(count(&conn), 1);
        let l = latest_reading(&conn).unwrap().unwrap();
        assert_eq!(l.five_hour.utilization, Some(0.1));
        assert_eq!(l.status.as_deref(), Some("allowed_warning"));
    }

    #[test]
    fn observe_stream_value_leaves_last_unified_windows() {
        let conn = create_test_conn();
        for (i, (f, s)) in [(0.1, 0.2), (0.5, 0.6), (0.7, 0.8)].iter().enumerate() {
            let recorded =
                observe_stream_value(&conn, "r1", &full_event(*f, *s), at(i as i64 * 5)).unwrap();
            assert!(recorded);
        }
        assert!(!observe_stream_value(&conn, "r1", &json!({"type":"assistant"}), at(20)).unwrap());
        let l = latest_reading(&conn).unwrap().unwrap();
        assert_eq!(l.five_hour.utilization, Some(0.7));
        assert_eq!(l.seven_day.utilization, Some(0.8));
        assert_eq!(l.agent_run_id.as_deref(), Some("r1"));
    }

    #[test]
    fn report_empty_and_populated() {
        let conn = create_test_conn();
        let empty = usage_report(&conn, at(0)).unwrap();
        assert_eq!(
            serde_json::to_value(&empty).unwrap(),
            json!({"reading": null, "age_seconds": null})
        );
        assert_eq!(
            render_usage_text(&empty, at(0)),
            "No usage readings recorded yet."
        );

        let a = parse_rate_limit_event(&full_event(0.14, 0.34)).unwrap();
        record_reading(&conn, Some("r1"), &a, at(0)).unwrap();
        let report = usage_report(&conn, at(75)).unwrap();
        assert_eq!(report.age_seconds, Some(75));
        let v = serde_json::to_value(&report).unwrap();
        assert_eq!(v["reading"]["five_hour"]["used_percentage"], json!(14.0));
        assert_eq!(v["reading"]["seven_day"]["used_percentage"], json!(34.0));
        assert!(v["reading"]["five_hour"]["resets_at"].is_string());
        assert!(v["reading"].get("raw").is_none());
        let text = render_usage_text(&report, at(75));
        assert!(text.contains("5-hour: 14%"), "{text}");
        assert!(
            text.contains("observed 1m15s ago by agent run r1"),
            "{text}"
        );
    }
}
