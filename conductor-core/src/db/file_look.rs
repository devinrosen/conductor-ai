//! Whether the database file a long-running process opened is still there (#4701).
//!
//! SQLite goes on working on a file that was deleted, or that another file replaced at its path,
//! without an error. A queue runner, `queue serve-outside` and the API server would then work on a
//! file nobody else sees. Each keeps a [`DatabaseFile`], taken from the first connection the
//! process opened, and looks at it regularly: the two queue processes at each poll, the server
//! every 30 seconds. After two failed looks in a row the process ends with
//! [`DATABASE_GONE_EXIT_CODE`] and the line of [`Gone::line`].
//!
//! Later connections of the same process open the path again, so one look covers them all.

use std::path::{Path, PathBuf};

use rusqlite::Connection;

/// The exit code of a long-running process whose database is gone: the queue runner,
/// `queue serve-outside` and `conductor server run`. None of them fails with an error for it;
/// they end.
pub const DATABASE_GONE_EXIT_CODE: i32 = 77;

/// What identifies a file: its device and inode on unix. Elsewhere only whether the path is there
/// is known.
#[cfg(unix)]
type FileId = (u64, u64);
#[cfg(not(unix))]
type FileId = ();

#[cfg(unix)]
fn file_id(meta: &std::fs::Metadata) -> FileId {
    use std::os::unix::fs::MetadataExt;
    (meta.dev(), meta.ino())
}

#[cfg(not(unix))]
fn file_id(_meta: &std::fs::Metadata) -> FileId {}

/// The database file a process opened first, and how many looks in a row failed.
#[derive(Debug)]
pub struct DatabaseFile {
    path: PathBuf,
    id: FileId,
    misses: u32,
}

/// The file the server armed [`open_guard`] with: the path and its identity.
static ARMED: std::sync::Mutex<Option<(PathBuf, FileId)>> = std::sync::Mutex::new(None);

/// Refuse to open (and so migrate or write) a path that no longer leads to the armed file. The
/// server's periodic tasks open the path on their own, and in the 30 seconds between two looks
/// they must not write into a database that is new there. A path nobody armed is always allowed.
pub(crate) fn open_guard(path: &Path) -> crate::error::Result<()> {
    let armed = ARMED.lock().unwrap_or_else(|e| e.into_inner());
    let Some((armed_path, id)) = armed.as_ref() else {
        return Ok(());
    };
    if !leads_to(path, armed_path) {
        return Ok(());
    }
    match std::fs::metadata(path) {
        Ok(meta) if file_id(&meta) == *id => Ok(()),
        _ => Err(crate::error::ConductorError::Schema(format!(
            "the database {} is gone or was replaced by another file; not opened",
            path.display()
        ))),
    }
}

/// Whether `path` is another way to write `armed`, the path SQLite reported for its connection.
/// SQLite resolves links in it, so a path through a linked folder (`~/.conductor`, or any path in
/// macOS's `/var`) differs in its text. The folder alone is resolved too: at the path itself there
/// may be nothing any more, or a link to another file.
fn leads_to(path: &Path, armed: &Path) -> bool {
    if path == armed || std::fs::canonicalize(path).is_ok_and(|p| p == armed) {
        return true;
    }
    let (Some(dir), Some(name)) = (path.parent(), path.file_name()) else {
        return false;
    };
    let dir = if dir.as_os_str().is_empty() {
        Path::new(".")
    } else {
        dir
    };
    std::fs::canonicalize(dir).is_ok_and(|dir| dir.join(name) == armed)
}

/// What a look found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Look {
    /// The path leads to the file the process opened.
    Same,
    /// The first failed look: the process does nothing with the database until the next one.
    Missed(Gone),
    /// The second failed look in a row: the process ends.
    Gone(Gone),
}

/// A failed look: the path, and what was found there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Gone {
    pub path: PathBuf,
    pub why: GoneWhy,
}

