//! The schema tripwire (#3469, #4110), around every stage (#4114): every schema version in the
//! real conductor database, read before and after the stage, read-only. A change means
//! something in the stage opened the real database with this branch's build and migrated it,
//! which locks out every installed conductor older than the branch.
//!
//! Ported from lib-branch-home.sh's `real_db_path`, `real_schema_versions` and
//! `schema_changes`. The runkon stores' tables are found by name (`runkon_*_schema_versions`),
//! as the shell found them, so a store this build doesn't know is compared too. The database
//! is opened with `SQLITE_OPEN_READ_ONLY` and never migrated.

use std::path::PathBuf;

use rusqlite::{Connection, OpenFlags};

/// One reading: `(table, version)` pairs, `_conductor_meta` first; empty when there is no
/// database (the shell's `none`).
pub type Reading = Vec<(String, String)>;

/// The real database: `$CONDUCTOR_DB_PATH` when set and not empty, else
/// `${CONDUCTOR_HOME:-$HOME/.conductor}/conductor.db`, as conductor resolves it.
pub fn real_db_path() -> PathBuf {
    let non_empty = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
    if let Some(p) = non_empty("CONDUCTOR_DB_PATH") {
        return PathBuf::from(p);
    }
    let home = non_empty("CONDUCTOR_HOME")
        .unwrap_or_else(|| format!("{}/.conductor", std::env::var("HOME").unwrap_or_default()));
    PathBuf::from(home).join("conductor.db")
}

/// Every schema version in the real database, read-only; `Err` with the reason when one can't
/// be read.
pub fn real_schema_versions() -> Result<Reading, String> {
    let db = real_db_path();
    if !db.exists() {
        return Ok(Vec::new());
    }
    let conn = Connection::open_with_flags(
        &db,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| e.to_string())?;
    let version: rusqlite::types::Value = conn
        .query_row(
            "SELECT value FROM _conductor_meta WHERE key = 'schema_version'",
            [],
            |r| r.get(0),
        )
        .map_err(|e| e.to_string())?;
    let v = value_text(&version);
    if v.is_empty() || !v.chars().all(|c| c.is_ascii_digit()) {
        return Err(format!(
            "no numeric schema_version in _conductor_meta (got '{v}')"
        ));
    }
    let mut out = vec![("_conductor_meta".to_string(), v)];
    let mut stmt = conn
        .prepare(
            "SELECT name FROM sqlite_master WHERE type = 'table' \
             AND name GLOB 'runkon_*_schema_versions' ORDER BY name",
        )
        .map_err(|e| e.to_string())?;
    let tables: Vec<String> = stmt
        .query_map([], |r| r.get(0))
        .map_err(|e| e.to_string())?
        .collect::<Result<_, _>>()
        .map_err(|e| e.to_string())?;
    for t in tables {
        let max: rusqlite::types::Value = conn
            .query_row(&format!("SELECT MAX(version) FROM \"{t}\""), [], |r| {
                r.get(0)
            })
            .map_err(|e| format!("{t}: {e}"))?;
        let v = value_text(&max);
        if v.is_empty() {
            continue;
        }
        if !v.chars().all(|c| c.is_ascii_digit()) {
            return Err(format!("no numeric version in {t} (got '{v}')"));
        }
        out.push((t, v));
    }
    Ok(out)
}

fn value_text(v: &rusqlite::types::Value) -> String {
    use rusqlite::types::Value;
    match v {
        Value::Null => String::new(),
        Value::Integer(i) => i.to_string(),
        Value::Real(f) => f.to_string(),
        Value::Text(s) => s.clone(),
        Value::Blob(b) => String::from_utf8_lossy(b).into_owned(),
    }
}

/// `runkon-queue schema 7 to 8, …` for two readings; a table that appeared reads `none to N`.
pub fn schema_changes(before: &Reading, after: &Reading) -> String {
    let version_of = |r: &Reading, t: &str| {
        r.iter()
            .rev()
            .find(|(table, _)| table == t)
            .map_or("none".to_string(), |(_, v)| v.clone())
    };
    let mut seen: Vec<&str> = Vec::new();
    for (t, _) in before.iter().chain(after.iter()) {
        if !seen.contains(&t.as_str()) {
            seen.push(t);
        }
    }
    seen.into_iter()
        .filter_map(|t| {
            let from = version_of(before, t);
            let to = version_of(after, t);
            if from == to {
                return None;
            }
            let name = if t == "_conductor_meta" {
                "conductor".to_string()
            } else {
                t.strip_suffix("_schema_versions")
                    .unwrap_or(t)
                    .replace('_', "-")
            };
            Some(format!("{name} schema {from} to {to}"))
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// What the stage did to the real database: `None` when nothing changed, else the summary
/// and the detail of the failing `conductor database schema` check.
pub fn compare(before: &Reading, after: Result<Reading, String>) -> Option<(String, String)> {
    let change = match after {
        Err(e) => format!("its schema versions can't be read any more ({e})"),
        Ok(a) if a != *before => schema_changes(before, &a),
        Ok(_) => return None,
    };
    if change.is_empty() {
        return None;
    }
    Some((
        format!("the real conductor database changed during verify: {change}"),
        format!(
            "Something in this verify opened {} with this branch's build and migrated it. Every installed conductor older than this branch (the MCP server, TUI, web, and the conductor that running workflows' script steps call) now refuses to open it. Find the caller that ran this branch's build outside lib-branch-home.sh, and tell the user: they must install this branch's build or restore the database.",
            real_db_path().display()
        ),
    ))
}

/// The tripwire's name in `checks`.
pub const CHECK_NAME: &str = "conductor database schema";
