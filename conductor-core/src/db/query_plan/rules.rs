//! Which query plans fail the check.

use rusqlite::Connection;

use super::sql::{self, TableNames};
use crate::db::migrations;
use crate::error::{ConductorError, Result};

/// The tables that grow with every run, so that reading one of them whole gets slower for ever.
pub(super) const BIG_TABLES: [&str; 4] = [
    "workflow_runs",
    "workflow_run_steps",
    "agent_runs",
    "agent_run_events",
];

/// Columns with few different values: an index on one of them can still match most of the table.
const BROAD_COLUMNS: [&str; 4] = ["status", "gate_type", "runtime", "workflow_name"];

/// The columns that hold the ids of a row of `table` or of its run.
fn id_columns(table: &str) -> &'static [&'static str] {
    match table {
        "workflow_run_steps" => &["id", "workflow_run_id"],
        "agent_run_events" => &["id", "run_id"],
        _ => &["id"],
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Reason {
    /// The plan reads the whole table, or a whole index of it.
    FullRead,
    /// The plan searches by broad columns only, although the statement gives ids.
    BroadSearch,
    /// SQLite can't explain the statement; holds its message.
    NotExplained(String),
}

/// Why a statement fails.
#[derive(Debug, Clone)]
pub(super) struct Problem {
    pub table: &'static str,
    pub reason: Reason,
    pub plan: Vec<String>,
    /// The explained text, which can differ from the recorded one in the length of an `IN` list.
    pub sql: String,
}

pub(super) enum Outcome {
    Passes,
    Fails(Problem),
    /// SQLite can't explain it, and it names no big table.
    Skipped,
}

/// How a plan reads one big table once.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Access {
    Full,
    Broad,
    ById,
    Other,
}

/// Explains statements on empty in-memory databases that the migrations made. They have no
/// statistics, as real databases have none, and no recorder.
pub(super) struct Planner {
    conn: Connection,
    /// For each big table, a database without that table's indexes that start with a broad
    /// column. Its plan shows whether a statement gives ids to search by instead.
    without_broad: Vec<(&'static str, Connection)>,
}

impl Planner {
    pub fn new() -> Result<Self> {
        let conn = migrated()?;
        let mut without_broad = Vec::new();
        for table in BIG_TABLES {
            let conn = migrated()?;
            drop_broad_indexes(&conn, table)?;
            without_broad.push((table, conn));
        }
        Ok(Self {
            conn,
            without_broad,
        })
    }

    /// Check the recorded text `sql` and its variants; the first bad one decides.
    pub fn check(&self, sql: &str) -> Outcome {
        let tokens = sql::tokenize(sql);
        let names = sql::table_names(&tokens);
        for variant in sql::variants(sql, &tokens) {
            match self.problem(&variant, &names) {
                Ok(None) => {}
                Ok(Some(problem)) => return Outcome::Fails(problem),
                Err(e) => {
                    let named = BIG_TABLES
                        .into_iter()
                        .find(|table| sql::names_any(&tokens, &[*table]));
                    return match named {
                        None => Outcome::Skipped,
                        Some(table) => Outcome::Fails(Problem {
                            table,
                            reason: Reason::NotExplained(e.to_string()),
                            plan: Vec::new(),
                            sql: variant,
                        }),
                    };
                }
            }
        }
        Outcome::Passes
    }

    fn problem(&self, sql: &str, names: &TableNames) -> rusqlite::Result<Option<Problem>> {
        let plan = explain(&self.conn, sql)?;
        let before = accesses(&plan, names);
        let problem = |table, reason| Problem {
            table,
            reason,
            plan: plan.clone(),
            sql: sql.to_owned(),
        };
        if let Some((table, _)) = before.iter().find(|(_, a)| *a == Access::Full) {
            return Ok(Some(problem(*table, Reason::FullRead)));
        }
        for (table, conn) in &self.without_broad {
            if !before.contains(&(*table, Access::Broad)) {
                continue;
            }
            let after = accesses(&explain(conn, sql)?, names);
            // Ids that only come from another table's broad search don't count: that plan reads
            // the other table as broadly, so it has as many weak reads.
            if count(&after, (*table, Access::ById)) > count(&before, (*table, Access::ById))
                && weak_reads(&after) < weak_reads(&before)
            {
                return Ok(Some(problem(*table, Reason::BroadSearch)));
            }
        }
        Ok(None)
    }
}

fn migrated() -> Result<Connection> {
    let conn = Connection::open_in_memory()?;
    migrations::run(&conn)?;
    let has_statistics: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE name = 'sqlite_stat1')",
        [],
        |r| r.get(0),
    )?;
    if has_statistics {
        return Err(ConductorError::InvalidInput(
            "the migrations made statistics (sqlite_stat1), which real databases don't have".into(),
        ));
    }
    Ok(conn)
}

