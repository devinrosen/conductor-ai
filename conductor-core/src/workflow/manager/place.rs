//! Which pool a top-level run takes its places in, kept on its row from start to end (#4086).

use runkon_pool::PoolKey;
use rusqlite::{named_params, Connection, OptionalExtension};

use crate::error::Result;
use crate::queue::assignments::{Runs, NO_POOL};

/// The `_conductor_meta` key that holds the ID of the first run started outside the queue whose
/// script steps take their pools' places (#4416). A run with a lower ID was created before the
/// upgrade, and its script steps take none, also when it is resumed. Run IDs are ULIDs, so they
/// sort by the time they were made.
pub const OUTSIDE_SCRIPT_PLACES_SINCE: &str = "outside_script_places_since";

/// What a run's row says about its places.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RunPlace {
    /// Who started it. `None` for a child run, a dry run, and a run from before this was kept.
    pub started_by: Option<Runs>,
    /// The pool it takes its places in; `None` for no pool, or for one that wasn't kept.
    pub pool: Option<PoolKey>,
}

impl RunPlace {
    pub fn is_outside(&self) -> bool {
        self.started_by == Some(Runs::Outside)
    }
}

fn stored_place(conn: &Connection, run_id: &str) -> Result<(Option<String>, Option<String>)> {
    let stored: Option<(Option<String>, Option<String>)> = conn
        .query_row(
            "SELECT started_by, place_pool FROM workflow_runs WHERE id = :id",
            named_params! { ":id": run_id },
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    Ok(stored.unwrap_or_default())
}

/// The [`RunPlace`] of `run_id`; the default one when there is no such run. A run assigned to
/// `none` ([`set_outside_run_without_pool`]) has no pool.
pub fn get_run_place(conn: &Connection, run_id: &str) -> Result<RunPlace> {
    let (started_by, pool) = stored_place(conn, run_id)?;
    Ok(run_place_of(started_by, pool))
}

/// [`get_run_place`] of each of `run_ids`, by run ID, in one query however many there are
/// (#4666). A run that doesn't exist isn't in the map: its place is the default one.
pub(crate) fn get_run_places(
    conn: &Connection,
    run_ids: &[&str],
) -> Result<std::collections::HashMap<String, RunPlace>> {
    let ids = crate::db::unique_ids(run_ids.iter().copied());
    let rows: Vec<(String, Option<String>, Option<String>)> = crate::db::query_by_ids(
        conn,
        "SELECT id, started_by, place_pool FROM workflow_runs \
         WHERE id IN (SELECT value FROM json_each(:ids))",
        &ids,
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    Ok(rows
        .into_iter()
        .map(|(id, started_by, pool)| (id, run_place_of(started_by, pool)))
        .collect())
}

/// The [`RunPlace`] of a run whose row has `started_by` and `place_pool`.
pub(crate) fn run_place_of(started_by: Option<String>, pool: Option<String>) -> RunPlace {
    RunPlace {
        started_by: started_by.and_then(|s| s.parse().ok()),
        pool: pool.filter(|pool| pool != NO_POOL).map(PoolKey::new),
    }
}

/// Keep who started the run `run_id`, and its pool.
pub fn set_run_place(
    conn: &Connection,
    run_id: &str,
    started_by: Runs,
    pool: Option<&PoolKey>,
) -> Result<()> {
    write_place(conn, run_id, started_by, pool.map(PoolKey::as_str))
}

/// Keep that the run `run_id` was started outside the queue by a workflow assigned to `none`: it
/// takes no place, for its agent steps or its script steps.
pub fn set_outside_run_without_pool(conn: &Connection, run_id: &str) -> Result<()> {
    write_place(conn, run_id, Runs::Outside, Some(NO_POOL))
}

fn write_place(
    conn: &Connection,
    run_id: &str,
    started_by: Runs,
    pool: Option<&str>,
) -> Result<()> {
    conn.execute(
        "UPDATE workflow_runs SET started_by = :started_by, place_pool = :pool WHERE id = :id",
        named_params! {
            ":started_by": started_by.as_str(),
            ":pool": pool,
            ":id": run_id,
        },
    )?;
    Ok(())
}

/// Keep that the runs started outside the queue from `run_id` on take places for their script
/// steps ([`OUTSIDE_SCRIPT_PLACES_SINCE`]). Only the first call writes it.
pub fn mark_script_places_since(conn: &Connection, run_id: &str) -> Result<()> {
    conn.execute(
        "INSERT OR IGNORE INTO _conductor_meta (key, value) VALUES (:key, :id)",
        named_params! { ":key": OUTSIDE_SCRIPT_PLACES_SINCE, ":id": run_id },
    )?;
    Ok(())
}

/// Whether the script steps of the root run `root_run_id` take their pools' places, as the same
/// steps of a queued run do (#4416). A run started outside the queue does, unless it is assigned
/// to `none` or was created before the upgrade ([`OUTSIDE_SCRIPT_PLACES_SINCE`]). This is about
/// runs outside the queue: it is false for a queued run, which always takes them.
pub fn takes_script_places(conn: &Connection, root_run_id: &str) -> Result<bool> {
    let (started_by, pool) = stored_place(conn, root_run_id)?;
    if started_by.as_deref() != Some(Runs::Outside.as_str()) || pool.as_deref() == Some(NO_POOL) {
        return Ok(false);
    }
    let since: Option<String> = conn
        .query_row(
            "SELECT value FROM _conductor_meta WHERE key = :key",
            named_params! { ":key": OUTSIDE_SCRIPT_PLACES_SINCE },
            |r| r.get(0),
        )
        .optional()?;
    Ok(since.is_some_and(|since| root_run_id >= since.as_str()))
}
