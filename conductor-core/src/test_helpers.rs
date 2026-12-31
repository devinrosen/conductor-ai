use runkon_pool::{Holder, PoolKey};
use rusqlite::{Connection, OpenFlags};

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

use crate::db;
use crate::tickets::TicketInput;

pub mod golden;
pub mod queue_fixture;

/// Global mutex to serialize tests that mutate `ANTHROPIC_API_KEY`.
///
/// `cargo test` runs tests across modules in parallel by default; any test
/// that calls `std::env::set_var`/`remove_var` on a shared env-var must hold
/// this lock for the duration of the mutation + assertion to prevent races.
///
/// # IMPORTANT — usage contract
///
/// Store the guard in a named binding (e.g. `let _guard = ENV_MUTEX.lock()…`),
/// **not** in `_` (which drops the lock immediately). The binding must remain
/// in scope for the entire test body, including any cleanup `set_var` calls.
/// Dropping it early re-introduces the race this mutex is meant to prevent.
pub static ENV_MUTEX: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// The fixed time tests run at (#4448), instead of the real clock: a test passes it (or a fixed
/// offset from it) to the code under test, and compares with exact times.
pub const T0: &str = "2026-01-01T00:00:00Z";

/// [`T0`] as a time.
pub fn t0() -> chrono::DateTime<chrono::Utc> {
    at(T0)
}

/// The RFC 3339 time `rfc3339`, in UTC. Panics on a time that doesn't parse.
pub fn at(rfc3339: &str) -> chrono::DateTime<chrono::Utc> {
    chrono::DateTime::parse_from_rfc3339(rfc3339)
        .unwrap_or_else(|e| panic!("{rfc3339:?}: {e}"))
        .with_timezone(&chrono::Utc)
}

/// [`T0`] as a [`std::time::SystemTime`], for file times.
pub fn t0_system() -> std::time::SystemTime {
    std::time::SystemTime::from(t0())
}

static TEMPLATE_PATH: OnceLock<Option<PathBuf>> = OnceLock::new();

/// Short hash identifying this test binary build (path, length, mtime). The migrations are
/// compiled into the binary, so any rebuild gets a new key and never reuses a stale schema.
/// `None` when the executable's metadata is unavailable.
fn binary_key() -> Option<String> {
    use std::hash::{Hash, Hasher};
    let exe = std::env::current_exe().ok()?;
    let exe = exe.canonicalize().unwrap_or(exe);
    let meta = std::fs::metadata(&exe).ok()?;
    let mtime = meta.modified().ok()?;
    let mut h = std::collections::hash_map::DefaultHasher::new();
    exe.hash(&mut h);
    meta.len().hash(&mut h);
    mtime.hash(&mut h);
    Some(format!("{:016x}", h.finish()))
}

/// Best-effort removal of template files untouched for 24 h, bounding growth across rebuilds.
fn prune_stale_templates(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let cutoff = Duration::from_secs(24 * 60 * 60);
    for entry in entries.flatten() {
        let old = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age > cutoff);
        if old {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Path of the migrated template database for this test binary build, creating it on first use.
///
/// The template is a file in the shared temp folder ([`shared_temp_dir`]) rather than under
/// `CONDUCTOR_HOME` or the test's own `ct-*` folder: nextest runs every test in its own process,
/// each with its own isolated home and temp folder, so only a file outside them can be shared.
/// It is never the real `~/.conductor`. Returns `None` when the
/// binary can't be keyed; callers then fall back to a per-process in-memory template.
fn template_path() -> Option<&'static Path> {
    TEMPLATE_PATH
        .get_or_init(|| {
            let key = binary_key()?;
            let dir = shared_temp_dir().join("conductor-test-db-templates");
            std::fs::create_dir_all(&dir).unwrap();
            let name = format!("schema{}-{}.db", db::migrations::LATEST_SCHEMA_VERSION, key);
            let path = dir.join(&name);
            if !path.exists() {
                // Concurrent processes may race; each writes its own tmp file and renames
                // atomically, and every winner writes equivalent content.
                let tmp = dir.join(format!("{name}.{}.tmp", std::process::id()));
                let _ = std::fs::remove_file(&tmp);
                let conn = Connection::open(&tmp).unwrap();
                db::migrations::run(&conn).unwrap();
                drop(conn);
                std::fs::rename(&tmp, &path).unwrap();
                prune_stale_templates(&dir);
            }
            Some(path)
        })
        .as_deref()
}

/// Fallback template for binaries whose executable can't be keyed: migrated once per process.
fn memory_template() -> &'static std::sync::Mutex<Connection> {
    static MEM: OnceLock<std::sync::Mutex<Connection>> = OnceLock::new();
    MEM.get_or_init(|| {
        let conn = Connection::open_in_memory().unwrap();
        db::migrations::run(&conn).unwrap();
        std::sync::Mutex::new(conn)
    })
}

/// Copy the migrated template into `dest`, an empty database (in-memory or a new/0-byte file).
/// Copies pages only: connection pragmas such as `foreign_keys` are not carried over.
fn copy_template_into(dest: &mut Connection) {
    fn run(src: &Connection, dest: &mut Connection) {
        let backup = rusqlite::backup::Backup::new(src, dest).unwrap();
        // pages_per_step must be > 0; i32::MAX copies everything in one step.
        backup
            .run_to_completion(i32::MAX, Duration::ZERO, None)
            .unwrap();
    }
    match template_path() {
        Some(path) => {
            let src = Connection::open_with_flags(
                path,
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )
            .unwrap();
            run(&src, dest);
        }
        None => run(&memory_template().lock().unwrap(), dest),
    }
}

/// Opens an in-memory SQLite database with migrations applied (foreign keys ON). No seed data
/// is inserted.
///
/// The schema comes from copying a per-build migrated template (see [`template_path`]) instead
/// of running every migration, so it costs microseconds, not tens of milliseconds. Tests of
/// the migrations themselves must call `db::migrations::run` on a fresh connection instead.
pub fn create_test_conn() -> Connection {
    let conn = create_test_conn_fk_off();
    conn.execute_batch("PRAGMA foreign_keys = ON;").unwrap();
    conn
}

/// Like [`create_test_conn`] but leaves foreign keys OFF (SQLite's default).
pub fn create_test_conn_fk_off() -> Connection {
    let mut conn = Connection::open_in_memory().unwrap();
    copy_template_into(&mut conn);
    // The bundled SQLite may default foreign_keys to ON, so turn it off explicitly.
    conn.execute_batch("PRAGMA foreign_keys = OFF;").unwrap();
    db::install_profilers(&mut conn);
    conn
}

/// Copy the migrated template into the new or empty file at `path`. Panics if the file already
/// holds a schema, so a populated test database is never overwritten.
pub fn seed_test_db_file(path: &Path) {
    let mut conn = Connection::open(path).unwrap();
    let objects: i64 = conn
        .query_row("SELECT count(*) FROM sqlite_master", [], |r| r.get(0))
        .unwrap();
    assert_eq!(
        objects,
        0,
        "seed_test_db_file refuses a populated database: {}",
        path.display()
    );
    copy_template_into(&mut conn);
}

/// Seed `path` from the template, then open it with [`db::open_database`]. A drop-in for a
/// test's first `open_database` on a fresh temp path.
pub fn open_test_db_file(path: &Path) -> Connection {
    seed_test_db_file(path);
    db::open_database(path).unwrap()
}

/// A test's database file, in a temp folder of its own.
///
/// SQLite keeps two more files beside a database, `-wal` and `-shm`, and doesn't delete them when
/// the database file is gone before its last connection closes. So a `NamedTempFile` leaves them
/// in the temp folder for good (#4357), while dropping a `TestDb` removes the folder with
/// everything in it. An open after that fails and makes no new file, because SQLite doesn't
/// create folders.
///
/// Keep the `TestDb` for as long as anything uses the database. A helper that returns one with
/// something that holds a connection puts the `TestDb` first: locals drop in reverse order, so
/// `let (_db, state) = …` drops `state` before it. A struct's fields drop in the order they are
/// declared, so there it goes after them.
pub struct TestDb {
    dir: tempfile::TempDir,
    path: PathBuf,
}

impl TestDb {
    /// A new folder with an empty file for the database.
    pub fn new() -> Self {
        let dir = tempfile::tempdir().expect("create a folder for the test database");
        let path = dir.path().join("test.db");
        std::fs::File::create(&path).expect("create the test database file");
        Self { dir, path }
    }

    /// A new database with migrations applied, and a connection to it ([`open_test_db_file`]).
    pub fn open() -> (Self, Connection) {
        let db = Self::new();
        let conn = open_test_db_file(db.path());
        (db, conn)
    }

