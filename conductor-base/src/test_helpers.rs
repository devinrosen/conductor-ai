//! The helpers of the tests that need nothing above the basic modules: test databases, fixtures
//! and the isolation of a test process from the real conductor home. `conductor-core` re-exports
//! them beside its own (`conductor_core::test_helpers`).

use rusqlite::{Connection, OpenFlags};

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

use crate::db;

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

pub fn insert_test_worktree(conn: &Connection, id: &str, repo_id: &str, slug: &str, path: &str) {
    conn.execute(
        "INSERT INTO worktrees (id, repo_id, slug, branch, path, status, created_at) \
         VALUES (:id, :repo_id, :slug, 'feat/test', :path, 'active', '2024-01-01T00:00:00Z')",
        rusqlite::named_params! { ":id": id, ":repo_id": repo_id, ":slug": slug, ":path": path },
    )
    .unwrap();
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
/// `TMPDIR` is pointed at a `ct-*` folder of the process's own, which names the test in its
/// [`TEST_NAME_FILE`], and the isolated home is made in it (#4431).
pub fn isolate_conductor_home() {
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
/// For this crate's own test binary: those of the other crates use `conductor_core::isolate_test_home!`,
/// which also turns off Xcode's real DerivedData folder.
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
        assert!(name.starts_with("conductor_base"), "{name:?}");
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
}

#[cfg(test)]
mod template_tests {
    use super::*;

    fn fk_state(conn: &Connection) -> i64 {
        conn.query_row("PRAGMA foreign_keys", [], |r| r.get(0))
            .unwrap()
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

/// Write `content` to `root/rel`, creating parent directories.
pub fn write_fixture(root: &Path, rel: &str, content: impl AsRef<[u8]>) {
    let p = root.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, content).unwrap();
}
