//! What conductor knows about a command that holds or waits for a pool place with
//! `conductor queue pool run` (#4808): its program, what it is for, and the run and step that
//! started it.
//!
//! runkon-pool keeps a process holder as an ID and a label, which is for people. This keeps the
//! rest in `queue_pool_commands`, by the holder's ID, for the pool list's `command`
//! ([`add_commands`]). [`super::pool_run::PoolLine`] writes the row each time it asks for a place
//! and deletes it when it leaves. [`forget_gone`] deletes the rows whose holder is in no pool, so
//! that a killed command leaves none for good: each command that polls runs it, and so does the
//! queue's runner.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};
use runkon_pool::{Holder, PoolStatus, PoolStore as _};
use rusqlite::{named_params, params, Connection};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::pool_run::PLACE_LEASE;
use super::store::Stores;
use crate::db::migrations::table_exists;
use crate::error::{ConductorError, Result};

const TABLE: &str = "queue_pool_commands";

/// A command that holds or waits for a pool place with `conductor queue pool run` (#4808). Its
/// arguments are never kept: one may be a secret.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct PoolCommand {
    /// The command's program without its directory and arguments, as the label shows it:
    /// `ui-test.sh`.
    pub program: String,
    /// What the command is for: its `--label`. `null` without one.
    pub purpose: Option<String>,
    /// The run whose step started it: the innermost run, as for a `run` holder. `null` outside a
    /// run.
    pub run_id: Option<String>,
    /// The step of that run that started it. `null` outside a run.
    pub step: Option<String>,
}

/// Keep `command` for the process holder `holder_id`, written at `now`. Written again, it replaces
/// what was there.
pub(crate) fn record(
    conn: &Connection,
    holder_id: &str,
    command: &PoolCommand,
    now: DateTime<Utc>,
) -> Result<()> {
    conn.prepare_cached(
        "INSERT INTO queue_pool_commands (holder_id, program, purpose, run_id, step, written_at)
         VALUES (:holder_id, :program, :purpose, :run_id, :step, :written_at)
         ON CONFLICT(holder_id) DO UPDATE SET
           program = excluded.program,
           purpose = excluded.purpose,
           run_id = excluded.run_id,
           step = excluded.step,
           written_at = excluded.written_at",
    )?
    .execute(named_params! {
        ":holder_id": holder_id,
        ":program": command.program,
        ":purpose": command.purpose,
        ":run_id": command.run_id,
        ":step": command.step,
        ":written_at": now.to_rfc3339(),
    })?;
    Ok(())
}

/// Delete the row of the holder `holder_id`, if there is one.
pub(crate) fn forget(conn: &Connection, holder_id: &str) -> Result<()> {
    conn.prepare_cached("DELETE FROM queue_pool_commands WHERE holder_id = ?1")?
        .execute(params![holder_id])?;
    Ok(())
}

/// Delete the rows whose holder has no place and no place in line in any of the pools'
/// `statuses` at `now`. Returns how many. A row written less than [`PLACE_LEASE`] ago stays: its
/// command may be about to ask for its first place.
pub(crate) fn forget_gone(
    conn: &Connection,
    statuses: &[PoolStatus],
    now: DateTime<Utc>,
) -> Result<usize> {
    let live: HashSet<&str> = statuses
        .iter()
        .flat_map(|status| {
            let places = status.places.iter().map(|place| &place.holder);
            places.chain(status.waiters.iter().map(|waiter| &waiter.holder))
        })
        .filter(|holder| holder.is_process())
        .map(Holder::id)
        .collect();
    let rows: Vec<(String, String)> = conn
        .prepare_cached("SELECT holder_id, written_at FROM queue_pool_commands")?
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let mut forgotten = 0;
    for (holder_id, written_at) in rows {
        if live.contains(holder_id.as_str()) {
            continue;
        }
        // One that can't be read is as old as can be.
        let fresh = DateTime::parse_from_rfc3339(&written_at)
            .is_ok_and(|at| at.with_timezone(&Utc) > now - PLACE_LEASE);
        if fresh {
            continue;
        }
        forget(conn, &holder_id)?;
        forgotten += 1;
    }
    Ok(forgotten)
}