/// Why a look failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GoneWhy {
    /// Nothing is at the path.
    Missing,
    /// The path is there but can't be read (permission denied, an I/O error); holds the error.
    Unreadable(String),
    /// Another file is at the path.
    Replaced,
}

/// The process that looks, as its line names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Watcher {
    QueueRunner,
    ServeOutside,
    Server,
}

impl Watcher {
    fn name(self) -> &'static str {
        match self {
            Self::QueueRunner => "queue runner",
            Self::ServeOutside => "queue serve-outside",
            Self::Server => "server",
        }
    }

    /// What the line says after "ends.": how to start it again. `queue serve-outside` says
    /// nothing, because conductor starts it again by itself when it is needed.
    fn again(self) -> Option<&'static str> {
        match self {
            Self::QueueRunner => Some("conductor queue run"),
            Self::ServeOutside => None,
            Self::Server => Some("conductor server run"),
        }
    }
}

impl DatabaseFile {
    /// The file `conn` is open on, as it is at its path now. `None` for an in-memory connection,
    /// or when the path can't be read already.
    pub fn of(conn: &Connection) -> Option<Self> {
        let path = super::connection_db_path(conn)?;
        match Self::at(&path) {
            Ok(file) => Some(file),
            Err(e) => {
                tracing::warn!("the database {} can't be read: {e}", path.display());
                None
            }
        }
    }

    /// The file at `path` now.
    pub fn at(path: &Path) -> std::io::Result<Self> {
        let meta = std::fs::metadata(path)?;
        Ok(Self {
            path: path.to_path_buf(),
            id: file_id(&meta),
            misses: 0,
        })
    }

    /// From now on this process opens no connection to the path when it leads to another file
    /// than this one. For the server, whose tasks open the path between two looks.
    pub fn arm_open_guard(&self) {
        *ARMED.lock().unwrap_or_else(|e| e.into_inner()) = Some((self.path.clone(), self.id));
    }

    /// The path it was opened at.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Look whether the path still leads to the same file. A path that is missing or can't be
    /// read fails the look, as does another file at it. The second failed look in a row says
    /// [`Look::Gone`], with what that look found; a look that finds the file starts the count over.
    pub fn look(&mut self) -> Look {
        let why = match std::fs::metadata(&self.path) {
            Ok(meta) if file_id(&meta) == self.id => {
                self.misses = 0;
                return Look::Same;
            }
            Ok(_) => GoneWhy::Replaced,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => GoneWhy::Missing,
            Err(e) => GoneWhy::Unreadable(e.to_string()),
        };
        self.misses += 1;
        let gone = Gone {
            path: self.path.clone(),
            why,
        };
        if self.misses >= 2 {
            Look::Gone(gone)
        } else {
            Look::Missed(gone)
        }
    }
}

/// [`DatabaseFile::look`] for a process that may have none (an in-memory database): no file is
/// always the same.
pub fn look_at(file: &mut Option<DatabaseFile>) -> Look {
    file.as_mut().map_or(Look::Same, DatabaseFile::look)
}

impl Gone {
    fn what(&self) -> String {
        match &self.why {
            GoneWhy::Missing => "is gone".to_string(),
            GoneWhy::Unreadable(e) => format!("can't be read ({e})"),
            GoneWhy::Replaced => "was replaced by another file".to_string(),
        }
    }

    /// End this process, whose database is gone: the line in the log and on stderr, both flushed,
    /// then [`DATABASE_GONE_EXIT_CODE`]. The one place the queue runner, `queue serve-outside` and
    /// the server end this way.
    pub fn end(&self, who: Watcher) -> ! {
        let line = self.line(who, std::process::id());
        tracing::error!("{line}");
        eprintln!("{line}");
        let _ = std::io::Write::flush(&mut std::io::stdout());
        let _ = std::io::Write::flush(&mut std::io::stderr());
        std::process::exit(DATABASE_GONE_EXIT_CODE)
    }