    /// The path of the database file.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// A person key named `name` in the database file `db`, made as `conductor server key create`
/// makes it. Returns the secret.
pub fn make_person_key(db: &Path, name: &str) -> String {
    make_key(db, name, crate::server_keys::KeyRole::Person)
}

/// A machine key named `name` in the database file `db`. The first key in use must be a person
/// key, so make one of those first. Returns the secret.
pub fn make_machine_key(db: &Path, name: &str) -> String {
    make_key(db, name, crate::server_keys::KeyRole::Machine)
}

/// A key named `name` with `role` in the database file `db`, made as `conductor server key
/// create` makes it. Returns the secret.
pub fn make_key(db: &Path, name: &str, role: crate::server_keys::KeyRole) -> String {
    let conn = db::open_database(db).unwrap();
    crate::server_keys::create(
        &conn,
        name,
        role,
        &crate::queue::Caller::person(),
        chrono::Utc::now(),
    )
    .unwrap()
    .secret
}

/// Revoke the key named `name` in the database file `db`, as `conductor server key revoke` does.
pub fn revoke_key(db: &Path, name: &str) {
    let conn = db::open_database(db).unwrap();
    crate::server_keys::revoke(
        &conn,
        name,
        &crate::queue::Caller::person(),
        chrono::Utc::now(),
    )
    .unwrap();
}

/// Store `token` as a key in the database file `db`, as the server does at its start: then the
/// database has had a key, and every caller needs one.
pub fn adopt_token_key(db: &Path, token: &str) {
    let conn = db::open_database(db).unwrap();
    crate::server_keys::adopt_token(&conn, token, chrono::Utc::now()).unwrap();
}

impl Default for TestDb {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for TestDb {
    fn drop(&mut self) {
        remove_test_dir(self.dir.path());
    }
}

/// Remove `dir` with everything in it. A thread that still uses a database there can make a file
/// during the removal, which then fails, so it is tried again for up to half a second. Never
/// panics, because it runs in destructors.
fn remove_test_dir(dir: &Path) {
    for _ in 0..50 {
        if std::fs::remove_dir_all(dir).is_ok() || !dir.exists() {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Make the new file at `path` a database of conductor 0.35.0, with five queue items, and return
/// the connection that made it. Nothing has migrated it yet.
pub fn database_of_0_35(path: &Path) -> Connection {
    let conn = Connection::open(path).unwrap();
    conn.execute_batch(include_str!("db_base/migrations/fixtures/v0_35_0.sql"))
        .unwrap();
    conn
}

/// Make the new file at `path` a database of conductor 0.36.0 and return the connection that made
/// it. Nothing has migrated it yet. It has five queue items (one failed and being fixed, one held
/// by its check, one whose merge waits for another), a pool size set live, and seven workflow runs:
/// completed, failed, a parent and its child, a dry run, a dismissed one and one waiting at a gate.
pub fn database_of_0_36(path: &Path) -> Connection {
    let conn = Connection::open(path).unwrap();
    conn.execute_batch(include_str!("db_base/migrations/fixtures/v0_36_0.sql"))
        .unwrap();
    conn
}

/// Make the new file at `path` a database of conductor 0.40.1 and return the connection that made
/// it. Nothing has migrated it yet. It has one registered repo and one completed workflow run with
/// one script step.
pub fn database_of_0_40_1(path: &Path) -> Connection {
    let conn = Connection::open(path).unwrap();
    conn.execute_batch(include_str!("db_base/migrations/fixtures/v0_40_1.sql"))
        .unwrap();
    conn
}

/// Make the new file at `path` a database of conductor 0.41.0 and return the connection that made
/// it. Nothing has migrated it yet. It has one registered repo, a completed and a failed workflow
/// run with one script step each, and a closed and an open wait of each kind 0.41.0 recorded.
pub fn database_of_0_41_0(path: &Path) -> Connection {
    let conn = Connection::open(path).unwrap();
    conn.execute_batch(include_str!("db_base/migrations/fixtures/v0_41_0.sql"))
        .unwrap();
    conn
}

/// Make the new file at `path` a database of conductor 0.42.0 and return the connection that made
/// it. Nothing has migrated it yet. It has one registered repo, a completed and a failed workflow
/// run with one script step each, a completed agent run with a cost, and the idle interactive
/// session that took it over.
pub fn database_of_0_42_0(path: &Path) -> Connection {
    let conn = Connection::open(path).unwrap();
    conn.execute_batch(include_str!("db_base/migrations/fixtures/v0_42_0.sql"))
        .unwrap();
    conn
}

/// Make the new file at `path` a database of conductor 0.46.1 and return the connection that made
/// it. Nothing has migrated it yet. On top of the rows of 0.42.0 it has a waiting run with trigger
/// `hook` and its child run, a foreach step with a fan-out item, an actor step, a waiting gate
/// step, a usage row and a wait row, with conductor's own columns filled in.
pub fn database_of_0_46_1(path: &Path) -> Connection {
    let conn = Connection::open(path).unwrap();
    conn.execute_batch(include_str!("db_base/migrations/fixtures/v0_46_1.sql"))
        .unwrap();
    conn
}

/// Insert a single repo row. `id`, `slug`, and `local_path` are the only values
/// that differ across call sites; other fields use test defaults.
pub fn insert_test_repo(conn: &Connection, id: &str, slug: &str, local_path: &str) {
    conn.execute(
        "INSERT INTO repos (id, slug, local_path, remote_url, workspace_dir, created_at) \
         VALUES (:id, :slug, :local_path, 'https://github.com/test/repo.git', '/tmp/ws', '2024-01-01T00:00:00Z')",
        rusqlite::named_params! { ":id": id, ":slug": slug, ":local_path": local_path },
    )
    .unwrap();
}

/// `[queue.agent]` with the values of the built-in `night` watch mode (#3999).
pub const NIGHT_POLICY: &str = "[queue.agent]\nanswer_holds = true\n\
    answer_gates = [\"plan\", \"review_stop\", \"pipeline\", \"removed_tests\"]\nretry = true\n\
    fixes = { attempts = 1, longest = \"1h\" }\ncost_cap_usd = 20\n";

/// The `blocked_on` JSON of a run paused by `by` in the run `run_id`, before `step` (#4501).
pub fn paused_by(run_id: &str, by: &str, step: &str, since: &str) -> String {
    serde_json::to_string(&crate::workflow::WaitingOn::Paused {
        run_id: run_id.into(),
        by: by.into(),
        reason: None,
        step: step.into(),
        since: since.into(),
    })
    .unwrap()
}

/// `(status, blocked_on)` of the workflow run `id` (#4501).
pub fn status_and_wait(conn: &Connection, id: &str) -> (String, Option<String>) {
    conn.query_row(
        "SELECT status, blocked_on FROM workflow_runs WHERE id = ?1",
        [id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .unwrap()
}

/// Write `body` as `<checkout>/.conductor/pipeline.toml`.
pub fn write_pipeline_toml(checkout: &Path, body: &str) {
    std::fs::create_dir_all(checkout.join(".conductor")).unwrap();
    std::fs::write(checkout.join(".conductor/pipeline.toml"), body).unwrap();
}

/// Set the watch mode `name` of the built-in modes, until it is changed (#3999).
pub fn set_watch_mode(conn: &Connection, name: &str) {
    let modes = crate::queue::watch::WatchModes::default();
    crate::queue::watch::modes::store_mode(conn, &modes, name, None, chrono::Utc::now()).unwrap();
}

/// Let an agent do what `night` allows in the repo `repo_id` (#3999): its registered checkout
/// becomes `checkout`, whose `pipeline.toml` gets [`NIGHT_POLICY`], and the mode is `night`.
pub fn let_agents_act(conn: &Connection, repo_id: &str, checkout: &Path) {
    write_pipeline_toml(checkout, NIGHT_POLICY);
    conn.execute(
        "UPDATE repos SET local_path = ?2 WHERE id = ?1",
        rusqlite::params![repo_id, checkout.to_str().unwrap()],
    )
    .unwrap();
    set_watch_mode(conn, "night");
}

/// Insert a single worktree row. `id`, `repo_id`, `slug`, and `path` are parameterised;
/// other fields use test defaults (`branch = 'feat/test'`, `status = 'active'`).
/// Record that ticket `from` blocks ticket `to` (a `blocks` row in `ticket_dependencies`).
pub fn insert_blocks_edge(conn: &Connection, from: &str, to: &str) {
    conn.execute(
        "INSERT INTO ticket_dependencies (from_ticket_id, to_ticket_id, dep_type) \
         VALUES (?1, ?2, 'blocks')",
        [from, to],
    )
    .unwrap();
}

pub fn insert_test_worktree(conn: &Connection, id: &str, repo_id: &str, slug: &str, path: &str) {
    conn.execute(
        "INSERT INTO worktrees (id, repo_id, slug, branch, path, status, created_at) \
         VALUES (:id, :repo_id, :slug, 'feat/test', :path, 'active', '2024-01-01T00:00:00Z')",
        rusqlite::named_params! { ":id": id, ":repo_id": repo_id, ":slug": slug, ":path": path },
    )
    .unwrap();
}

/// Seed a workflow run on `worktree_id` with the given status, optional parent run and
/// `feature_base_branch` input. Returns the run ID.
pub fn seed_workflow_run_on_worktree(
    conn: &Connection,
    worktree_id: &str,
    workflow_name: &str,
    status: crate::workflow::WorkflowRunStatus,
    parent_workflow_run_id: Option<&str>,
    base: Option<&str>,
) -> String {
    let agent = crate::agent::AgentManager::new(conn)
        .create_run(Some(worktree_id), "workflow", None)
        .unwrap();
    let run = crate::workflow::create_workflow_run_with_targets(
        conn,
        workflow_name,
        Some(worktree_id),
        None,
        None,
        &agent.id,
        false,
        "manual",
        None,
        parent_workflow_run_id,
        None,
    )
    .unwrap();
    if let Some(b) = base {
        let inputs =
            std::collections::HashMap::from([("feature_base_branch".to_string(), b.to_string())]);
        crate::workflow::set_workflow_run_inputs(conn, &run.id, &inputs).unwrap();
    }
    conn.execute(
        "UPDATE workflow_runs SET status = :s WHERE id = :id",
        rusqlite::named_params! { ":s": status.to_string(), ":id": run.id },
    )
    .unwrap();
    run.id.clone()
}

/// Insert a single agent_run row with `status = 'running'`.
pub fn insert_test_agent_run(conn: &Connection, id: &str, worktree_id: &str) {
    conn.execute(
        "INSERT INTO agent_runs (id, worktree_id, prompt, status, started_at) \
         VALUES (:id, :worktree_id, 'test', 'running', '2024-01-01T00:00:00Z')",
        rusqlite::named_params! { ":id": id, ":worktree_id": worktree_id },
    )
    .unwrap();
}

/// Fields of an `agent_runs` row for [`insert_test_agent_run_with`]. `repo_id` is `r1`.
pub struct TestAgentRun<'a> {
    pub id: &'a str,
    pub worktree_id: Option<&'a str>,
    pub session_id: Option<&'a str>,
    pub status: &'a str,
    pub runtime: &'a str,
    pub parent_run_id: Option<&'a str>,
    pub started_at: &'a str,
}

/// Insert an `agent_runs` row on repo `r1` with the given shape: the one place tests build
/// headless (`runtime = 'claude'`) and interactive/takeover rows.
pub fn insert_test_agent_run_with(conn: &Connection, run: &TestAgentRun<'_>) {
    conn.execute(
        "INSERT INTO agent_runs (id, worktree_id, repo_id, session_id, prompt, status, \
         started_at, runtime, parent_run_id) VALUES (?1, ?2, 'r1', ?3, 'p', ?4, ?5, ?6, ?7)",
        rusqlite::params![
            run.id,
            run.worktree_id,
            run.session_id,
            run.status,
            run.started_at,
            run.runtime,
            run.parent_run_id
        ],
    )
    .unwrap();
}

/// Insert a completed `agent_runs` row that cost `cost` USD, under the run `parent_run_id`.
/// It has no worktree, so tests can use it with foreign keys on. All rows start and end at
/// the same times, so only `cost` tells them apart.
pub fn insert_test_costed_agent_run(conn: &Connection, id: &str, parent_run_id: &str, cost: f64) {
    conn.execute(
        "INSERT INTO agent_runs (id, worktree_id, prompt, status, started_at, ended_at, \
         cost_usd, parent_run_id) VALUES (?1, NULL, 'p', 'completed', \
         '2026-01-01T00:00:00Z', '2026-01-01T00:01:00Z', ?2, ?3)",
        rusqlite::params![id, cost, parent_run_id],
    )
    .unwrap();
}

/// Insert a plan step for `run_id`, as conductor did before 0.30.0. Nothing writes plans any
/// more, so this is how tests build an old run that has one.
pub fn insert_test_plan_step(
    conn: &Connection,
    run_id: &str,
    position: i64,
    description: &str,
    status: crate::agent::StepStatus,
) {
    conn.execute(
        "INSERT INTO agent_run_steps (id, run_id, position, description, status) \
         VALUES (:id, :run_id, :position, :description, :status)",
        rusqlite::named_params! {
            ":id": crate::new_id(),
            ":run_id": run_id,
            ":position": position,
            ":description": description,
            ":status": status,
        },
    )
    .unwrap();
}

/// Opens an in-memory SQLite database with migrations applied and a test repo + worktree inserted.
///
/// Provides:
/// - repo `r1` (slug `test-repo`)
/// - worktree `w1` (slug `feat-test`, branch `feat/test`, status `active`)
pub fn setup_db() -> Connection {
    let conn = create_test_conn();
    insert_test_repo(&conn, "r1", "test-repo", "/tmp/repo");
    insert_test_worktree(&conn, "w1", "r1", "feat-test", "/tmp/ws/feat-test");
    conn
}

/// Asserts that `sql` looks up `workflow_run_steps` by run and not by status, on a database
/// without statistics, as conductor's are (#4339). The parameters of `sql` stay unbound: the plan
/// doesn't depend on them.
pub fn assert_steps_looked_up_by_run(conn: &Connection, sql: &str) {
    let has_statistics: bool = conn
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE name = 'sqlite_stat1')",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(!has_statistics, "the database has statistics");

    let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
    let plan: Vec<String> = stmt
        .raw_query()
        .mapped(|r| r.get(3))
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    let uses = |index: &str| plan.iter().any(|l| l.contains(index));
    assert!(uses("idx_workflow_run_steps_run "), "{sql}: {plan:?}");
    assert!(!uses("idx_steps_status_gate"), "{sql}: {plan:?}");
}

/// runkon's wake counter (`runkon_wake`), which a write raises when it can let queue work start.
pub fn wake_count(conn: &Connection) -> i64 {
    conn.query_row("SELECT count FROM runkon_wake WHERE id = 1", [], |r| {
        r.get(0)
    })
    .unwrap()
}

/// Make every later raise of runkon's wake counter fail, until the trigger `fail_wake` is dropped.
pub fn fail_wake_raises(conn: &Connection) {
    conn.execute_batch(
        "CREATE TRIGGER fail_wake BEFORE UPDATE ON runkon_wake \
         BEGIN SELECT RAISE(ABORT, 'no wake'); END",
    )
    .unwrap();
}

/// Insert a `workflow_runs` row with test defaults. Turns foreign keys off because
/// `parent_run_id` points at a placeholder agent run.
pub fn insert_test_wf_run(
    conn: &Connection,
    id: &str,
    name: &str,
    status: &str,
    error: Option<&str>,
) {
    conn.execute_batch("PRAGMA foreign_keys = OFF;").unwrap();
    conn.execute(
        "INSERT INTO workflow_runs \
         (id, workflow_name, parent_run_id, status, dry_run, trigger, started_at, iteration, error) \
         VALUES (?1, ?2, 'agent', ?3, 0, 'manual', '2026-01-01T00:00:00Z', 0, ?4)",
        rusqlite::params![id, name, status, error],
    )
    .unwrap();
}

/// Put the run `id` under the run `parent` (if any) and in the worktree `worktree_id`.
pub fn place_test_wf_run(conn: &Connection, id: &str, parent: Option<&str>, worktree_id: &str) {
    conn.execute(
        "UPDATE workflow_runs SET parent_workflow_run_id = ?2, worktree_id = ?3 WHERE id = ?1",
        rusqlite::params![id, parent, worktree_id],
    )
    .unwrap();
}

/// The IDs of all `workflow_runs` rows, in order.
pub fn test_wf_run_ids(conn: &Connection) -> Vec<String> {
    let mut stmt = conn
        .prepare("SELECT id FROM workflow_runs ORDER BY id")
        .unwrap();
    let rows = stmt.query_map([], |r| r.get(0)).unwrap();
    rows.collect::<rusqlite::Result<_>>().unwrap()
}

/// Insert a `workflow_run_steps` row; `error` fills both `step_error` and `result_text`.
#[allow(clippy::too_many_arguments)]
pub fn insert_test_wf_step(
    conn: &Connection,
    id: &str,
    run_id: &str,
    name: &str,
    role: &str,
    status: &str,
    position: i64,
    started: &str,
    child_run_id: Option<&str>,
    error: Option<&str>,
) {
    conn.execute_batch("PRAGMA foreign_keys = OFF;").unwrap();
    conn.execute(
        "INSERT INTO workflow_run_steps \
         (id, workflow_run_id, step_name, role, position, status, started_at, child_run_id, step_error, result_text) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?9)",
        rusqlite::params![id, run_id, name, role, position, status, started, child_run_id, error],
    )
    .unwrap();
}

/// [`insert_test_wf_step`] for a completed step with `markers_out` and `structured_output`.
#[allow(clippy::too_many_arguments)]
pub fn insert_test_step_output(
    conn: &Connection,
    id: &str,
    run_id: &str,
    name: &str,
    role: &str,
    position: i64,
    started: &str,
    markers: &str,
    output: &str,
) {
    insert_test_wf_step(
        conn,
        id,
        run_id,
        name,
        role,
        "completed",
        position,
        started,
        None,
        None,
    );
    conn.execute(
        "UPDATE workflow_run_steps SET markers_out = ?2, structured_output = ?3 WHERE id = ?1",
        rusqlite::params![id, markers, output],
    )
    .unwrap();
}

/// The output of a `review-stop` that stopped on PR `pr` at `head`, showing one finding of
/// review 55.
pub fn test_review_stop_output(pr: u64, head: &str, incomplete: &str) -> String {
    serde_json::json!({
        "markers": ["stop_for_review"],
        "context": "c",
        "review_stop_pr": pr.to_string(),
        "review_stop_head": head,
        "review_stop_review_id": "55",
        "review_stop_incomplete": incomplete,
        "review_stop_findings": [{
            "reviewer": "Performance", "file": "src/a.rs", "line": 10,
            "severity": "warning", "message": "allocates"
        }],
    })
    .to_string()
}

/// The `review-stop` script step that stopped `run_id`, with `output`.
pub fn insert_test_review_stop(
    conn: &Connection,
    id: &str,
    run_id: &str,
    position: i64,
    started: &str,
    output: &str,
) {
    insert_test_step_output(
        conn,
        id,
        run_id,
        "review-stop",
        "script",
        position,
        started,
        r#"["stop_for_review"]"#,
        output,
    );
}

/// The `pushback-disputed` script step before `iterate-pr`'s pushback gate, with `output`
/// (it records the same fields as `review-stop`, [`test_review_stop_output`]).
pub fn insert_test_pushback_stop(
    conn: &Connection,
    id: &str,
    run_id: &str,
    position: i64,
    started: &str,
    output: &str,
) {
    insert_test_step_output(
        conn,
        id,
        run_id,
        "pushback-disputed",
        "script",
        position,
        started,
        r#"["needs_human"]"#,
        output,
    );
}

/// The `merge-gate` script step before `prepare-merge`'s `human_review` gate, with `output` (with
/// sign-off findings it records the same fields as `review-stop`, [`test_review_stop_output`]).
pub fn insert_test_merge_gate_stop(
    conn: &Connection,
    id: &str,
    run_id: &str,
    position: i64,
    started: &str,
    output: &str,
) {
    insert_test_step_output(
        conn,
        id,
        run_id,
        "merge-gate",
        "script",
        position,
        started,
        r#"["ask_person"]"#,
        output,
    );
}

/// A `human_approval` gate row. `approved_at` is set only by an approval.
#[allow(clippy::too_many_arguments)]
pub fn insert_test_approval_gate(
    conn: &Connection,
    id: &str,
    run_id: &str,
    position: i64,
    started: &str,
    status: &str,
    approved_by: Option<&str>,
    approved_at: Option<&str>,
    note: Option<&str>,
) {
    insert_test_gate(
        conn,
        "human_approval",
        id,
        run_id,
        position,
        started,
        status,
        approved_by,
        approved_at,
        note,
    );
}

/// A `human_review` gate row, as [`insert_test_approval_gate`].
#[allow(clippy::too_many_arguments)]
pub fn insert_test_pushback_gate(
    conn: &Connection,
    id: &str,
    run_id: &str,
    position: i64,
    started: &str,
    status: &str,
    approved_by: Option<&str>,
    approved_at: Option<&str>,
    note: Option<&str>,
) {
    insert_test_gate(
        conn,
        "human_review",
        id,
        run_id,
        position,
        started,
        status,
        approved_by,
        approved_at,
        note,
    );
}

#[allow(clippy::too_many_arguments)]
fn insert_test_gate(
    conn: &Connection,
    gate: &str,
    id: &str,
    run_id: &str,
    position: i64,
    started: &str,
    status: &str,
    approved_by: Option<&str>,
    approved_at: Option<&str>,
    note: Option<&str>,
) {
    insert_test_wf_step(
        conn, id, run_id, gate, "gate", status, position, started, None, None,
    );
    conn.execute(
        "UPDATE workflow_run_steps SET gate_type = ?5, gate_approved_by = ?2, \
         gate_approved_at = ?3, gate_feedback = ?4 WHERE id = ?1",
        rusqlite::params![id, approved_by, approved_at, note, gate],
    )
    .unwrap();
}

/// The `record-review-acceptance` script step that posted the review stop's acceptance.
pub fn insert_test_acceptance_record(
    conn: &Connection,
    id: &str,
    run_id: &str,
    position: i64,
    started: &str,
) {
    insert_test_record(
        conn,
        "record-review-acceptance",
        id,
        run_id,
        position,
        started,
    );
}

/// The `record-pushback-acceptance` script step, after the pushback gate.
pub fn insert_test_pushback_record(
    conn: &Connection,
    id: &str,
    run_id: &str,
    position: i64,
    started: &str,
) {
    insert_test_record(
        conn,
        "record-pushback-acceptance",
        id,
        run_id,
        position,
        started,
    );
}

/// The `record-approval` script step, after an approved merge gate that asked about findings.
pub fn insert_test_merge_record(
    conn: &Connection,
    id: &str,
    run_id: &str,
    position: i64,
    started: &str,
) {
    insert_test_record(conn, "record-approval", id, run_id, position, started);
}

/// The output of a `merge-gate` that asked a person to sign off the withheld review of PR `pr`
/// at `head` (#4649); `asked` false is a gate that asked only about something else.
pub fn test_withheld_gate_output(pr: u64, head: &str, asked: bool) -> String {
    let (pr, head) = if asked {
        (pr.to_string(), head.to_string())
    } else {
        (String::new(), String::new())
    };
    serde_json::json!({
        "markers": ["ask_person"],
        "context": "c",
        "asked_sign_off": asked.to_string(),
        "sign_off_pr": pr,
        "sign_off_head": head,
        "review_stop_pr": "", "review_stop_head": "", "review_stop_review_id": "",
        "review_stop_incomplete": "", "review_stop_findings": [], "review_stop_sign_offs": [],
    })
    .to_string()
}

/// The `record-approval` script step after an approved merge gate, as `record-gate-answer.sh`
/// records an answer it posted, with the head it signed off (empty when it asked for none).
pub fn insert_test_merge_answer(
    conn: &Connection,
    id: &str,
    run_id: &str,
    position: i64,
    started: &str,
    signed_off_sha: &str,
) {
    let output = serde_json::json!({
        "markers": ["answer_recorded"],
        "signed_off_sha": signed_off_sha,
        "accepted_findings_sha": "",
        "accepted_tests": [],
        "context": "c",
    })
    .to_string();
    insert_test_step_output(
        conn,
        id,
        run_id,
        "record-approval",
        "script",
        position,
        started,
        r#"["answer_recorded"]"#,
        &output,
    );
}

/// One record of a removed test a person accepted, as `record-review-acceptance` (`via`
/// `review_stop`), `record-pushback-acceptance` (`pushback`), `record-approval` (`merge_gate`,
/// #4381) and `accepted-tests` (`reply`) write it (#4312).
pub fn test_accepted_test(name: &str, via: &str, commit: &str) -> serde_json::Value {
    serde_json::json!({
        "file": "src/gates.rs", "name": name, "kind": "removed", "count": 1,
        "accepted_by": "devin", "accepted_at": "2026-01-01T00:05:30Z",
        "via": via, "commit": commit,
    })
}

/// Give a record step ([`insert_test_acceptance_record`], [`insert_test_pushback_record`],
/// [`insert_test_merge_record`]) the tests its acceptance covers.
pub fn set_test_accepted_tests(conn: &Connection, step_id: &str, tests: &[serde_json::Value]) {
    let output = serde_json::json!({ "accepted_tests": tests }).to_string();
    let changed = conn
        .execute(
            "UPDATE workflow_run_steps SET structured_output = ?2 WHERE id = ?1",
            rusqlite::params![step_id, output],
        )
        .unwrap();
    assert_eq!(changed, 1, "no step {step_id}");
}

/// The `accepted-tests` script step of a review-pr run of PR `pr`, with what replies accepted.
pub fn insert_test_reply_acceptances(
    conn: &Connection,
    id: &str,
    run_id: &str,
    pr: u64,
    started: &str,
    tests: &[serde_json::Value],
) {
    let output = serde_json::json!({
        "markers": [], "context": "c", "accepted_tests": [], "open_tests": [],
        "accepted_tests_listed": "true", "accepted_tests_pr": pr.to_string(),
        "reply_acceptances": tests,
    });
    insert_test_step_output(
        conn,
        id,
        run_id,
        "accepted-tests",
        "script",
        9,
        started,
        "[]",
        &output.to_string(),
    );
}

fn insert_test_record(
    conn: &Connection,
    step: &str,
    id: &str,
    run_id: &str,
    position: i64,
    started: &str,
) {
    insert_test_step_output(
        conn,
        id,
        run_id,
        step,
        "script",
        position,
        started,
        r#"["acceptance_recorded"]"#,
        "{}",
    );
}

/// Which run of a queue item holds the gate that [`seed_item_at_gate`] opens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GateIn {
    TicketRun,
    /// A child of the ticket run.
    ChildRun,
    MergeRun,
}

impl GateIn {
    pub const ALL: [GateIn; 3] = [GateIn::TicketRun, GateIn::ChildRun, GateIn::MergeRun];
}

/// Queue ticket `ticket` of `repo_id`, whose run waits at the `human_review` gate `gate-<ticket>`
/// in the run `place` says. Live engines drive its runs, so nothing reaps them. Returns the ID of
/// the run that holds the gate.
pub fn seed_item_at_gate(conn: &Connection, repo_id: &str, ticket: &str, place: GateIn) -> String {
    use crate::queue::{self, QueueState};
    let (own, child) = (format!("run-{ticket}"), format!("child-{ticket}"));
    let merge = format!("merge-{ticket}");
    for (id, workflow, parent) in [
        (&own, "ticket-to-pr", None),
        (&child, "iterate-pr", Some(&own)),
        (&merge, "verify-and-merge", None),
    ] {
        insert_test_wf_run(conn, id, workflow, "waiting", None);
        conn.execute(
            "UPDATE workflow_runs SET parent_workflow_run_id = ?2, \
             lease_until = datetime('now', '+1 hour') WHERE id = ?1",
            rusqlite::params![id, parent],
        )
        .unwrap();
    }
    let holder = match place {
        GateIn::TicketRun => &own,
        GateIn::ChildRun => &child,
        GateIn::MergeRun => &merge,
    };
    insert_test_pushback_gate(
        conn,
        &format!("gate-{ticket}"),
        holder,
        1,
        "2026-01-01T00:00:00Z",
        "waiting",
        None,
        None,
        None,
    );
    let item = queue::insert_item(conn, repo_id, ticket);
    queue::edit_item(conn, &item, |item| {
        item.workflow_run_id = Some(own.clone());
        if place == GateIn::MergeRun {
            item.state = QueueState::Merging;
            item.merge_run_id = Some(merge.clone());
        } else {
            item.state = QueueState::Gated;
        }
    })
    .unwrap();
    holder.clone()
}

/// Queue two new tickets of `repo_id` as a live runner (this process) leaves them when no slot
/// is free: the first item `gated` with `run_id` as its run, the second `running` with a place in
/// the `agent` pool, which has one. Returns both item ids.
pub fn seed_full_queue(conn: &Connection, repo_id: &str, run_id: &str) -> (String, String) {
    use crate::queue::{self, runkon::item::AGENT_POOL};
    let (held, busy) = queue_two_tickets(conn, repo_id);
    queue::edit_item(conn, &held, |item| {
        item.state = queue::QueueState::Gated;
        item.workflow_run_id = Some(run_id.to_string());
    })
    .unwrap();
    queue::set_state(conn, &busy, queue::QueueState::Running, None).unwrap();
    queue::fill_pool(conn, &PoolKey::new(AGENT_POOL), &item_holder(&busy));
    queue::seed_runner(conn, std::process::id(), "test", chrono::Duration::hours(1));
    (held, busy)
}

/// Queue two new tickets of `repo_id` with two merges under way: the first item `merging` with
/// `run_id` as its `verify-and-merge` run, the second `merging` with no run recorded yet, and the
/// place in the pool they share. Returns both item ids.
pub fn seed_busy_merge_lane(conn: &Connection, repo_id: &str, run_id: &str) -> (String, String) {
    use crate::queue::{self, runkon::merge_pool};
    let (held, busy) = queue_two_tickets(conn, repo_id);
    queue::edit_item(conn, &held, |item| {
        item.state = queue::QueueState::Merging;
        item.merge_run_id = Some(run_id.to_string());
    })
    .unwrap();
    queue::set_state(conn, &busy, queue::QueueState::Merging, None).unwrap();
    let slug = queue::get_item(conn, &busy).unwrap().repo_slug;
    queue::fill_pool(conn, &merge_pool(&slug, "main"), &item_holder(&busy));
    // The run's own definition, which has to have the step that lets it give its place up.
    let template = crate::workflow_template::get_embedded_template("verify-and-merge").unwrap();
    let def = crate::workflow::parse_workflow_str(&template.body, "<test>").unwrap();
    conn.execute(
        "UPDATE workflow_runs SET definition_snapshot = ?2 WHERE id = ?1",
        [run_id, &serde_json::to_string(&def).unwrap()],
    )
    .unwrap();
    (held, busy)
}

/// A queue item whose run is being started, as the holder of a place.
fn item_holder(item_id: &str) -> Holder {
    Holder::queue_item(item_id, "start")
}

fn queue_two_tickets(conn: &Connection, repo_id: &str) -> (String, String) {
    let config = crate::config::Config::default();
    let repo = crate::repo::RepoManager::new(conn, &config)
        .get_by_id(repo_id)
        .unwrap();
    let syncer = crate::tickets::TicketSyncer::new(conn);
    let tickets: Vec<_> = ["901", "902"]
        .iter()
        .map(|n| {
            syncer
                .upsert_tickets(repo_id, &[make_ticket(n, "queued")])
                .unwrap();
            syncer.get_by_source_id(repo_id, n).unwrap()
        })
        .collect();
    let items = crate::queue::add_items(conn, &repo, &tickets, "main", "ticket-to-pr")
        .unwrap()
        .added;
    (items[0].id.clone(), items[1].id.clone())
}

pub fn make_ticket(source_id: &str, title: &str) -> TicketInput {
    TicketInput {
        source_type: "github".to_string(),
        source_id: source_id.to_string(),
        title: title.to_string(),
        body: String::new(),
        state: "open".to_string(),
        labels: vec![],
        assignee: None,
        priority: None,
        url: String::new(),
        raw_json: None,
        label_details: vec![],
        blocked_by: vec![],
        children: vec![],
        parent: None,
        github_deps: None,
        issue_dates: None,
    }
}

/// A [`TicketFetch`](crate::tickets::TicketFetch) that never runs `gh`: GitHub sources return the
/// tickets given for their repo (`owner/name`), or none, and the repos given as failing fail. A
/// non-GitHub source returns none. It counts the fetches, and runs `during_fetch` inside each one
/// with the source's `owner/name`, so a test can hold a fetch open or probe the database then.
///
/// `Send + Sync`, so a server test can hand it to the API's ticket syncs.
///
/// The read of a GitHub source's closed issues goes through the real pager
/// ([`read_closed_issues`](crate::github::read_closed_issues)) with the pages given by
/// [`with_closed_page`](Self::with_closed_page) and [`failing_closed_page`](Self::failing_closed_page),
/// or one empty page when none is given.
#[derive(Default)]
pub struct StubTicketFetch {
    tickets: std::collections::HashMap<String, Vec<String>>,
    filed: std::collections::HashMap<(String, String), String>,
    failing: std::collections::HashMap<String, String>,
    closed_pages: std::collections::HashMap<String, Vec<ClosedPage>>,
    closed_since: std::sync::Mutex<Vec<chrono::DateTime<chrono::Utc>>>,
    closed_pages_read: std::sync::atomic::AtomicUsize,
    fetches: std::sync::atomic::AtomicUsize,
    #[allow(clippy::type_complexity)]
    during_fetch: Option<Box<dyn Fn(&str) + Send + Sync>>,
}

/// A page of [`StubTicketFetch`]'s closed issues: their nodes, or the error the page fails with.
type ClosedPage = std::result::Result<Vec<serde_json::Value>, String>;

/// The node of one closed issue as GitHub's GraphQL answers it in a page of
/// [`StubTicketFetch::with_closed_page`]: filed at `created_at`, closed at `closed_at` with the
/// `stateReason` `reason` (`None` for an old issue without one), labelled `labels`.
pub fn closed_issue_node(
    number: u64,
    created_at: &str,
    closed_at: &str,
    reason: Option<&str>,
    labels: &[&str],
) -> serde_json::Value {
    let labels: Vec<serde_json::Value> = labels
        .iter()
        .map(|l| serde_json::json!({ "name": l, "color": "ededed" }))
        .collect();
    serde_json::json!({
        "number": number,
        "title": format!("ticket {number}"),
        "body": "",
        "url": format!("https://github.com/o/r/issues/{number}"),
        "createdAt": created_at,
        "closedAt": closed_at,
        "stateReason": reason,
        "labels": { "nodes": labels },
        "assignees": { "nodes": [] },
    })
}

impl StubTicketFetch {
    /// `repo` (`owner/name`) has the open tickets `numbers`, each titled `ticket <n>`.
    pub fn with_tickets(mut self, repo: &str, numbers: &[&str]) -> Self {
        let numbers = numbers.iter().map(|n| n.to_string());
        self.tickets
            .entry(repo.to_string())
            .or_default()
            .extend(numbers);
        self
    }

    /// The open ticket `number` of `repo` (`owner/name`) was filed at `filed_at` (RFC 3339).
    pub fn filed(mut self, repo: &str, number: &str, filed_at: &str) -> Self {
        self.filed
            .insert((repo.to_string(), number.to_string()), filed_at.to_string());
        self
    }

    /// The read of the closed issues of `repo` (`owner/name`) has one page more, with `nodes`
    /// (see [`closed_issue_node`]).
    pub fn with_closed_page(mut self, repo: &str, nodes: Vec<serde_json::Value>) -> Self {
        self.closed_pages
            .entry(repo.to_string())
            .or_default()
            .push(Ok(nodes));
        self
    }

    /// The read of the closed issues of `repo` (`owner/name`) has one page more, which fails with
    /// `message`.
    pub fn failing_closed_page(mut self, repo: &str, message: &str) -> Self {
        self.closed_pages
            .entry(repo.to_string())
            .or_default()
            .push(Err(message.to_string()));
        self
    }

    /// The `since` of each read of closed issues, in order.
    pub fn closed_since(&self) -> Vec<chrono::DateTime<chrono::Utc>> {
        self.closed_since.lock().unwrap().clone()
    }

    /// How many pages of closed issues were asked for.
    pub fn closed_pages_read(&self) -> usize {
        self.closed_pages_read
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    /// The fetch of `repo` (`owner/name`) fails with `message`.
    pub fn failing(mut self, repo: &str, message: &str) -> Self {
        self.failing.insert(repo.to_string(), message.to_string());
        self
    }

    /// Run `hook` inside each fetch, before it returns, with the source's `owner/name`.
    pub fn during_fetch(mut self, hook: impl Fn(&str) + Send + Sync + 'static) -> Self {
        self.during_fetch = Some(Box::new(hook));
        self
    }

    /// How many fetches were made.
    pub fn fetches(&self) -> usize {
        self.fetches.load(std::sync::atomic::Ordering::SeqCst)
    }
}

impl crate::tickets::TicketFetch for StubTicketFetch {
    fn token(&self, _config: &crate::config::Config, _repo_owner: &str) -> Option<String> {
        None
    }

    fn current_remote(
        &self,
        _conn: &Connection,
        repo: crate::tickets::RepoTarget<'_>,
        _token: Option<&str>,
    ) -> String {
        repo.remote_url.to_string()
    }

    fn fetch(
        &self,
        source: &crate::ticket_source::TicketSource,
        _token: Option<&str>,
    ) -> crate::error::Result<Vec<TicketInput>> {
        self.fetches
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let crate::ticket_source::TicketSource::GitHub(cfg) = source else {
            return Ok(Vec::new());
        };
        let name = format!("{}/{}", cfg.owner, cfg.repo);
        if let Some(hook) = &self.during_fetch {
            hook(&name);
        }
        if let Some(message) = self.failing.get(&name) {
            return Err(crate::error::ConductorError::TicketSync(message.clone()));
        }
        let numbers = self
            .tickets
            .get(&name)
            .map(Vec::as_slice)
            .unwrap_or_default();
        Ok(numbers
            .iter()
            .map(|n| TicketInput {
                // As the open sync does: an open issue has no closing date.
                issue_dates: Some(crate::tickets::IssueDates {
                    filed_at: self.filed.get(&(name.clone(), n.clone())).cloned(),
                    closed_at: None,
                    closed_as: None,
                }),
                ..make_ticket(n, &format!("ticket {n}"))
            })
            .collect())
    }

    fn fetch_closed(
        &self,
        source: &crate::ticket_source::TicketSource,
        since: chrono::DateTime<chrono::Utc>,
        _token: Option<&str>,
    ) -> crate::error::Result<Vec<TicketInput>> {
        let crate::ticket_source::TicketSource::GitHub(cfg) = source else {
            return Ok(Vec::new());
        };
        self.closed_since.lock().unwrap().push(since);
        let name = format!("{}/{}", cfg.owner, cfg.repo);
        let empty = vec![Ok(Vec::new())];
        let pages = match self.closed_pages.get(&name) {
            Some(pages) if !pages.is_empty() => pages,
            _ => &empty,
        };
        crate::github::read_closed_issues(|after| {
            self.closed_pages_read
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let index: usize = after.map_or(0, |c| c.parse().unwrap());
            let nodes = pages[index]
                .clone()
                .map_err(crate::error::ConductorError::TicketSync)?;
            let more = index + 1 < pages.len();
            Ok(serde_json::json!({ "data": { "repository": { "issues": {
                "pageInfo": {
                    "hasNextPage": more,
                    "endCursor": more.then(|| (index + 1).to_string()),
                },
                "nodes": nodes,
            } } } }))
        })
    }
}

/// Build a `ProviderContext` for item-provider unit tests.
pub fn make_provider_ctx<'a>(
    conn: &'a rusqlite::Connection,
    config: &'a crate::config::Config,
) -> crate::workflow::item_provider::ProviderContext<'a> {
    crate::workflow::item_provider::ProviderContext { conn, config }
}

/// Create an agent run attached to worktree `w1` and return its id.
///
/// Used in tests that need a parent run id before creating workflow runs.
pub fn make_agent_parent_id(conn: &Connection) -> String {
    let agent_mgr = crate::agent::AgentManager::new(conn);
    agent_mgr
        .create_run(Some("w1"), "workflow", None)
        .unwrap()
        .id
}

/// Create a workflow run + foreach step and return the step id.
///
/// Suitable for tests that need a fan-out step to attach items to (e.g. dependency edge tests).
pub fn make_foreach_step(conn: &Connection) -> String {
    let parent_id = make_agent_parent_id(conn);
    let run = crate::workflow::create_workflow_run(
        conn,
        "test-wf",
        Some("w1"),
        &parent_id,
        false,
        "manual",
        None,
    )
    .unwrap();
    crate::workflow::insert_step(conn, &run.id, "foreach-step", "foreach", false, 0, 0).unwrap()
}

/// `setup_db()` + an agent_run `ar1` attached to worktree `w1`.
///
/// Provides everything in `setup_db()` plus:
/// - agent_run `ar1` (worktree `w1`, status `running`)
pub fn setup_db_with_agent_run() -> Connection {
    let conn = setup_db();
    insert_test_agent_run(&conn, "ar1", "w1");
    conn
}

/// A workflow step seeded by [`seed_step_with_agent_run`].
pub struct SeededStep {
    pub step_id: String,
    pub child_run_id: String,
    pub log_path: std::path::PathBuf,
}

/// Insert a step of `wf_run_id` linked to a new agent run whose log file holds `log`
/// and whose stored `result_text` is `stored_result`. The caller removes `log_path`.
/// Needs a worktree `w1` (see [`setup_db`]).
#[allow(clippy::too_many_arguments)]
pub fn seed_step_with_agent_run(
    conn: &Connection,
    wf_run_id: &str,
    step_name: &str,
    iteration: i64,
    status: crate::workflow::WorkflowStepStatus,
    step_error: Option<&str>,
    stored_result: Option<&str>,
    log: &str,
) -> SeededStep {
    let mgr = crate::agent::AgentManager::new(conn);
    let child = mgr.create_run(Some("w1"), "child", None).unwrap();
    let log_path = ensure_agent_log_dir().join(format!("test-seed-{}.log", child.id));
    std::fs::write(&log_path, log).unwrap();
    mgr.update_run_log_file(&child.id, log_path.to_str().unwrap())
        .unwrap();
    if stored_result.is_some() {
        mgr.update_run_completed(
            &child.id,
            None,
            stored_result,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap();
    }
    let step_id =
        crate::workflow::insert_step(conn, wf_run_id, step_name, "actor", false, 0, iteration)
            .unwrap();
    crate::workflow::update_step_status_full(
        conn,
        &step_id,
        status,
        Some(&child.id),
        None,
        None,
        None,
        None,
        None,
        step_error,
    )
    .unwrap();
    SeededStep {
        step_id,
        child_run_id: child.id,
        log_path,
    }
}

/// Returns the agent log dir, creating it if necessary.
pub fn ensure_agent_log_dir() -> std::path::PathBuf {
    let dir = crate::config::agent_log_dir();
    std::fs::create_dir_all(&dir).ok();
    dir
}

/// A file-based test database with migrations applied and foreign keys on. Unlike
/// [`TestDb::open`], its connection doesn't come from [`db::open_database`].
pub fn create_file_test_db() -> (TestDb, Connection) {
    let test_db = TestDb::new();
    seed_test_db_file(test_db.path());
    let mut conn = Connection::open(test_db.path()).unwrap();
    conn.execute_batch("PRAGMA foreign_keys = ON;").unwrap();
    db::install_profilers(&mut conn);
    (test_db, conn)
}

/// Create `<home>/conductor.db` with repo `r1`/`hook-repo` and an active
/// worktree `w1`/`hook-wt` at `/tmp/ws/hook-wt` (session-hook test fixture).
pub fn seed_hook_db(home: &std::path::Path) -> Connection {
    let conn = open_test_db_file(&home.join("conductor.db"));
    insert_test_repo(&conn, "r1", "hook-repo", "/tmp/hook-repo");
    insert_test_worktree(&conn, "w1", "r1", "hook-wt", "/tmp/ws/hook-wt");
    conn
}

/// `SELECT COUNT(*)` over `table`.
pub fn count_rows(conn: &Connection, table: &str) -> i64 {
    conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
        .unwrap()
}

static ISOLATED_HOME: OnceLock<PathBuf> = OnceLock::new();

/// The temp folder of this test process, `ct-*`, made by [`isolate_conductor_home`].
static TEST_TMP: OnceLock<PathBuf> = OnceLock::new();

/// The temp folder the test processes share, before [`isolate_conductor_home`] pointed
/// `TMPDIR` at the process's own folder.
static SHARED_TMP: OnceLock<PathBuf> = OnceLock::new();

/// Carries the shared temp folder to test processes that a test starts, so they don't take the
/// parent's `ct-*` folder for it.
const SHARED_TMP_VAR: &str = "CONDUCTOR_TEST_SHARED_TMPDIR";

/// The file in a test process's `ct-*` folder that names the test. The leftover check
/// (`scripts/check-test-leftovers.sh`) prints it next to anything left in the folder.
pub const TEST_NAME_FILE: &str = ".conductor-test";

/// The temp folder shared by all test processes: where the database templates live. Outside a
/// test binary's isolation hook it is `std::env::temp_dir()`.
fn shared_temp_dir() -> PathBuf {
    SHARED_TMP.get().cloned().unwrap_or_else(std::env::temp_dir)
}

/// The test a process runs, for [`TEST_NAME_FILE`]: the binary's name without cargo's
/// `-<hash>`, followed by the test's name when `args` (without the program) hold `--exact`, as
/// nextest gives them to run one test per process. Under `cargo test`, the binary alone.
pub fn test_process_name(exe: &Path, args: &[String]) -> String {
    let stem = exe
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "unknown test binary".to_string());
    let binary = match stem.rsplit_once('-') {
        Some((name, hash))
            if !name.is_empty()
                && hash.len() >= 8
                && hash.chars().all(|c| c.is_ascii_hexdigit()) =>
        {
            name.to_string()
        }
        _ => stem,
    };
    if !args.iter().any(|a| a == "--exact") {
        return binary;
    }
    // libtest's options that take a value as the next argument.
    const WITH_VALUE: &[&str] = &[
        "--test-threads",
        "--skip",
        "--logfile",
        "--format",
        "--color",
        "--shuffle-seed",
        "-Z",
    ];
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        if WITH_VALUE.contains(&arg.as_str()) {
            rest.next();
        } else if !arg.starts_with('-') {
            return format!("{binary} {arg}");
        }
    }
    binary
}

/// Point `TMPDIR` at a `ct-*` folder of this process's own, in the shared temp folder, with a
/// [`TEST_NAME_FILE`] naming the test (#4431). Anything the test leaves in its temp folder then
/// says which test left it. Gives up quietly when the folder can't be made: it must never fail
/// the binary.
fn isolate_temp_dir() {
    let shared = match std::env::var_os(SHARED_TMP_VAR).filter(|v| !v.is_empty()) {
        Some(shared) => PathBuf::from(shared),
        None => {
            let shared = std::env::temp_dir();
            std::env::set_var(SHARED_TMP_VAR, &shared);
            shared
        }
    };
    let _ = SHARED_TMP.set(shared.clone());
    let Ok(dir) = tempfile::Builder::new().prefix("ct-").tempdir_in(&shared) else {
        return;
    };
    let dir = dir.keep();
    let exe = std::env::current_exe().unwrap_or_default();
    // `args_os`: `args` panics on an argument that isn't UTF-8.
    let args: Vec<String> = std::env::args_os()
        .skip(1)
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    let name = test_process_name(&exe, &args);
    if std::fs::write(dir.join(TEST_NAME_FILE), format!("{name}\n")).is_err() {
        let _ = std::fs::remove_dir_all(&dir);
        return;
    }
    std::env::set_var("TMPDIR", &dir);
    #[cfg(windows)]
    {
        std::env::set_var("TMP", &dir);
        std::env::set_var("TEMP", &dir);
    }
    let _ = TEST_TMP.set(dir);
}

/// Remove the folder [`isolate_temp_dir`] made, but only when nothing but its
/// [`TEST_NAME_FILE`] is left in it. Anything else stays, with the file that names the test,
/// for the leftover check to find. Never panics, because it runs in a destructor.
fn cleanup_temp_dir(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let only_the_name = entries
        .map(|e| e.map(|e| e.file_name()))
        .all(|name| name.is_ok_and(|name| name == TEST_NAME_FILE));
    if only_the_name {
        let _ = std::fs::remove_file(dir.join(TEST_NAME_FILE));
        let _ = std::fs::remove_dir(dir);
    }
}

/// Re-export so [`isolate_test_home!`] can reach `ctor` from downstream crates.
#[doc(hidden)]
pub use ctor as __ctor;

/// Whether `CONDUCTOR_HOME` must be replaced with a temp dir: it is unset,
/// empty, or points at the real `~/.conductor`.
fn should_isolate(existing: Option<std::ffi::OsString>, real: Option<PathBuf>) -> bool {
    match existing.filter(|h| !h.is_empty()) {
        None => true,
        Some(existing) => Some(PathBuf::from(existing)) == real,
    }
}

/// Point `CONDUCTOR_HOME` at a per-process temp dir so tests never touch the
/// real `~/.conductor` (#3172).
///
/// Call from a `#[ctor::ctor]` in every test binary (use [`isolate_test_home!`]):
/// it must run before `conductor_dir()` caches its result. A `CONDUCTOR_HOME`
/// that is already set to something other than the real home is left alone.
///
/// An inherited `CONDUCTOR_DB_PATH` is always removed: it wins over `CONDUCTOR_HOME`, so
/// `config::db_path()` would still reach the database it names (#3828). A test that needs the
/// variable sets it itself.
///
/// Xcode's real DerivedData folder is turned off as well, whatever `CONDUCTOR_HOME` is (#4333).
///
/// `TMPDIR` is pointed at a `ct-*` folder of the process's own, which names the test in its
/// [`TEST_NAME_FILE`], and the isolated home is made in it (#4431).
pub fn isolate_conductor_home() {
    crate::worktree::derived_data::turn_off_default_dir();
    // Runs pre-main, before any other thread exists, so changing the environment is race-free.
    std::env::remove_var("CONDUCTOR_DB_PATH");
    isolate_temp_dir();
    let real = dirs::home_dir().map(|h| h.join(".conductor"));
    if !should_isolate(std::env::var_os("CONDUCTOR_HOME"), real) {
        return;
    }
    let dir = tempfile::Builder::new()
        .prefix("conductor-test-home-")
        .tempdir()
        .expect("create isolated CONDUCTOR_HOME")
        .keep();
    std::env::set_var("CONDUCTOR_HOME", &dir);
    let _ = ISOLATED_HOME.set(dir);
}

/// Remove the temp dir created by [`isolate_conductor_home`], if any, then the process's
/// `ct-*` folder when nothing else is left in it.
/// Call from a `#[ctor::dtor]` in every test binary.
pub fn cleanup_isolated_conductor_home() {
    if let Some(dir) = ISOLATED_HOME.get() {
        remove_test_dir(dir);
    }
    if let Some(dir) = TEST_TMP.get() {
        cleanup_temp_dir(dir);
    }
}

/// Install the `CONDUCTOR_HOME` isolation hook (ctor + dtor) in a test binary.
/// Requires the `test-helpers` feature of `conductor-core`.
#[macro_export]
macro_rules! isolate_test_home {
    () => {
        mod test_home_init {
            #[$crate::test_helpers::__ctor::ctor(crate_path = $crate::test_helpers::__ctor)]
            fn init() {
                $crate::test_helpers::isolate_conductor_home();
            }

            #[$crate::test_helpers::__ctor::dtor(crate_path = $crate::test_helpers::__ctor)]
            fn fini() {
                $crate::test_helpers::cleanup_isolated_conductor_home();
            }
        }
    };
}

#[cfg(test)]
mod isolate_home_tests {
    use super::*;
    use std::ffi::OsString;

