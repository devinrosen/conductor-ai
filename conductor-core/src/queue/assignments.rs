//! Which pool a workflow's runs take their places in (#4086).
//!
//! An [`Assignment`] names a workflow (or every workflow), maybe one repo, whether it is for the
//! runs the queue starts or those started outside it, and the pool, or none. There are three
//! [`Source`]s: set live (`conductor queue pool assign`), `[[queue.pool_assignments]]` in the
//! config, and the built-in ones, which are ordinary values of the same type. [`resolve`] is the
//! one place that decides which of them counts. It is asked when a run starts: the run stores the
//! answer and keeps it ([`crate::workflow::RunPlace`]).
//!
//! An assignment covers agent steps. The queue's merge has its place for the whole run, whatever
//! its pool. A repo's `[step_pools]` pools aren't assigned here.

use chrono::{DateTime, Duration, Utc};
use runkon_pool::{PoolCapacity, PoolKey, PoolSpec, SpecCapacity};
use rusqlite::{named_params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use super::check::CHECK_WORKFLOW;
use super::pause::parse_length;
use super::pools::{limit_of, set_pool_size, HolderView, PoolOps};
use super::runkon::item::pool_specs;
use super::runner::{MERGE_PREPARED_WORKFLOW, MERGE_WORKFLOW};
use super::store::Stores;
use super::DEFAULT_WORKFLOW;
use crate::config::QueueConfig;
use crate::error::{ConductorError, Result};
use crate::queue_settings::{
    check_pool, pool_or_none, shown_workflow, workflow_problem, AGENT_POOL, BASE_PART, CHECK_POOL,
    MERGE_POOL, REPO_PART,
};
pub use crate::queue_settings::{
    Assignment, AssignmentConfig, Runs, RunsChoice, Source, EVERY_WORKFLOW, NO_POOL,
};
use crate::repo::{slug_by_id, RepoManager};

/// The assignments nobody has to make: what each run used before any could be made. Of the
/// merge workflows only `merge-prepared` (and the one-run `verify-and-merge` of a repo without
/// it) holds the merge lane; `prepare-merge` is in the `agent` pool, as any other (#4217).
fn built_in() -> [Assignment; 6] {
    let merge = format!("{MERGE_POOL}:{REPO_PART}/{BASE_PART}");
    [
        Assignment::built_in(DEFAULT_WORKFLOW, Runs::Queue, Some(AGENT_POOL)),
        Assignment::built_in(CHECK_WORKFLOW, Runs::Queue, Some(CHECK_POOL)),
        Assignment::built_in(MERGE_WORKFLOW, Runs::Queue, Some(&merge)),
        Assignment::built_in(MERGE_PREPARED_WORKFLOW, Runs::Queue, Some(&merge)),
        Assignment::built_in(EVERY_WORKFLOW, Runs::Queue, Some(AGENT_POOL)),
        Assignment::built_in(EVERY_WORKFLOW, Runs::Outside, None),
    ]
}

/// The assignments set live that count at `now`.
fn live(conn: &Connection, now: DateTime<Utc>) -> Result<Vec<Assignment>> {
    let stored = crate::db::query_collect(
        conn,
        "SELECT a.workflow, r.slug, a.runs, a.pool, a.until FROM queue_pool_assignments a \
         LEFT JOIN repos r ON r.id = a.repo_id ORDER BY a.workflow, r.slug, a.runs",
        [],
        |r| {
            let runs: String = r.get(2)?;
            Ok(Assignment {
                workflow: r.get(0)?,
                repo: r.get(1)?,
                runs: runs.parse().map_err(|e: String| {
                    rusqlite::Error::FromSqlConversionFailure(
                        2,
                        rusqlite::types::Type::Text,
                        e.into(),
                    )
                })?,
                pool: r.get(3)?,
                until: r.get(4)?,
                source: Source::Live,
            })
        },
    )?;
    Ok(stored
        .into_iter()
        .filter(|a| !has_ended(a.until.as_deref(), now))
        .collect())
}

fn has_ended(until: Option<&str>, now: DateTime<Utc>) -> bool {
    until
        .and_then(crate::usage::parse_time)
        .is_some_and(|until| until <= now)
}

/// The assignments of all three sources at `now`, also those that another of the same workflow
/// and repo wins over.
pub(crate) fn every_source(
    conn: &Connection,
    config: &QueueConfig,
    now: DateTime<Utc>,
) -> Result<Vec<Assignment>> {
    let mut all = live(conn, now)?;
    all.extend(config.pool_assignments.iter().flat_map(|c| c.assignments()));
    all.extend(built_in());
    Ok(all)
}

/// `all` without those that one of a stronger source replaces.
fn in_force(all: Vec<Assignment>) -> Vec<Assignment> {
    let replaced = |a: &Assignment| {
        all.iter()
            .any(|other| other.same_target(a) && other.source > a.source)
    };
    all.iter().filter(|a| !replaced(a)).cloned().collect()
}

/// Every assignment in force at `now`: one per workflow, repo and kind of run, each the live, the
/// configured or the built-in one.
pub fn list_assignments(
    conn: &Connection,
    config: &QueueConfig,
    now: DateTime<Utc>,
) -> Result<Vec<Assignment>> {
    Ok(in_force(every_source(conn, config, now)?))
}

/// The assignment for a run of `workflow` that starts at `now`: the most specific one (a named
/// workflow in one repo, a named workflow, `*` in one repo, `*`), and of those the live one, then
/// the config's, then the built-in one.
pub fn resolve(
    conn: &Connection,
    config: &QueueConfig,
    workflow: &str,
    repo_id: Option<&str>,
    runs: Runs,
    now: DateTime<Utc>,
) -> Result<Assignment> {
    let repo = match repo_id {
        Some(id) => Some(slug_by_id(conn, id)?),
        None => None,
    };
    Ok(winner(
        every_source(conn, config, now)?,
        workflow,
        repo.as_deref(),
        runs,
    ))
}

/// Of `all` ([`every_source`]), the assignment [`resolve`] gives for a run of `workflow` in the
/// repo with slug `repo`.
pub(crate) fn winner(
    all: Vec<Assignment>,
    workflow: &str,
    repo: Option<&str>,
    runs: Runs,
) -> Assignment {
    all.into_iter()
        .filter(|a| a.covers(workflow, repo, runs))
        .max_by_key(|a| (a.specificity(), a.source))
        .expect("a built-in assignment covers every run")
}

// ---------------------------------------------------------------------------------------
// Changing them live
// ---------------------------------------------------------------------------------------

/// What `queue pool assign` asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssignRequest {
    pub workflow: String,
    /// The pool's name, or `none`.
    pub pool: String,
    /// A repo's slug.
    pub repo: Option<String>,
    /// `None`: [`RunsChoice::ASSIGN_DEFAULT`].
    pub runs: Option<RunsChoice>,
    /// How many places the pool gets.
    pub capacity: Option<u32>,
    /// How long it lasts, as `--for` gives it.
    pub for_: Option<String>,
}

