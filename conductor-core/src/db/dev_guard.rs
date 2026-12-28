//! A debug build refuses to migrate the real database (#4601).
//!
//! The first binary with a new migration that opens `~/.conductor/conductor.db` migrates it and
//! locks out every older installed binary (`docs/architecture.md`, "Schema compatibility"). A
//! debug build is a branch's build, never an installed one, so before anything is migrated each
//! opener that migrates asks [`DevGuard`] whether the file is the default database of the user's
//! home with a schema older than the build's, and refuses it then. Release builds compile the
//! check in but leave it off, so `install-cli.sh` and `finish.sh` migrate as before.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use rusqlite::Connection;

use super::migrations::{self, OlderSchema};
use crate::config::resolve_db_file;
use crate::error::{ConductorError, Result};

/// The environment variable that lets a debug build migrate the real database anyway, when set to
/// `1`.
pub(crate) const ALLOW_DEV_MIGRATION_VAR: &str = "CONDUCTOR_ALLOW_DEV_MIGRATION";

/// What the guard needs to know, read once per open. Tests pass their own, with a temporary user
/// home, rather than change the process's environment.
#[derive(Debug, Clone)]
pub(crate) struct GuardSettings {
    /// Whether the guard runs at all: in a debug build only.
    pub(crate) enabled: bool,
    /// The default database of the user's home, `~/.conductor/conductor.db`, whatever
    /// `CONDUCTOR_HOME` or `CONDUCTOR_DB_PATH` say. `None` without a home.
    pub(crate) default_db: Option<PathBuf>,
    /// Whether `CONDUCTOR_ALLOW_DEV_MIGRATION=1` is set.
    pub(crate) allow: bool,
}

impl GuardSettings {
    /// The settings of this process: on in a debug build, the home from `HOME`, and the override
    /// from the environment.
    pub(crate) fn from_env() -> Self {
        Self {
            enabled: cfg!(debug_assertions),
            default_db: dirs::home_dir().map(|home| home.join(".conductor").join("conductor.db")),
            allow: allow_from(std::env::var_os(ALLOW_DEV_MIGRATION_VAR)),
        }
    }
}

/// Whether the value of [`ALLOW_DEV_MIGRATION_VAR`] allows the migration: only exactly `1` does.
fn allow_from(value: Option<OsString>) -> bool {
    value.is_some_and(|v| v == "1")
}

/// The guard of one open. Built before the connection is opened, since opening creates the file,
/// and checked after, before anything is migrated.
#[derive(Debug)]
pub(crate) struct DevGuard {
    /// The path as the opener was given it and the default database it is, when the guard
    /// applies to this open.
    protected: Option<(PathBuf, PathBuf)>,
}

impl DevGuard {
    /// The guard for opening `path`: it applies when the guard is on and not overridden, and
    /// `path` exists already and is the default database once symlinks are resolved.
    pub(crate) fn for_path(path: &Path, settings: &GuardSettings) -> Self {
        let protected = match &settings.default_db {
            Some(default_db) if settings.enabled && !settings.allow && path.exists() => {
                (resolve_db_file(path) == resolve_db_file(default_db))
                    .then(|| (path.to_path_buf(), default_db.clone()))
            }
            _ => None,
        };
        Self { protected }
    }

    /// Fail, before anything is migrated, when the guard applies and a schema in the database is
    /// older than this build's. Writes nothing.
    pub(crate) fn check(&self, conn: &Connection) -> Result<()> {
        let Some((path, default_db)) = &self.protected else {
            return Ok(());
        };
        let older = migrations::older_schemas(conn)?;
        if older.is_empty() {
            return Ok(());
        }
        Err(ConductorError::Schema(refusal_message(
            path, default_db, &older,
        )))
    }
}