    /// The last line of process `pid`, `who`, in its log and on stderr.
    pub fn line(&self, who: Watcher, pid: u32) -> String {
        let line = format!(
            "the database {} {}: {} (pid {pid}) ends.",
            self.path.display(),
            self.what(),
            who.name()
        );
        match who.again() {
            Some(command) => format!("{line} Start it again with `{command}`"),
            None => line,
        }
    }

    /// The warning of a first failed look.
    pub fn warning(&self, who: Watcher) -> String {
        format!(
            "{}: the database {} {}; it looks once more before it ends",
            who.name(),
            self.path.display(),
            self.what()
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_helpers::TestDb;

    /// Write a file that isn't the database beside it and rename it over the path.
    fn replace(path: &Path) -> Vec<u8> {
        let bytes = b"another file".to_vec();
        let other = path.with_extension("other");
        std::fs::write(&other, &bytes).unwrap();
        std::fs::rename(&other, path).unwrap();
        bytes
    }

    #[test]
    fn the_same_file_looks_the_same_every_time() {
        let (db, conn) = TestDb::open();
        let mut file = DatabaseFile::of(&conn).expect("a file");
        // SQLite resolves links in the path; macOS's temp folder is behind one.
        assert_eq!(file.path(), std::fs::canonicalize(db.path()).unwrap());
        for _ in 0..3 {
            assert_eq!(file.look(), Look::Same);
        }
    }

    #[test]
    fn an_in_memory_database_has_no_file_and_always_looks_the_same() {
        let conn = crate::test_helpers::create_test_conn();
        let mut file = DatabaseFile::of(&conn);
        assert!(file.is_none());
        assert_eq!(look_at(&mut file), Look::Same);
    }

    #[test]
    fn a_deleted_file_is_missed_once_then_gone() {
        let (db, _conn) = TestDb::open();
        let mut file = DatabaseFile::at(db.path()).unwrap();
        std::fs::remove_file(db.path()).unwrap();
        let gone = Gone {
            path: db.path().to_path_buf(),
            why: GoneWhy::Missing,
        };
        assert_eq!(file.look(), Look::Missed(gone.clone()));
        assert_eq!(file.look(), Look::Gone(gone));
        assert!(!db.path().exists(), "a look makes no file");
    }

    #[test]
    fn a_replaced_file_is_missed_once_then_gone_and_stays_as_it_is() {
        let (db, _conn) = TestDb::open();
        let mut file = DatabaseFile::at(db.path()).unwrap();
        let bytes = replace(db.path());
        let gone = Gone {
            path: db.path().to_path_buf(),
            why: GoneWhy::Replaced,
        };
        assert_eq!(file.look(), Look::Missed(gone.clone()));
        assert_eq!(file.look(), Look::Gone(gone));
        assert_eq!(std::fs::read(db.path()).unwrap(), bytes);
    }

    #[test]
    fn one_failed_look_with_the_file_back_at_the_next_changes_nothing() {
        let (db, _conn) = TestDb::open();
        let mut file = DatabaseFile::at(db.path()).unwrap();
        let aside = db.path().with_extension("aside");
        std::fs::rename(db.path(), &aside).unwrap();
        assert!(matches!(file.look(), Look::Missed(_)));
        std::fs::rename(&aside, db.path()).unwrap();
        assert_eq!(file.look(), Look::Same);
        // The count started over: one more failed look is a first one again.
        std::fs::rename(db.path(), &aside).unwrap();
        assert!(matches!(file.look(), Look::Missed(_)));
        std::fs::rename(&aside, db.path()).unwrap();
        assert_eq!(file.look(), Look::Same);
    }

    #[cfg(unix)]
    #[test]
    fn a_path_that_cant_be_read_is_unreadable_and_says_why() {
        use std::os::unix::fs::PermissionsExt;
        // Root reads any folder.
        // SAFETY: geteuid has no preconditions and can't fail.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let (db, _conn) = TestDb::open();
        let mut file = DatabaseFile::at(db.path()).unwrap();
        let dir = db.path().parent().unwrap();
        let before = std::fs::metadata(dir).unwrap().permissions();
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o000)).unwrap();
        let first = file.look();
        let second = file.look();
        std::fs::set_permissions(dir, before).unwrap();
        let Look::Missed(first) = first else {
            panic!("a first miss")
        };
        let Look::Gone(second) = second else {
            panic!("a second miss")
        };
        for gone in [first, second] {
            let GoneWhy::Unreadable(e) = &gone.why else {
                panic!("unreadable, not {:?}", gone.why)
            };
            assert!(!e.is_empty());
            assert!(gone.line(Watcher::Server, 1).contains("can't be read"));
            assert!(!gone.line(Watcher::Server, 1).contains("is gone"));
        }
    }