/// An assignment that a change didn't touch because it is more specific, and how to change it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct StillWins {
    pub assignment: Assignment,
    /// The command that would change it.
    pub command: String,
}

/// What [`assign`] did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct Assigned {
    /// The assignments that were set, one per kind of run.
    pub assigned: Vec<Assignment>,
    /// The more specific assignments that keep their runs in another pool.
    pub still_win: Vec<StillWins>,
    /// How many places the pool was given; `null` when its size wasn't changed.
    pub capacity: Option<u32>,
    /// What may go wrong with this assignment.
    pub warnings: Vec<String>,
    /// All of it in words.
    pub message: String,
}

/// What [`unassign`] did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct Unassigned {
    /// The live assignments that were removed.
    pub removed: Vec<Assignment>,
    /// What counts for those runs now.
    pub now: Vec<Assignment>,
    /// The live assignments of the workflow for single repos, which stay.
    pub remaining: Vec<StillWins>,
    /// All of it in words.
    pub message: String,
}

/// Give the runs `request` names a pool from `now`. Only runs that start later use it.
pub fn assign(
    conn: &Connection,
    config: &QueueConfig,
    request: &AssignRequest,
    now: DateTime<Utc>,
) -> Result<Assigned> {
    let workflow = request.workflow.trim();
    let pool = request.pool.trim();
    let choice = request.runs.unwrap_or(RunsChoice::ASSIGN_DEFAULT);
    if let Some(problem) = workflow_problem(workflow) {
        return Err(ConductorError::InvalidInput(problem));
    }
    check_pool(pool, choice).map_err(ConductorError::InvalidInput)?;
    let repo = repo_of(conn, request.repo.as_deref())?;
    let until = match request.for_.as_deref() {
        Some(length) => Some(now + Duration::seconds(parse_assignment_for(length)?)),
        None => None,
    };

    let mut size = None;
    if let Some(pool) = pool_or_none(pool) {
        size = give_size(conn, config, pool, request, now)?;
    } else if request.capacity.is_some() {
        return Err(ConductorError::InvalidInput(
            "`none` is no pool, so it has no capacity".into(),
        ));
    }

    let tx = crate::db::immediate(conn)?;
    for runs in choice.each() {
        let repo_id = repo.as_ref().map(|(id, _)| id.as_str());
        delete(&tx, workflow, repo_id, *runs)?;
        tx.execute(
            "INSERT INTO queue_pool_assignments (id, workflow, repo_id, runs, pool, until, \
             created_at) VALUES (:id, :workflow, :repo_id, :runs, :pool, :until, :now)",
            named_params! {
                ":id": crate::new_id(),
                ":workflow": workflow,
                ":repo_id": repo_id,
                ":runs": runs.as_str(),
                ":pool": pool_or_none(pool),
                ":until": until.map(|u| u.to_rfc3339()),
                ":now": now.to_rfc3339(),
            },
        )?;
    }
    tx.commit()?;

    let assigned: Vec<Assignment> = choice
        .each()
        .iter()
        .map(|runs| Assignment {
            workflow: workflow.to_string(),
            repo: repo.as_ref().map(|(_, slug)| slug.clone()),
            runs: *runs,
            pool: pool_or_none(pool).map(str::to_string),
            until: until.map(|u| u.to_rfc3339()),
            source: Source::Live,
        })
        .collect();
    let still_win = more_specific(list_assignments(conn, config, now)?, &assigned);
    let warnings = merge_warnings(conn, config, &assigned, now)?;
    let message = assigned_message(&assigned, &still_win, size.as_ref(), &warnings);
    Ok(Assigned {
        assigned,
        still_win,
        capacity: size.map(|size| size.capacity),
        warnings,
        message,
    })
}