fn drop_broad_indexes(conn: &Connection, table: &str) -> Result<()> {
    let indexes: Vec<(String, Option<String>)> = conn
        .prepare(
            "SELECT l.name, (SELECT i.name FROM pragma_index_info(l.name) i WHERE i.seqno = 0) \
             FROM pragma_index_list(?1) l WHERE l.origin = 'c'",
        )?
        .query_map([table], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    for (index, first_column) in indexes {
        if first_column.is_some_and(|c| BROAD_COLUMNS.contains(&c.as_str())) {
            conn.execute_batch(&format!("DROP INDEX \"{index}\""))?;
        }
    }
    Ok(())
}

/// The plan's lines. The parameters stay unbound: the plan doesn't depend on them.
fn explain(conn: &Connection, sql: &str) -> rusqlite::Result<Vec<String>> {
    let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))?;
    let plan = stmt
        .raw_query()
        .mapped(|r| r.get(3))
        .collect::<rusqlite::Result<_>>()?;
    Ok(plan)
}

/// How `plan` reads the big tables, one entry per line that reads one.
fn accesses(plan: &[String], names: &TableNames) -> Vec<(&'static str, Access)> {
    plan.iter()
        .filter_map(|line| {
            let (is_search, rest) = match line.strip_prefix("SEARCH ") {
                Some(rest) => (true, rest),
                None => (false, line.strip_prefix("SCAN ")?),
            };
            // The plan prints the alias where there is one.
            let name = rest.split(' ').next()?.to_ascii_lowercase();
            let tables = names.get(&name)?;
            let table = BIG_TABLES.into_iter().find(|t| tables.contains(*t))?;
            let access = if is_search {
                search_access(table, rest)
            } else {
                Access::Full
            };
            Some((table, access))
        })
        .collect()
}

fn search_access(table: &str, line: &str) -> Access {
    // Building an automatic index reads the whole table.
    if line.contains(" USING AUTOMATIC ") {
        return Access::Full;
    }
    let columns = searched_columns(line);
    if columns.is_empty() {
        // MIN() or MAX(): one step into an index, or the whole table without one.
        return if line.contains(" USING ") {
            Access::Other
        } else {
            Access::Full
        };
    }
    if columns.iter().any(|c| id_columns(table).contains(c)) {
        Access::ById
    } else if columns.iter().all(|c| BROAD_COLUMNS.contains(c)) {
        Access::Broad
    } else {
        Access::Other
    }
}

/// The columns in a line's constraint, as in `… (status=? AND gate_type>?)`.
fn searched_columns(line: &str) -> Vec<&str> {
    let Some((start, end)) = line.find(" (").zip(line.rfind(')')) else {
        return Vec::new();
    };
    line.get(start + 2..end)
        .unwrap_or("")
        .split(" AND ")
        .filter_map(|term| term.split(['=', '<', '>']).next())
        // A comparison of row values: `(a,b)>(?,?)`.
        .flat_map(|columns| columns.trim_matches(['(', ')']).split(','))
        .filter(|column| !column.is_empty())
        .collect()
}

fn count(accesses: &[(&'static str, Access)], wanted: (&'static str, Access)) -> usize {
    accesses.iter().filter(|a| **a == wanted).count()
}

/// Reads that can touch most of a big table.
fn weak_reads(accesses: &[(&'static str, Access)]) -> usize {
    accesses
        .iter()
        .filter(|(_, a)| matches!(a, Access::Full | Access::Broad))
        .count()
}
