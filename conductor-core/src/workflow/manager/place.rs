//! Which pool a top-level run takes its places in, kept on its row from start to end (#4086).

use runkon_pool::PoolKey;
use rusqlite::{named_params, Connection, OptionalExtension};

use crate::error::Result;
use crate::queue::assignments::Runs;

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

/// The [`RunPlace`] of `run_id`; the default one when there is no such run.
pub fn get_run_place(conn: &Connection, run_id: &str) -> Result<RunPlace> {
    let stored: Option<(Option<String>, Option<String>)> = conn
        .query_row(
            "SELECT started_by, place_pool FROM workflow_runs WHERE id = :id",
            named_params! { ":id": run_id },
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let (started_by, pool) = stored.unwrap_or_default();
    Ok(RunPlace {
        started_by: started_by.and_then(|s| s.parse().ok()),
        pool: pool.map(PoolKey::new),
    })
}

/// Keep who started the run `run_id`, and its pool.
pub fn set_run_place(
    conn: &Connection,
    run_id: &str,
    started_by: Runs,
    pool: Option<&PoolKey>,
) -> Result<()> {
    conn.execute(
        "UPDATE workflow_runs SET started_by = :started_by, place_pool = :pool WHERE id = :id",
        named_params! {
            ":started_by": started_by.as_str(),
            ":pool": pool.map(PoolKey::as_str),
            ":id": run_id,
        },
    )?;
    Ok(())
}