/// Remove the live assignments of `workflow` for exactly `repo`, or for all repos when it is
/// `None`, so that the config's or the built-in ones count again.
pub fn unassign(
    conn: &Connection,
    config: &QueueConfig,
    workflow: &str,
    repo: Option<&str>,
    runs: Option<RunsChoice>,
    now: DateTime<Utc>,
) -> Result<Unassigned> {
    let runs = runs.unwrap_or(RunsChoice::UNASSIGN_DEFAULT);
    let workflow = workflow.trim();
    if let Some(problem) = workflow_problem(workflow) {
        return Err(ConductorError::InvalidInput(problem));
    }
    let repo = repo_of(conn, repo)?;
    let slug = repo.as_ref().map(|(_, slug)| slug.as_str());
    let tx = crate::db::immediate(conn)?;
    let removed: Vec<Assignment> = live(&tx, now)?
        .into_iter()
        .filter(|a| {
            a.workflow == workflow && a.repo.as_deref() == slug && runs.each().contains(&a.runs)
        })
        .collect();
    for runs in runs.each() {
        delete(
            &tx,
            workflow,
            repo.as_ref().map(|(id, _)| id.as_str()),
            *runs,
        )?;
    }
    tx.commit()?;

    let all = every_source(conn, config, now)?;
    let now_used = removed
        .iter()
        .map(|a| winner(all.clone(), workflow, slug, a.runs))
        .collect::<Vec<_>>();
    let remaining: Vec<StillWins> = all
        .into_iter()
        .filter(|a| {
            slug.is_none()
                && a.source == Source::Live
                && a.workflow == workflow
                && a.repo.is_some()
                && runs.each().contains(&a.runs)
        })
        .map(|assignment| StillWins {
            command: format!(
                "conductor queue pool unassign {} --repo {}",
                shown_workflow(workflow),
                assignment.repo.as_deref().unwrap_or_default()
            ),
            assignment,
        })
        .collect();
    let message = unassigned_message(workflow, slug, &removed, &now_used, &remaining);
    Ok(Unassigned {
        removed,
        now: now_used,
        remaining,
        message,
    })
}