    fn real() -> Option<PathBuf> {
        Some(PathBuf::from("/home/u/.conductor"))
    }

    #[test]
    fn isolates_when_unset() {
        assert!(should_isolate(None, real()));
    }

    #[test]
    fn isolates_when_empty() {
        assert!(should_isolate(Some(OsString::new()), real()));
    }

    #[test]
    fn isolates_when_real_home() {
        assert!(should_isolate(
            Some(OsString::from("/home/u/.conductor")),
            real()
        ));
    }

    #[test]
    fn leaves_custom_path_alone() {
        assert!(!should_isolate(Some(OsString::from("/tmp/custom")), real()));
    }

    #[test]
    fn isolates_when_real_home_unknown_but_unset() {
        assert!(should_isolate(None, None));
        assert!(!should_isolate(Some(OsString::from("/tmp/x")), None));
    }

    fn args(args: &[&str]) -> Vec<String> {
        args.iter().map(|a| a.to_string()).collect()
    }

    /// nextest runs one test per process with `--exact <name>`: the name is the binary's,
    /// without cargo's hash, and the test's.
    #[test]
    fn test_process_name_of_a_nextest_process() {
        let exe = Path::new("/t/target/debug/deps/cli_tests-0123456789abcdef");
        assert_eq!(
            test_process_name(
                exe,
                &args(&[
                    "--exact",
                    "workflow_run_background_accepts_a_worktree_path",
                    "--nocapture"
                ])
            ),
            "cli_tests workflow_run_background_accepts_a_worktree_path"
        );
    }

