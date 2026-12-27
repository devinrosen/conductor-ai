//! The per-item reading of the merged items and of the gate answers' roots from before #4493,
//! kept so that tests can show the batched reading gives the same recap.

use super::*;
use rusqlite::OptionalExtension;

use crate::workflow::{run_figures::current_figures_sql, run_stats};

/// [`queue_recap`] with the per-item reading from before #4493: one query for each merged item's
/// merge run end and each of its runs' costs, and one for each old gate answer's root. Kept so
/// that tests can show the answer is unchanged.
pub fn queue_recap_before(
    conn: &Connection,
    config: &Config,
    since: DateTime<Utc>,
    repo_slug: Option<&str>,
    now: DateTime<Utc>,
) -> Result<QueueRecap> {
    let reading = Reading {
        merged: merged_items,
        roots: roots_one_by_one,
    };
    recap_with(conn, config, since, repo_slug, now, reading)
}

/// The root of each of `run_ids`, one query for each.
fn roots_one_by_one(conn: &Connection, run_ids: &[String]) -> Result<HashMap<String, String>> {
    let mut roots = HashMap::new();
    for run_id in run_ids {
        roots.insert(run_id.clone(), crate::waits::root_run_id(conn, run_id)?);
    }
    Ok(roots)
}

/// The items of `rows` whose merge ended in the window, oldest first.
fn merged_items(
    conn: &Connection,
    rows: &[Row],
    in_window: &dyn Fn(DateTime<Utc>) -> bool,
) -> Result<Vec<RecapMerge>> {
    let mut merged = Vec::new();
    for row in rows {
        let item = &row.view;
        if item.state != QueueState::Merged {
            continue;
        }
        let Some(at) = merged_at(conn, item)? else {
            continue; // logged by `merged_at`
        };
        if !in_window(at) {
            continue;
        }
        let cost = |run: &Option<String>| run.as_deref().map(|id| run_cost(conn, id)).transpose();
        let ticket_run = cost(&item.workflow_run_id)?;
        let prepare_run = cost(&item.prepare_run_id)?;
        let merge_run = cost(&item.merge_run_id)?;
        let total = crate::workflow::run_stats::round_cost(
            [ticket_run, prepare_run, merge_run]
                .into_iter()
                .flatten()
                .sum(),
        );
        merged.push((
            at,
            RecapMerge {
                item_id: item.id.clone(),
                repo: item.repo_slug.clone(),
                ticket: item.ticket_source_id.clone(),
                title: item.ticket_title.clone(),
                pr_number: item.pr_number,
                merged_at: at.to_rfc3339(),
                ticket_run_cost_usd: ticket_run.map(round_cents),
                prepare_run_cost_usd: prepare_run.map(round_cents),
                merge_run_cost_usd: merge_run.map(round_cents),
                cost_usd: round_cents(total),
            },
        ));
    }
    merged.sort_by(|a, b| (a.0, &a.1.item_id).cmp(&(b.0, &b.1.item_id)));
    Ok(merged.into_iter().map(|(_, m)| m).collect())
}

/// When the merged `item` merged: the end of its merge run when that completed, as `queue
/// milestone-report` has it; else the item's last change.
fn merged_at(conn: &Connection, item: &QueueItem) -> Result<Option<DateTime<Utc>>> {
    if let Some(run_id) = item.merge_run_id.as_deref() {
        let ended: Vec<(String, Option<String>)> = query_collect(
            conn,
            "SELECT status, ended_at FROM workflow_runs WHERE id = :id",
            named_params! { ":id": run_id },
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let completed = ended.into_iter().find(|(status, _)| status == "completed");
        if let Some(at) = completed.and_then(|(_, ended)| ended.as_deref().and_then(parse_time)) {
            return Ok(Some(at));
        }
    }
    Ok(parse_time_or_warn(
        &item.updated_at,
        "the merge time of queue item",
        &item.id,
    ))
}

/// The run-tree cost of `run_id` from before #4493: one query for the stored figure, a run that
/// no longer exists costing 0.
fn run_cost(conn: &Connection, run_id: &str) -> Result<f64> {
    let stored: Option<(bool, Option<f64>)> = conn
        .query_row(
            &format!(
                "SELECT {current}, tree_cost_usd FROM workflow_runs WHERE id = :id",
                current = current_figures_sql()
            ),
            named_params! { ":id": run_id },
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    match stored {
        None => Ok(0.0),
        Some((true, Some(cost))) => Ok(cost),
        Some(_) => Ok(run_stats::tree_cost(conn, run_id)?.unwrap_or(0.0)),
    }
}