fn delete(conn: &Connection, workflow: &str, repo_id: Option<&str>, runs: Runs) -> Result<()> {
    conn.execute(
        "DELETE FROM queue_pool_assignments \
         WHERE workflow = :workflow AND repo_id IS :repo_id AND runs = :runs",
        named_params! { ":workflow": workflow, ":repo_id": repo_id, ":runs": runs.as_str() },
    )?;
    Ok(())
}

/// The ID and slug of the repo a person named.
fn repo_of(conn: &Connection, slug: Option<&str>) -> Result<Option<(String, String)>> {
    let Some(slug) = slug else { return Ok(None) };
    let config = crate::config::Config::default();
    let repo = RepoManager::new(conn, &config).get_by_slug(slug.trim())?;
    Ok(Some((repo.id, repo.slug)))
}

fn parse_assignment_for(length: &str) -> Result<i64> {
    parse_length(length).map_err(|e| {
        e.in_words(
            length,
            "how long the assignment lasts",
            "an assignment with a time limit",
            "keep it until `conductor queue pool unassign`",
        )
    })
}

/// The assignments among `all` that keep some of the runs of `assigned` in a pool of their own.
fn more_specific(all: Vec<Assignment>, assigned: &[Assignment]) -> Vec<StillWins> {
    let wins = |a: &Assignment| {
        assigned
            .iter()
            .any(|new| a.overlaps(new) && a.specificity() > new.specificity())
    };
    all.into_iter()
        .filter(wins)
        .map(|assignment| StillWins {
            command: assignment.change_command(),
            assignment,
        })
        .collect()
}

// ---------------------------------------------------------------------------------------
// The sizes of the pools
// ---------------------------------------------------------------------------------------

struct GivenSize {
    capacity: u32,
    /// The pool was made by this.
    created: bool,
}

/// Make sure `pool` has a size, and give it the one `request` asks for.
fn give_size(
    conn: &Connection,
    config: &QueueConfig,
    pool: &str,
    request: &AssignRequest,
    now: DateTime<Utc>,
) -> Result<Option<GivenSize>> {
    if pool.contains(['{', '}']) {
        return match request.capacity {
            None => Ok(None),
            Some(n) => Err(ConductorError::InvalidInput(format!(
                "{pool} is one pool per repo and base branch; set their size with `conductor \
                 queue pool set '{MERGE_POOL}:*' {n}`"
            ))),
        };
    }
    let key = PoolKey::new(pool);
    let stores = Stores::on(conn)?;
    let known = stores
        .pool_views(now)?
        .into_iter()
        .any(|view| view.key == key && view.sized_by.is_some());
    if !known {
        if let Some(spec) = own_spec(conn, config, &key)? {
            // The runner, which records the sizes it knows, hasn't started since it got this one.
            stores.record_sizes(vec![spec])?;
        } else {
            return create_pool(conn, &stores, &key, request.capacity).map(Some);
        }
    }
    let Some(capacity) = request.capacity else {
        return Ok(None);
    };
    let pools = PoolOps::new(std::sync::Arc::new(stores.pools()?));
    set_pool_size(&pools, pool, capacity, request.for_.as_deref(), now)?;
    Ok(Some(GivenSize {
        capacity,
        created: false,
    }))
}