    /// The test's name is found also after other options, and not taken from an option's value.
    #[test]
    fn test_process_name_with_args_in_another_order() {
        let exe = Path::new("/t/deps/conductor_core-0123456789abcdef");
        assert_eq!(
            test_process_name(
                exe,
                &args(&[
                    "--nocapture",
                    "--test-threads",
                    "1",
                    "queue::tests::a_test",
                    "--exact"
                ])
            ),
            "conductor_core queue::tests::a_test"
        );
    }

    /// Without `--exact` (plain `cargo test`) the process runs many tests: the binary names it.
    #[test]
    fn test_process_name_without_exact_is_the_binary() {
        let exe = Path::new("/t/deps/cli_tests-0123456789abcdef");
        assert_eq!(test_process_name(exe, &args(&[])), "cli_tests");
        assert_eq!(
            test_process_name(exe, &args(&["workflow_run", "--nocapture"])),
            "cli_tests"
        );
        // A name without cargo's hash stays whole.
        assert_eq!(
            test_process_name(Path::new("/bin/my-tool"), &args(&[])),
            "my-tool"
        );
    }

    /// The hook gave this process a temp folder of its own, which names the test, with the
    /// isolated home in it.
    #[test]
    fn hook_sets_a_named_temp_folder() {
        let tmp = std::env::temp_dir();
        assert!(
            tmp.file_name()
                .is_some_and(|n| n.to_string_lossy().starts_with("ct-")),
            "TMPDIR is not a ct-* folder: {}",
            tmp.display()
        );
        let name = std::fs::read_to_string(tmp.join(TEST_NAME_FILE)).unwrap();
        assert!(name.starts_with("conductor_core"), "{name:?}");
        // A `CONDUCTOR_HOME` set outside the test is left alone, so only a home the hook made
        // is in the folder.
        if let Some(home) = ISOLATED_HOME.get() {
            assert!(
                home.starts_with(&tmp),
                "{} is not in {}",
                home.display(),
                tmp.display()
            );
        }
    }

