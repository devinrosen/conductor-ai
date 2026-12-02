use anyhow::Result;
use chrono::Utc;
use conductor_core::usage::{render_usage_text, usage_report};
use rusqlite::Connection;

pub fn handle_usage(conn: &Connection, json: bool) -> Result<()> {
    let now = Utc::now();
    let report = usage_report(conn, now)?;
    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        println!("{}", render_usage_text(&report, now));
    }
    Ok(())
}