/// The refusal: which database, which schemas and versions, that nothing changed, and what to do
/// instead.
fn refusal_message(path: &Path, default_db: &Path, older: &[OlderSchema]) -> String {
    let schemas = older
        .iter()
        .map(|s| {
            let stored = s
                .stored
                .map_or_else(|| "none".to_string(), |v| v.to_string());
            format!("{} {stored} (this build {})", s.name, s.known)
        })
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "refusing to migrate {path}: this is a debug build, and that is the default database of \
         your home ({default_db}). Its schema is older than this build's: {schemas}. Nothing was \
         changed. Migrating it would lock out every installed conductor older than this build. \
         Run this build in a scratch home instead: \
         env -u CONDUCTOR_DB_PATH CONDUCTOR_HOME=\"$(mktemp -d)\" <command>. To bring the real \
         database up to date, install a release build with ./install-cli.sh. To migrate it with \
         this build anyway, set {ALLOW_DEV_MIGRATION_VAR}=1.",
        path = path.display(),
        default_db = default_db.display(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::migrations::{
        run_own_with, LATER_MIGRATIONS, LATEST_SCHEMA_VERSION, RUNKON_FLOW,
    };
    use crate::db::{open_compat_with, open_database_with, BUSY_TIMEOUT};
    use std::time::Duration;

    /// A temporary user home, with the settings of a debug build whose home it is.
    struct Home {
        dir: tempfile::TempDir,
    }

    impl Home {
        fn new() -> Self {
            Self {
                dir: tempfile::tempdir().expect("create a temporary home"),
            }
        }

        fn root(&self) -> &Path {
            self.dir.path()
        }

        /// `<home>/.conductor/conductor.db`, its directory created.
        fn default_db(&self) -> PathBuf {
            let dir = self.root().join(".conductor");
            std::fs::create_dir_all(&dir).unwrap();
            dir.join("conductor.db")
        }

        fn settings(&self, allow: bool) -> GuardSettings {
            GuardSettings {
                enabled: true,
                default_db: Some(self.default_db()),
                allow,
            }
        }
    }

    /// A database one conductor migration behind this build, its runkon stores current.
    fn one_conductor_migration_behind(path: &Path) {
        let conn = Connection::open(path).unwrap();
        conn.pragma_update(None, "journal_mode", "wal").unwrap();
        let later = &LATER_MIGRATIONS[..LATER_MIGRATIONS.len() - 1];
        run_own_with(&conn, &RUNKON_FLOW, later).unwrap();
        crate::queue::store::prepare(&conn).unwrap();
        assert_eq!(
            migrations::read_schema_version(&conn).unwrap(),
            i64::from(LATEST_SCHEMA_VERSION) - 1
        );
    }

    /// A database at this build's conductor schema whose runkon-pool schema alone is behind.
    fn only_runkon_pool_behind(path: &Path) {
        let conn = Connection::open(path).unwrap();
        conn.pragma_update(None, "journal_mode", "wal").unwrap();
        migrations::run(&conn).unwrap();
        conn.execute(
            "DELETE FROM runkon_pool_schema_versions \
             WHERE version = (SELECT MAX(version) FROM runkon_pool_schema_versions)",
            [],
        )
        .unwrap();
    }

    /// A fully migrated database.
    fn current(path: &Path) {
        let conn = Connection::open(path).unwrap();
        conn.pragma_update(None, "journal_mode", "wal").unwrap();
        migrations::run(&conn).unwrap();
    }

    /// Everything a migration could change: each schema's version and the names in
    /// `sqlite_master`.
    #[derive(Debug, PartialEq, Eq)]
    struct Snapshot {
        conductor: i64,
        runkon: Vec<Option<i64>>,
        names: Vec<String>,
    }

    fn snapshot(path: &Path) -> Snapshot {
        let conn = Connection::open(path).unwrap();
        let runkon = [
            "runkon_queue_schema_versions",
            "runkon_pool_schema_versions",
            "runkon_flow_schema_versions",
        ]
        .into_iter()
        .map(|table| {
            let exists: bool = conn
                .query_row(
                    "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
                    [table],
                    |r| r.get(0),
                )
                .unwrap();
            exists.then(|| {
                conn.query_row(&format!("SELECT MAX(version) FROM {table}"), [], |r| {
                    r.get::<_, Option<i64>>(0)
                })
                .unwrap()
            })
            .flatten()
        })
        .collect();
        let mut stmt = conn
            .prepare("SELECT name FROM sqlite_master ORDER BY name")
            .unwrap();
        let names = stmt
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<std::result::Result<Vec<String>, _>>()
            .unwrap();
        Snapshot {
            conductor: migrations::read_schema_version(&conn).unwrap(),
            runkon,
            names,
        }
    }

    /// The three openers that migrate, each with the guard settings given.
    type Opener = fn(&Path, &GuardSettings) -> Result<Connection>;

    /// `open_database_compat` with the guard settings given.
    fn compat(path: &Path, settings: &GuardSettings) -> Result<Connection> {
        open_compat_with(path, BUSY_TIMEOUT, false, settings)
    }

    /// `open_database_compat_with_busy_timeout` with the guard settings given.
    fn compat_with_busy_timeout(path: &Path, settings: &GuardSettings) -> Result<Connection> {
        open_compat_with(path, Duration::from_millis(100), true, settings)
    }

    const OPENERS: [(&str, Opener); 3] = [
        ("open_database", open_database_with),
        ("open_database_compat", compat),
        (
            "open_database_compat_with_busy_timeout",
            compat_with_busy_timeout,
        ),
    ];

    /// Assert that `open` refuses `path` with the guard's error and leaves the database as it was.
    fn assert_refused(name: &str, open: Opener, path: &Path, settings: &GuardSettings) -> String {
        let before = snapshot(path);
        let err = open(path, settings).expect_err(&format!("{name} must refuse {path:?}"));
        let message = err.to_string();
        assert!(
            message.contains("refusing to migrate"),
            "{name}: unexpected error {message}"
        );
        assert_eq!(snapshot(path), before, "{name} changed the database");
        message
    }

    #[test]
    fn a_conductor_schema_behind_is_refused_and_unchanged() {
        let home = Home::new();
        let db = home.default_db();
        one_conductor_migration_behind(&db);
        let before = snapshot(&db);
        assert_refused(
            "open_database",
            open_database_with,
            &db,
            &home.settings(false),
        );
        assert_eq!(before.conductor, i64::from(LATEST_SCHEMA_VERSION) - 1);
    }

    #[test]
    fn only_a_runkon_schema_behind_is_refused_and_unchanged() {
        let home = Home::new();
        let db = home.default_db();
        only_runkon_pool_behind(&db);
        let before = snapshot(&db);
        assert_eq!(before.conductor, i64::from(LATEST_SCHEMA_VERSION));
        assert_refused(
            "open_database",
            open_database_with,
            &db,
            &home.settings(false),
        );
    }

    #[test]
    fn other_spellings_of_the_default_path_are_refused() {
        let home = Home::new();
        let db = home.default_db();
        one_conductor_migration_behind(&db);
        std::fs::create_dir_all(home.root().join("x")).unwrap();
        let settings = home.settings(false);
        for path in [
            home.root()
                .join(".conductor")
                .join(".")
                .join("conductor.db"),
            home.root()
                .join("x")
                .join("..")
                .join(".conductor")
                .join("conductor.db"),
        ] {
            assert_refused("open_database", open_database_with, &path, &settings);
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_to_the_default_database_or_its_directory_is_refused() {
        let home = Home::new();
        let db = home.default_db();
        one_conductor_migration_behind(&db);
        let elsewhere = tempfile::tempdir().unwrap();
        let file_link = elsewhere.path().join("linked.db");
        std::os::unix::fs::symlink(&db, &file_link).unwrap();
        let dir_link = elsewhere.path().join("linked-home");
        std::os::unix::fs::symlink(home.root().join(".conductor"), &dir_link).unwrap();
        let settings = home.settings(false);
        for path in [file_link, dir_link.join("conductor.db")] {
            assert_refused("open_database", open_database_with, &path, &settings);
        }
    }

    #[test]
    fn the_compat_openers_refuse_it_too() {
        for (name, open) in OPENERS {
            for fixture in [one_conductor_migration_behind, only_runkon_pool_behind] {
                let home = Home::new();
                let db = home.default_db();
                fixture(&db);
                assert_refused(name, open, &db, &home.settings(false));
            }
        }
    }

    #[test]
    fn a_database_in_a_scratch_home_opens_and_migrates() {
        let home = Home::new();
        home.default_db();
        let scratch = tempfile::tempdir().unwrap();
        for (name, open) in OPENERS {
            let path = scratch.path().join(format!("{name}.db"));
            one_conductor_migration_behind(&path);
            let conn = open(&path, &home.settings(false))
                .unwrap_or_else(|e| panic!("{name} must open a scratch database: {e}"));
            assert_eq!(
                migrations::read_schema_version(&conn).unwrap(),
                i64::from(LATEST_SCHEMA_VERSION),
                "{name}"
            );
        }
    }

    #[test]
    fn a_default_database_that_does_not_exist_yet_is_created_and_migrated() {
        for (name, open) in OPENERS {
            let home = Home::new();
            let db = home.default_db();
            assert!(!db.exists());
            let conn = open(&db, &home.settings(false))
                .unwrap_or_else(|e| panic!("{name} must create the default database: {e}"));
            assert_eq!(
                migrations::read_schema_version(&conn).unwrap(),
                i64::from(LATEST_SCHEMA_VERSION),
                "{name}"
            );
            assert!(migrations::older_schemas(&conn).unwrap().is_empty());
        }
    }

    #[test]
    fn a_default_database_at_this_builds_schema_opens() {
        for (name, open) in OPENERS {
            let home = Home::new();
            let db = home.default_db();
            current(&db);
            let before = snapshot(&db);
            drop(
                open(&db, &home.settings(false))
                    .unwrap_or_else(|e| panic!("{name} must open a current database: {e}")),
            );
            assert_eq!(snapshot(&db), before, "{name}");
        }
    }

    #[test]
    fn a_release_build_migrates_the_default_database() {
        let home = Home::new();
        let db = home.default_db();
        one_conductor_migration_behind(&db);
        let settings = GuardSettings {
            enabled: false,
            ..home.settings(false)
        };
        let conn = open_database_with(&db, &settings).unwrap();
        assert_eq!(
            migrations::read_schema_version(&conn).unwrap(),
            i64::from(LATEST_SCHEMA_VERSION)
        );
    }

    #[test]
    fn the_override_lets_the_migration_run() {
        for (name, open) in OPENERS {
            for fixture in [one_conductor_migration_behind, only_runkon_pool_behind] {
                let home = Home::new();
                let db = home.default_db();
                fixture(&db);
                let conn = open(&db, &home.settings(true))
                    .unwrap_or_else(|e| panic!("{name} must migrate with the override: {e}"));
                assert_eq!(
                    migrations::read_schema_version(&conn).unwrap(),
                    i64::from(LATEST_SCHEMA_VERSION),
                    "{name}"
                );
                assert!(
                    migrations::older_schemas(&conn).unwrap().is_empty(),
                    "{name}: a schema is still behind"
                );
            }
        }
    }

    #[test]
    fn only_exactly_1_allows_the_migration() {
        assert!(allow_from(Some(OsString::from("1"))));
        for value in [None, Some(""), Some("0"), Some("true"), Some(" 1")] {
            assert!(!allow_from(value.map(OsString::from)), "{value:?}");
        }
    }

    #[test]
    fn the_error_names_the_database_the_versions_and_the_scratch_home_command() {
        let home = Home::new();
        let db = home.default_db();
        one_conductor_migration_behind(&db);
        let message = assert_refused(
            "open_database",
            open_database_with,
            &db,
            &home.settings(false),
        );
        let latest = i64::from(LATEST_SCHEMA_VERSION);
        for expected in [
            db.display().to_string(),
            format!("conductor {} (this build {latest})", latest - 1),
            "env -u CONDUCTOR_DB_PATH CONDUCTOR_HOME=".to_string(),
            "CONDUCTOR_ALLOW_DEV_MIGRATION=1".to_string(),
            "Nothing was changed".to_string(),
        ] {
            assert!(
                message.contains(&expected),
                "{expected:?} missing from: {message}"
            );
        }

        let home = Home::new();
        let db = home.default_db();
        only_runkon_pool_behind(&db);
        let stored = snapshot(&db).runkon[1];
        let message = assert_refused(
            "open_database",
            open_database_with,
            &db,
            &home.settings(false),
        );
        let stored = stored.map_or_else(|| "none".to_string(), |v| v.to_string());
        let expected = format!(
            "runkon-pool {stored} (this build {})",
            runkon_pool::POOL_SCHEMA_VERSION
        );
        assert!(
            message.contains(&expected),
            "{expected:?} missing from: {message}"
        );
        assert!(!message.contains("this build's: conductor"), "{message}");
    }
}