    /// The folder is removed when only its name file is left, and kept, with the name, when
    /// anything else is.
    #[test]
    fn the_temp_folder_is_removed_only_when_empty() {
        let parent = tempfile::tempdir().unwrap();
        let empty = parent.path().join("ct-empty");
        std::fs::create_dir(&empty).unwrap();
        std::fs::write(empty.join(TEST_NAME_FILE), "t\n").unwrap();
        cleanup_temp_dir(&empty);
        assert!(!empty.exists());

        let left = parent.path().join("ct-left");
        std::fs::create_dir_all(left.join(".tmpX")).unwrap();
        std::fs::write(left.join(TEST_NAME_FILE), "t\n").unwrap();
        std::fs::write(left.join(".tmpX/conductor.db-wal"), "").unwrap();
        cleanup_temp_dir(&left);
        assert!(left.join(TEST_NAME_FILE).exists());
        assert!(left.join(".tmpX/conductor.db-wal").exists());
    }

    /// The ctor hook ran for this test binary: `CONDUCTOR_HOME` is set, is not
    /// the real home, and exists on disk.
    #[test]
    fn hook_sets_isolated_home() {
        let home = PathBuf::from(std::env::var_os("CONDUCTOR_HOME").expect("CONDUCTOR_HOME set"));
        assert_ne!(
            Some(home.clone()),
            dirs::home_dir().map(|h| h.join(".conductor"))
        );
        assert!(home.is_dir());
    }