/// [`forget_gone`] with the pools of `conn`'s database at `now`: the queue runner's pass.
pub(crate) fn forget_gone_commands(conn: &Connection, now: DateTime<Utc>) -> Result<usize> {
    let statuses = Stores::on(conn)?.pools()?.status(now)?;
    forget_gone(conn, &statuses, now)
}

/// The rows of the holders `ids`, by holder ID. A holder without one isn't in the map. A database
/// from before the table (a server that reads it without migrating) has none.
pub fn commands_of(conn: &Connection, ids: &[&str]) -> Result<HashMap<String, PoolCommand>> {
    let mut found = HashMap::new();
    if ids.is_empty() || !table_exists(conn, TABLE)? {
        return Ok(found);
    }
    let ids = serde_json::json!(ids).to_string();
    let mut stmt = conn.prepare_cached(
        "SELECT c.holder_id, c.program, c.purpose, c.run_id, c.step
         FROM json_each(:ids) j CROSS JOIN queue_pool_commands c ON c.holder_id = j.value",
    )?;
    let rows = stmt.query_map(named_params! { ":ids": ids }, |row| {
        Ok((
            row.get::<_, String>(0)?,
            PoolCommand {
                program: row.get(1)?,
                purpose: row.get(2)?,
                run_id: row.get(3)?,
                step: row.get(4)?,
            },
        ))
    })?;
    for row in rows {
        let (holder_id, command) = row?;
        found.insert(holder_id, command);
    }
    Ok(found)
}

/// The rows of the commands among the holders and waiters of the pool list `list`, by holder ID
/// ([`commands_of`]). A request reads them once and gives them to each step that needs them
/// ([`apply_commands`], `pools::add_item_ids_with`), so the steps agree.
pub fn commands_in(conn: &Connection, list: &Value) -> Result<HashMap<String, PoolCommand>> {
    let ids: Vec<&str> = list
        .get("pools")
        .and_then(Value::as_array)
        .map(|pools| pools.as_slice())
        .unwrap_or_default()
        .iter()
        .flat_map(|pool| entries_of(pool))
        .filter_map(process_id)
        .collect();
    commands_of(conn, &ids)
}

/// [`apply_commands`] with the rows read now: see [`commands_in`].
pub fn add_commands(conn: &Connection, list: &mut Value) -> Result<()> {
    let commands = commands_in(conn, list)?;
    apply_commands(&commands, list)
}

/// Puts `command` on each holder and waiter of the pool list `list` (the JSON of `GET /api/pools`
/// and `queue pool list --json`) that is a command (`kind` is `process`): its [`PoolCommand`] from
/// `commands`, or `null` when nothing is known about it, such as a command an older conductor
/// started. A `run` or `queue_item` holder gets no `command`.
pub fn apply_commands(commands: &HashMap<String, PoolCommand>, list: &mut Value) -> Result<()> {
    let Some(pools) = list.get_mut("pools").and_then(Value::as_array_mut) else {
        return Ok(());
    };
    for pool in pools.iter_mut() {
        for side in ["holders", "waiters"] {
            let Some(entries) = pool.get_mut(side).and_then(Value::as_array_mut) else {
                continue;
            };
            for entry in entries {
                let Some(id) = process_id(entry).map(str::to_string) else {
                    continue;
                };
                let command = match commands.get(&id) {
                    Some(command) => serde_json::to_value(command).map_err(|e| {
                        ConductorError::Workflow(format!("the command {id} can't be shown: {e}"))
                    })?,
                    None => Value::Null,
                };
                if let Some(fields) = entry.as_object_mut() {
                    fields.insert("command".to_string(), command);
                }
            }
        }
    }
    Ok(())
}

/// Every holder and waiter entry of one pool of a pool list.
fn entries_of(pool: &Value) -> impl Iterator<Item = &Value> {
    ["holders", "waiters"]
        .into_iter()
        .filter_map(|side| pool.get(side).and_then(Value::as_array))
        .flatten()
}

/// The holder ID of a pool list entry whose holder is a process.
fn process_id(entry: &Value) -> Option<&str> {
    let holder = entry.get("holder")?;
    if holder.get("kind")?.as_str()? != "process" {
        return None;
    }
    holder.get("id")?.as_str()
}

#[cfg(test)]
mod tests;