fn create_pool(
    conn: &Connection,
    stores: &Stores<'_>,
    key: &PoolKey,
    capacity: Option<u32>,
) -> Result<GivenSize> {
    let refuse = |message: String| Err(ConductorError::InvalidInput(message));
    let capacity = match capacity {
        None => {
            return refuse(format!(
                "there is no pool {:?} yet; add `--capacity <n>` to make it with n places",
                key.as_str()
            ))
        }
        Some(0) => {
            return refuse(format!(
                "the new pool {:?} needs at least one place",
                key.as_str()
            ))
        }
        Some(capacity) => capacity,
    };
    conn.execute(
        "INSERT OR REPLACE INTO queue_pool_sizes (pool, capacity) VALUES (:pool, :capacity)",
        named_params! { ":pool": key.as_str(), ":capacity": capacity },
    )?;
    stores.record_sizes(vec![PoolSpec::new(key.clone(), capacity)])?;
    Ok(GivenSize {
        capacity,
        created: true,
    })
}

/// The size of `pool` that isn't set live: the queue's own, the config's, or the one an assignment
/// made it with. `None` when nothing sizes it.
pub(crate) fn own_spec(
    conn: &Connection,
    config: &QueueConfig,
    pool: &PoolKey,
) -> Result<Option<PoolSpec>> {
    let sizes = |spec: &PoolSpec| match spec.key.as_str().strip_suffix('*') {
        Some(prefix) => pool
            .as_str()
            .strip_prefix(prefix)
            .is_some_and(|scope| !scope.is_empty()),
        None => spec.key == *pool,
    };
    let of_config = pool_specs(config).into_iter().find(sizes);
    if of_config.is_some() {
        return Ok(of_config);
    }
    Ok(created_size(conn, pool)?.map(|size| PoolSpec::new(pool.clone(), size)))
}

/// The size an assignment made `pool` with. `None` also on a database that has only runkon's
/// tables.
pub(crate) fn created_size(conn: &Connection, pool: &PoolKey) -> Result<Option<u32>> {
    let known: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' \
         AND name = 'queue_pool_sizes')",
        [],
        |r| r.get(0),
    )?;
    if !known {
        return Ok(None);
    }
    Ok(conn
        .query_row(
            "SELECT capacity FROM queue_pool_sizes WHERE pool = :pool",
            named_params! { ":pool": pool.as_str() },
            |r| r.get(0),
        )
        .optional()?)
}

/// The size of `pool` at `now`, and who has its places. One that nobody has used or sized yet has
/// its own size ([`own_spec`]), or one place. The holders' labels don't name tickets.
pub(super) fn places_of(
    conn: &Connection,
    config: &QueueConfig,
    pool: &PoolKey,
    now: DateTime<Utc>,
) -> Result<(PoolCapacity, Vec<HolderView>)> {
    let views = Stores::on(conn)?.pool_views(now)?;
    Ok(match views.into_iter().find(|view| view.key == *pool) {
        Some(view) => (view.size, view.holders),
        None => {
            let limited = |places| PoolCapacity::Limited {
                places,
                default: Some(places),
                live: None,
            };
            let size = match own_spec(conn, config, pool)?.map(|spec| spec.size) {
                None => limited(1),
                Some(SpecCapacity::Limited { places }) => limited(places),
                Some(SpecCapacity::Unlimited) => PoolCapacity::Unlimited,
                Some(SpecCapacity::External) => PoolCapacity::External,
                // A kind this conductor doesn't know: runkon's own places for it.
                Some(spec) => spec.places().map_or(PoolCapacity::Unlimited, limited),
            };
            (size, Vec::new())
        }
    })
}