    /// The ctor hook removes an inherited `CONDUCTOR_DB_PATH`, also when `CONDUCTOR_HOME` is
    /// already isolated. Checked in a child process that runs only this test, because other
    /// tests in this process set the variable.
    #[test]
    fn hook_clears_inherited_db_path() {
        const CHILD: &str = "CONDUCTOR_TEST_DB_PATH_CHILD";
        if std::env::var_os(CHILD).is_some() {
            assert_eq!(std::env::var_os("CONDUCTOR_DB_PATH"), None);
            return;
        }
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "test_helpers::isolate_home_tests::hook_clears_inherited_db_path",
            ])
            .env(CHILD, "1")
            .env("CONDUCTOR_DB_PATH", "/nonexistent/inherited.db")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success() && stdout.contains("1 passed"),
            "stdout: {stdout}\nstderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[cfg(test)]
mod template_tests {
    use super::*;

    fn schema_dump(conn: &Connection) -> Vec<(String, String, String, Option<String>)> {
        let mut stmt = conn
            .prepare("SELECT type, name, tbl_name, sql FROM sqlite_master ORDER BY type, name")
            .unwrap();
        let rows = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        rows
    }

    fn fk_state(conn: &Connection) -> i64 {
        conn.query_row("PRAGMA foreign_keys", [], |r| r.get(0))
            .unwrap()
    }

