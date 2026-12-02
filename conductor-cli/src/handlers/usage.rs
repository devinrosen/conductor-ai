use anyhow::{bail, Result};
use chrono::Utc;
use conductor_core::config::Config;
use conductor_core::usage::{
    render_usage_text, usage_report_with_estimate, ClaudeProber, ProbeMode,
};
use rusqlite::Connection;

pub fn handle_usage(conn: &Connection, config: &Config, json: bool, refresh: bool) -> Result<()> {
    let now = Utc::now();
    let mode = if refresh {
        ProbeMode::Force
    } else {
        ProbeMode::Auto
    };
    let prober = ClaudeProber::from_config(config);
    let report = usage_report_with_estimate(conn, &config.usage, now, mode, &prober)?;
    if refresh {
        if let Some(err) = report
            .estimate
            .as_ref()
            .and_then(|e| e.probe_error.as_ref())
        {
            bail!("{err}");
        }
    }
    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        println!("{}", render_usage_text(&report, now));
    }
    Ok(())
}
