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

/// `conductor usage check <workflow> [--repo <slug>] [--json]`: the decision
/// `workflow run` would make, through the same [`decide`]. Exits 0 whether or not
/// the run would be admitted; read `admitted`.
pub fn handle_usage_check(
    conn: &Connection,
    config: &Config,
    workflow: &str,
    repo: Option<&str>,
    json: bool,
) -> Result<()> {
    use conductor_core::repo::RepoManager;
    use conductor_core::usage::admission::{decide, workflow_has_agent_steps, AdmissionRequest};

    let (repo_id, has_agent_steps) = match repo {
        Some(slug) => {
            let r = RepoManager::new(conn, config).get_by_slug(slug)?;
            let def = conductor_core::workflow::load_def_by_name(
                &r.local_path,
                &r.local_path,
                workflow,
            )?;
            let agents = workflow_has_agent_steps(&def, &r.local_path, &r.local_path);
            (Some(r.id), agents)
        }
        // Without a repo the definition can't be found: assume it uses agents.
        None => (None, true),
    };
    let req = AdmissionRequest {
        workflow_name: workflow,
        repo_id: repo_id.as_deref(),
        has_agent_steps,
        force: false,
    };
    let prober = ClaudeProber::from_config(config);
    let decision = decide(conn, config, &req, Utc::now(), ProbeMode::Auto, &prober)?;
    if json {
        println!("{}", serde_json::to_string_pretty(&decision)?);
        return Ok(());
    }
    println!(
        "{}: {}",
        if decision.admitted {
            "admitted"
        } else {
            "refused"
        },
        decision.message
    );
    println!(
        "  run size: ${:.2}, {} min ({:?}, {} runs)",
        decision.size.cost_usd,
        decision.size.duration_secs / 60,
        decision.size.source,
        decision.size.samples
    );
    for (label, w) in [("5-hour", &decision.five_hour), ("7-day", &decision.seven_day)] {
        if let Some(w) = w {
            println!(
                "  {label}: ~{}% now, +{} points = {}% (threshold {}%){}",
                w.estimated_pct,
                w.projected_points,
                w.projected_pct,
                w.threshold_pct,
                w.resets_at_local
                    .as_ref()
                    .map(|r| format!(", resets {r}"))
                    .unwrap_or_default()
            );
        }
    }
    Ok(())
}