    #[test]
    fn template_matches_fresh_migration() {
        let fresh = Connection::open_in_memory().unwrap();
        db::migrations::run(&fresh).unwrap();
        let copy = create_test_conn();
        assert_eq!(schema_dump(&copy), schema_dump(&fresh));
        let version: i64 = copy
            .query_row(
                "SELECT CAST(value AS INTEGER) FROM _conductor_meta WHERE key = 'schema_version'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(version, db::migrations::LATEST_SCHEMA_VERSION as i64);
    }

    #[test]
    fn create_test_conn_has_foreign_keys_on() {
        assert_eq!(fk_state(&create_test_conn()), 1);
    }

    #[test]
    fn create_test_conn_fk_off_has_foreign_keys_off() {
        assert_eq!(fk_state(&create_test_conn_fk_off()), 0);
    }

    #[test]
    fn template_is_shared_file_outside_conductor_home() {
        let path = template_path().expect("test binary can be keyed");
        assert!(!path.starts_with(crate::config::conductor_dir()));
        if let Some(home) = dirs::home_dir() {
            assert!(!path.starts_with(home.join(".conductor")));
        }
    }

    #[test]
    fn copies_are_independent() {
        let a = create_test_conn();
        insert_test_repo(&a, "r1", "a", "/tmp/a");
        assert_eq!(count_rows(&a, "repos"), 1);
        assert_eq!(count_rows(&create_test_conn(), "repos"), 0);
    }

    #[test]
    fn open_test_db_file_on_empty_tempfile() {
        let tmp = TestDb::new();
        let conn = open_test_db_file(tmp.path());
        let mode: String = conn
            .query_row("PRAGMA journal_mode", [], |r| r.get(0))
            .unwrap();
        assert_eq!(mode.to_lowercase(), "wal");
        assert_eq!(count_rows(&conn, "repos"), 0);
        assert_eq!(
            db::connection_db_path(&conn).and_then(|p| p.canonicalize().ok()),
            tmp.path().canonicalize().ok(),
            "connection_db_path should return the file path"
        );
    }

    #[test]
    #[should_panic(expected = "refuses a populated database")]
    fn seed_test_db_file_refuses_populated_db() {
        let tmp = TestDb::new();
        seed_test_db_file(tmp.path());
        seed_test_db_file(tmp.path());
    }
}

#[cfg(test)]
mod test_db_tests {
    use super::*;