/// A merge has its pool to itself only while the pool has one place: with more, two PRs can merge
/// into one base at the same time.
fn merge_warnings(
    conn: &Connection,
    config: &QueueConfig,
    assigned: &[Assignment],
    now: DateTime<Utc>,
) -> Result<Vec<String>> {
    let merges = |a: &&Assignment| {
        [MERGE_WORKFLOW, MERGE_PREPARED_WORKFLOW]
            .iter()
            .any(|w| a.covers(w, a.repo.as_deref(), Runs::Queue))
            && !a.is_general()
    };
    let Some(merge) = assigned.iter().find(merges) else {
        return Ok(Vec::new());
    };
    let Some(pool) = merge.pool.as_deref().filter(|pool| !pool.contains('{')) else {
        return Ok(Vec::new());
    };
    let key = PoolKey::new(pool);
    let has = match limit_of(&places_of(conn, config, &key, now)?.0) {
        Some(0 | 1) => return Ok(Vec::new()),
        Some(n) => places(n),
        None => "no limit".to_string(),
    };
    Ok(vec![format!(
        "the pool {pool} has {has}, so two PRs can merge into the same base at the same \
         time; give merges a pool with one place to prevent that"
    )])
}

// ---------------------------------------------------------------------------------------
// In words
// ---------------------------------------------------------------------------------------

fn places(n: u32) -> String {
    match n {
        1 => "1 place".to_string(),
        n => format!("{n} places"),
    }
}

const KEEPS_POOL: &str = "Runs that have started keep their pool.";

fn assigned_message(
    assigned: &[Assignment],
    still_win: &[StillWins],
    size: Option<&GivenSize>,
    warnings: &[String],
) -> String {
    let mut lines: Vec<String> = assigned
        .iter()
        .map(|a| format!("From now on, {a}."))
        .collect();
    lines.push(KEEPS_POOL.to_string());
    let pool = assigned.first().map_or(NO_POOL, Assignment::pool_name);
    if let Some(size) = size {
        lines.push(match size.created {
            true => format!("Made the pool {pool} with {}.", places(size.capacity)),
            false => format!("The pool {pool} now has {}.", places(size.capacity)),
        });
    }
    if !still_win.is_empty() {
        lines.push("Not changed, because a more specific assignment wins:".to_string());
        lines.extend(
            still_win
                .iter()
                .map(|w| format!("  {}. To change it: {}", w.assignment, w.command)),
        );
    }
    lines.extend(warnings.iter().map(|w| format!("Warning: {w}.")));
    lines.join("\n")
}

fn unassigned_message(
    workflow: &str,
    repo: Option<&str>,
    removed: &[Assignment],
    now_used: &[Assignment],
    remaining: &[StillWins],
) -> String {
    let mut lines = Vec::new();
    if removed.is_empty() {
        let repo = repo.map_or(String::new(), |repo| format!(" in {repo}"));
        lines.push(format!(
            "No live assignment of {} runs{repo}; nothing changed.",
            shown_workflow(workflow)
        ));
    }
    for (old, new) in removed.iter().zip(now_used) {
        let source = match new.source {
            Source::Live => "set live",
            Source::Config => "from the config",
            Source::BuiltIn => "built in",
        };
        let pool = match &new.pool {
            Some(pool) => format!("use the pool {pool}"),
            None => "use no pool".to_string(),
        };
        lines.push(format!(
            "From now on, {} {pool} ({source}).",
            old.runs_in_words()
        ));
    }
    if !removed.is_empty() {
        lines.push(KEEPS_POOL.to_string());
    }
    if !remaining.is_empty() {
        lines.push("Assignments for single repos stay:".to_string());
        lines.extend(
            remaining
                .iter()
                .map(|w| format!("  {}. To remove it: {}", w.assignment, w.command)),
        );
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests;