    #[test]
    fn the_exit_code_is_77() {
        assert_eq!(DATABASE_GONE_EXIT_CODE, 77);
    }

    #[test]
    fn each_process_ends_with_its_line() {
        let path = PathBuf::from("/home/me/.conductor/conductor.db");
        let missing = Gone {
            path: path.clone(),
            why: GoneWhy::Missing,
        };
        let replaced = Gone {
            path,
            why: GoneWhy::Replaced,
        };
        assert_eq!(
            missing.line(Watcher::QueueRunner, 4711),
            "the database /home/me/.conductor/conductor.db is gone: queue runner (pid 4711) ends. \
             Start it again with `conductor queue run`"
        );
        assert_eq!(
            replaced.line(Watcher::Server, 4712),
            "the database /home/me/.conductor/conductor.db was replaced by another file: server \
             (pid 4712) ends. Start it again with `conductor server run`"
        );
        assert_eq!(
            missing.line(Watcher::ServeOutside, 4713),
            "the database /home/me/.conductor/conductor.db is gone: queue serve-outside \
             (pid 4713) ends."
        );
        assert_eq!(
            replaced.line(Watcher::QueueRunner, 1),
            "the database /home/me/.conductor/conductor.db was replaced by another file: queue \
             runner (pid 1) ends. Start it again with `conductor queue run`"
        );
        assert_eq!(
            missing.line(Watcher::Server, 2),
            "the database /home/me/.conductor/conductor.db is gone: server (pid 2) ends. Start \
             it again with `conductor server run`"
        );
    }

    #[test]
    fn an_armed_guard_refuses_to_open_a_replaced_database_and_leaves_it_unchanged() {
        let (db, conn) = TestDb::open();
        let file = DatabaseFile::of(&conn).expect("a file");
        file.arm_open_guard();
        assert!(crate::db::open_database(db.path()).is_ok());
        let bytes = replace(db.path());
        assert!(crate::db::open_database(db.path()).is_err());
        assert!(crate::db::open_database_compat(db.path()).is_err());
        assert_eq!(std::fs::read(db.path()).unwrap(), bytes);
        std::fs::remove_file(db.path()).unwrap();
        assert!(crate::db::open_database(db.path()).is_err());
        assert!(!db.path().exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_path_through_a_link_leads_to_the_file_sqlite_reports() {
        let dir = tempfile::tempdir().unwrap();
        let real = std::fs::canonicalize(dir.path()).unwrap().join("real");
        std::fs::create_dir(&real).unwrap();
        let linked = dir.path().join("linked");
        std::os::unix::fs::symlink(&real, &linked).unwrap();
        let armed = real.join("test.db");
        std::fs::write(&armed, b"db").unwrap();

        assert!(leads_to(&armed, &armed));
        assert!(leads_to(&linked.join("test.db"), &armed));
        assert!(!leads_to(&linked.join("other.db"), &armed));

        // A link to another file at the path is still the armed path.
        std::fs::write(real.join("other.db"), b"other").unwrap();
        std::fs::remove_file(&armed).unwrap();
        assert!(leads_to(&linked.join("test.db"), &armed), "nothing there");
        std::os::unix::fs::symlink(real.join("other.db"), &armed).unwrap();
        assert!(leads_to(&linked.join("test.db"), &armed), "a link there");
    }
}