    #[test]
    fn a_test_db_has_a_folder_of_its_own() {
        let test_db = TestDb::new();
        assert_eq!(std::fs::metadata(test_db.path()).unwrap().len(), 0);
        let folder = test_db.path().parent().unwrap();
        assert_ne!(
            folder.canonicalize().unwrap(),
            std::env::temp_dir().canonicalize().unwrap()
        );
    }

    #[test]
    fn dropping_a_test_db_removes_the_side_files_of_an_open_connection() {
        let (test_db, conn) = TestDb::open();
        insert_test_repo(&conn, "r1", "a", "/tmp/a");
        let path = test_db.path().to_path_buf();
        let folder = path.parent().unwrap().to_path_buf();
        assert!(folder.join("test.db-wal").exists());
        assert!(folder.join("test.db-shm").exists());

        drop(test_db);
        assert!(!folder.exists());
        drop(conn);
        assert!(!folder.exists());
    }

    #[test]
    fn opening_a_dropped_test_db_fails_and_creates_nothing() {
        let test_db = TestDb::new();
        let path = test_db.path().to_path_buf();
        drop(test_db);
        assert!(Connection::open(&path).is_err());
        assert!(db::open_database(&path).is_err());
        assert!(!path.parent().unwrap().exists());
    }
}

/// Write a minimal `verify-and-merge` definition under `dir`, with or without the `sign_off`
/// input (templates older than 1.5.0 lack it), so queue tests can load it.
pub fn write_merge_def(dir: &std::path::Path, with_sign_off: bool) {
    write_merge_def_with_inputs(
        dir,
        if with_sign_off {
            "sign_off default = \"false\""
        } else {
            "confirm boolean"
        },
    );
}

/// [`write_merge_def`] with both `sign_off` and `ask_sign_off`, as templates since 1.9.0 have.
pub fn write_merge_def_that_asks(dir: &std::path::Path) {
    write_merge_def_with_inputs(
        dir,
        "sign_off default = \"false\"\n    ask_sign_off default = \"false\"",
    );
}

fn write_merge_def_with_inputs(dir: &std::path::Path, input: &str) {
    let wf_dir = dir.join(".conductor").join("workflows");
    std::fs::create_dir_all(&wf_dir).unwrap();
    std::fs::write(
        wf_dir.join("verify-and-merge.wf"),
        format!(
            "workflow verify-and-merge {{\n  meta {{\n    description = \"test\"\n    trigger = \"manual\"\n    targets = [\"worktree\"]\n  }}\n  inputs {{\n    {input}\n  }}\n  script check {{\n    run = \"true.sh\"\n  }}\n}}\n"
        ),
    )
    .unwrap();
}

/// Run `git -C <dir> <args>` with no global or system config, a fixed identity, signing off
/// and `main` as the default branch; panics on failure. For building test repos.
pub fn git_fixture(dir: &Path, args: &[&str]) {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        .args(["-c", "commit.gpgsign=false", "-c", "tag.gpgsign=false"])
        .args(["-c", "init.defaultBranch=main"])
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// `git init` in `dir` and add an `origin` remote pointing at `url`.
pub fn checkout_with_origin(dir: &Path, url: &str) {
    git_fixture(dir, &["init", "-q"]);
    git_fixture(dir, &["remote", "add", "origin", url]);
}

/// Build `<root>/<name>.git`, a bare repo cloned from a one-commit seed work tree
/// at `<root>/seed`. Returns the bare repo's path.
pub fn bare_remote_with_commit(root: &Path, name: &str) -> String {
    let seed = root.join("seed");
    std::fs::create_dir_all(&seed).unwrap();
    git_fixture(&seed, &["init", "-q"]);
    git_fixture(&seed, &["commit", "-q", "--allow-empty", "-m", "init"]);
    let bare = root.join(format!("{name}.git"));
    let bare_str = bare.to_string_lossy().to_string();
    git_fixture(root, &["clone", "-q", "--bare", "seed", &bare_str]);
    bare_str
}

/// Write `content` to `root/rel`, creating parent directories.
pub fn write_fixture(root: &Path, rel: &str, content: impl AsRef<[u8]>) {
    let p = root.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, content).unwrap();
}

/// A checkout at `<root>/checkout` that lags its bare origin `<root>/origin.git` (#3979): the
/// checkout's `main` pins pipeline base `0.32.0` and has a `qualify-ticket-comment` without the
/// `queue_blockers` input; a later commit on origin (pushed from `<root>/other`) pins `0.33.1`
/// and adds the input. The checkout also tracks `notes.txt`, for a test to dirty. Returns the
/// checkout's path.
pub fn lagging_checkout(root: &Path) -> PathBuf {
    let def = |blockers: &str| {
        format!(
            "workflow qualify-ticket-comment {{\n  meta {{\n    description = \"test\"\n    \
             trigger = \"manual\"\n    targets = [\"ticket\"]\n  }}\n  inputs {{\n    \
             ticket_id required{blockers}\n  }}\n  script check {{\n    run = \"true.sh\"\n  }}\n}}\n"
        )
    };
    let def_path = ".conductor/workflows/qualify-ticket-comment.wf";
    let bare = bare_remote_with_commit(root, "origin");
    git_fixture(root, &["clone", "-q", &bare, "checkout"]);
    let checkout = root.join("checkout");
    write_fixture(&checkout, ".conductor/pipeline.toml", "base = \"0.32.0\"\n");
    write_fixture(&checkout, def_path, def(""));
    write_fixture(&checkout, "notes.txt", "notes\n");
    git_fixture(&checkout, &["add", "-A"]);
    git_fixture(&checkout, &["commit", "-q", "-m", "pin 0.32.0"]);
    git_fixture(&checkout, &["push", "-q", "origin", "HEAD:main"]);

    git_fixture(root, &["clone", "-q", &bare, "other"]);
    let other = root.join("other");
    write_fixture(&other, ".conductor/pipeline.toml", "base = \"0.33.1\"\n");
    write_fixture(&other, def_path, def("\n    queue_blockers default = \"\""));
    git_fixture(&other, &["add", "-A"]);
    git_fixture(&other, &["commit", "-q", "-m", "pin 0.33.1"]);
    git_fixture(&other, &["push", "-q", "origin", "HEAD:main"]);
    checkout
}

/// The commit `rev` names in the repo at `dir`.
pub fn git_rev(dir: &Path, rev: &str) -> String {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["rev-parse", rev])
        .output()
        .unwrap();
    assert!(out.status.success(), "git rev-parse {rev}");
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// The worktree repo-layer scenarios (#3568), shared by every artifact loader. `write` puts
/// one artifact whose content is the given marker under `<root>/.conductor/<subdir>`, and
/// `load(worktree, checkout, base)` returns the marker of the copy a lookup finds.
///
/// A worktree with its own `.conductor/` but no copy falls through to the base, past a stale
/// checkout copy; one without `.conductor/` still finds the checkout's copy.
pub fn assert_worktree_layer_order(
    subdir: &str,
    write: impl Fn(&Path, &str),
    load: impl Fn(&Path, &Path, &Path) -> String,
) {
    let tree = |marker: Option<&str>| {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".conductor").join(subdir)).unwrap();
        if let Some(m) = marker {
            write(dir.path(), m);
        }
        dir
    };

    let (checkout, wt, base) = (tree(Some("stale")), tree(None), tree(Some("base")));
    assert_eq!(
        load(wt.path(), checkout.path(), base.path()),
        "base",
        "the base copy must win over a stale checkout copy"
    );

    let bare_wt = tempfile::tempdir().unwrap();
    assert_eq!(
        load(bare_wt.path(), checkout.path(), base.path()),
        "stale",
        "a worktree without .conductor/ still finds the checkout's copy"
    );
}

/// Registers a private repo `secret-app` (acme/secret-app) and a public one `open-lib`
/// (devco/open-lib), and returns a visibility source that says so.
pub fn register_private_and_public(
    conn: &Connection,
    config: &crate::config::Config,
) -> crate::private_names::FixedVisibility {
    use crate::private_names::{FixedVisibility, RepoVisibility};
    let mgr = crate::repo::RepoManager::new(conn, config);
    mgr.register(
        "secret-app",
        "/tmp/secret-app",
        "git@github.com:acme/secret-app.git",
        None,
    )
    .expect("register private repo");
    mgr.register(
        "open-lib",
        "/tmp/open-lib",
        "https://github.com/devco/open-lib",
        None,
    )
    .expect("register public repo");
    FixedVisibility::default()
        .with("acme/secret-app", RepoVisibility::Private)
        .with("devco/open-lib", RepoVisibility::Public)
}
