//! The command that script steps call to report events (#4616): `RUNKON_EVENT`.
//!
//! A script reports its progress and what it waits for with
//!
//! ```sh
//! event() { "${RUNKON_EVENT:-true}" "$@"; }
//! event wait person "Allow access in the dialog on this Mac"
//! ```
//!
//! The command is runkon's ([`runkon_events::command::run`]), so conductor writes no event
//! format. It is the same build as the engine that runs the step: each binary that runs an engine
//! (`conductor`, `conductor-tui`) answers as `runkon-event` when it is started through a link of
//! that name ([`run_if_called_as_event_command`]), and at its start puts such a link to itself
//! under the conductor home ([`install`]): `<home>/event-command/<key>/runkon-event`.
//!
//! - `<key>` is a digest of the binary's path, size and time, so a new build at the same path
//!   gets a link of its own.
//! - The link is a hard link, so it stays the running build after an install replaces the file by
//!   a rename; on another file system it is a symlink.
//! - The directory is the owner's only. A link that is there is kept, and a new one is made under
//!   a name of its own and renamed, so two processes can start at once.
//! - The directories of other builds that no process started for [`STALE_AFTER_DAYS`] days are
//!   removed.
//!
//! Anything that fails is logged and leaves `RUNKON_EVENT` unset, which is safe: the script's
//! `event` function then does nothing, as under an older conductor.

use std::ffi::OsStr;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime};

use sha2::{Digest, Sha256};

/// The name the command is called by, and the name of its link.
pub const EVENT_COMMAND_NAME: &str = "runkon-event";

/// The directory under the conductor home that holds the links.
const LINKS_DIR: &str = "event-command";

/// How long the directory of a build no process started is kept.
const STALE_AFTER_DAYS: u64 = 7;

/// When this process was started as `runkon-event`, runs the command with its arguments and
/// gives its exit code, for `main` to exit with; `None` otherwise. A binary calls it first of all,
/// before it reads its arguments or opens anything.
pub fn run_if_called_as_event_command() -> Option<i32> {
    let mut args = std::env::args_os();
    let program = args.next()?;
    is_event_command(Path::new(&program)).then(|| runkon_events::command::run(args))
}

/// Whether `program`, the path a process was started by, names the event command.
fn is_event_command(program: &Path) -> bool {
    program.file_stem() == Some(OsStr::new(EVENT_COMMAND_NAME))
}

/// The link to `exe` under the conductor home `home`, made when it isn't there: the path to give
/// scripts in `RUNKON_EVENT`. `None`, logged, when it can't be made.
pub fn install(exe: &Path, home: &Path) -> Option<PathBuf> {
    install_at(exe, home, SystemTime::now())
        .map_err(|e| {
            tracing::warn!(
                "the runkon-event command for script steps couldn't be set up under {}: {e}; \
                 scripts get no RUNKON_EVENT",
                home.display()
            );
        })
        .ok()
}

fn install_at(exe: &Path, home: &Path, now: SystemTime) -> io::Result<PathBuf> {
    let exe = std::fs::canonicalize(exe)?;
    let meta = std::fs::metadata(&exe)?;
    let key = build_key(&exe, meta.len(), meta.modified().ok());
    let parent = home.join(LINKS_DIR);
    let dir = parent.join(&key);
    let link = dir.join(EVENT_COMMAND_NAME);
    if std::fs::symlink_metadata(&link).is_err() {
        make_private_dir(&parent)?;
        make_private_dir(&dir)?;
        let temp = dir.join(format!(".{EVENT_COMMAND_NAME}.{}", std::process::id()));
        let _ = std::fs::remove_file(&temp);
        link_to(&exe, &temp)?;
        if let Err(e) = std::fs::rename(&temp, &link) {
            let _ = std::fs::remove_file(&temp);
            return Err(e);
        }
    }
    // Started now: kept, and the others that no process started for long are removed.
    touch(&dir, now);
    prune(&parent, &key, now);
    Ok(link)
}

/// A short digest of the build at `exe`: its path, size and time.
fn build_key(exe: &Path, size: u64, modified: Option<SystemTime>) -> String {
    let mut hasher = Sha256::new();
    hasher.update(exe.as_os_str().as_encoded_bytes());
    hasher.update([0]);
    hasher.update(size.to_le_bytes());
    let nanos = modified
        .and_then(|at| at.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos());
    hasher.update(nanos.to_le_bytes());
    hasher.finalize()[..8]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// `dir`, made when it isn't there, for its owner only.
fn make_private_dir(dir: &Path) -> io::Result<()> {
    std::fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// A hard link `at` to `exe`, else a symlink.
fn link_to(exe: &Path, at: &Path) -> io::Result<()> {
    match std::fs::hard_link(exe, at) {
        Ok(()) => Ok(()),
        #[cfg(unix)]
        Err(_) => std::os::unix::fs::symlink(exe, at),
        #[cfg(not(unix))]
        Err(e) => Err(e),
    }
}

/// Set the time of `dir` to `now`, best effort.
fn touch(dir: &Path, now: SystemTime) {
    if let Err(e) = std::fs::File::open(dir).and_then(|f| f.set_modified(now)) {
        tracing::debug!("couldn't set the time of {}: {e}", dir.display());
    }
}

/// Remove the directories under `parent` but `keep` whose time is [`STALE_AFTER_DAYS`] days
/// before `now`, best effort.
fn prune(parent: &Path, keep: &str, now: SystemTime) {
    let Ok(entries) = std::fs::read_dir(parent) else {
        return;
    };
    let stale = Duration::from_secs(STALE_AFTER_DAYS * 24 * 60 * 60);
    for entry in entries.flatten() {
        if entry.file_name() == OsStr::new(keep) {
            continue;
        }
        let old = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|at| now.duration_since(at).ok())
            .is_some_and(|age| age >= stale);
        if old && entry.path().is_dir() {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

/// The running build and the conductor home, and the link made for them.
struct Installed {
    exe: PathBuf,
    home: PathBuf,
    link: Mutex<Option<PathBuf>>,
}

static INSTALLED: OnceLock<Installed> = OnceLock::new();

/// Make the link to the running build `exe` under the conductor home `home` ([`install`]) and
/// keep it for [`event_command`]. A binary that runs engines calls it once at its start; a second
/// call does nothing.
pub fn set_up_event_command(exe: PathBuf, home: PathBuf) {
    let link = install(&exe, &home);
    let _ = INSTALLED.set(Installed {
        exe,
        home,
        link: Mutex::new(link),
    });
}

/// The path of the command that script steps call, for `RUNKON_EVENT`: the link
/// [`set_up_event_command`] made, made again when it is gone. `None` when the binary set up none
/// (a library test) or it can't be made.
pub fn event_command() -> Option<PathBuf> {
    let installed = INSTALLED.get()?;
    let mut link = installed.link.lock().ok()?;
    if link
        .as_deref()
        .is_none_or(|path| std::fs::symlink_metadata(path).is_err())
    {
        *link = install(&installed.exe, &installed.home);
    }
    link.clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn exe_in(dir: &Path) -> PathBuf {
        let exe = dir.join("conductor");
        std::fs::write(&exe, "#!/bin/sh\n").unwrap();
        exe
    }

    #[test]
    fn the_command_is_known_by_its_name() {
        assert!(is_event_command(Path::new("runkon-event")));
        assert!(is_event_command(Path::new(
            "/home/a/.conductor/event-command/ab/runkon-event"
        )));
        assert!(!is_event_command(Path::new("/usr/local/bin/conductor")));
        assert!(!is_event_command(Path::new("runkon-events")));
    }

    #[test]
    fn the_link_is_made_once_and_kept() {
        let tmp = tempfile::tempdir().unwrap();
        let exe = exe_in(tmp.path());
        let home = tmp.path().join("home");
        let link = install(&exe, &home).unwrap();
        assert_eq!(link.file_name(), Some(OsStr::new(EVENT_COMMAND_NAME)));
        assert!(link.starts_with(home.join(LINKS_DIR)));
        assert_eq!(std::fs::read(&link).unwrap(), b"#!/bin/sh\n");
        #[cfg(unix)]
        {
            use std::os::unix::fs::{MetadataExt, PermissionsExt};
            // A hard link: the running build, whatever replaces the file at its path.
            let (a, b) = (
                std::fs::metadata(&exe).unwrap(),
                std::fs::symlink_metadata(&link).unwrap(),
            );
            assert_eq!(a.ino(), b.ino());
            let mode = std::fs::metadata(link.parent().unwrap())
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o700);
        }
        assert_eq!(install(&exe, &home).unwrap(), link, "kept");
        // Nothing is left beside it.
        let names: Vec<_> = std::fs::read_dir(link.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, [OsStr::new(EVENT_COMMAND_NAME)]);
    }

    #[test]
    fn a_new_build_at_the_same_path_gets_a_link_of_its_own() {
        let tmp = tempfile::tempdir().unwrap();
        let exe = exe_in(tmp.path());
        let home = tmp.path().join("home");
        let first = install(&exe, &home).unwrap();
        std::fs::remove_file(&exe).unwrap();
        std::fs::write(&exe, "#!/bin/sh\necho newer\n").unwrap();
        let second = install(&exe, &home).unwrap();
        assert_ne!(first, second);
        assert_eq!(std::fs::read(&first).unwrap(), b"#!/bin/sh\n");
    }

    #[cfg(unix)]
    #[test]
    fn a_link_that_cant_be_hard_is_a_symlink() {
        let tmp = tempfile::tempdir().unwrap();
        let exe = exe_in(tmp.path());
        let at = tmp.path().join("link");
        // A directory can't be hard linked.
        link_to(tmp.path(), &at).unwrap();
        assert!(std::fs::symlink_metadata(&at).unwrap().is_symlink());
        link_to(&exe, &tmp.path().join("hard")).unwrap();
        assert!(!std::fs::symlink_metadata(tmp.path().join("hard"))
            .unwrap()
            .is_symlink());
    }

    #[test]
    fn the_links_of_builds_no_process_started_for_a_week_are_removed() {
        let tmp = tempfile::tempdir().unwrap();
        let exe = exe_in(tmp.path());
        let home = tmp.path().join("home");
        let now = SystemTime::now();
        let old = install_at(&exe, &home, now).unwrap();
        let old_dir = old.parent().unwrap().to_path_buf();
        touch(&old_dir, now - Duration::from_secs(8 * 24 * 60 * 60));
        let recent = home.join(LINKS_DIR).join("recent");
        std::fs::create_dir_all(&recent).unwrap();
        touch(&recent, now - Duration::from_secs(24 * 60 * 60));

        std::fs::remove_file(&exe).unwrap();
        std::fs::write(&exe, "#!/bin/sh\necho newer\n").unwrap();
        let new = install_at(&exe, &home, now).unwrap();
        assert!(new.exists());
        assert!(!old_dir.exists(), "a week old");
        assert!(recent.exists(), "a day old");
    }

    #[test]
    fn a_home_it_cant_write_gives_no_command() {
        let tmp = tempfile::tempdir().unwrap();
        let exe = exe_in(tmp.path());
        // A file where the home's directory would go.
        let home = tmp.path().join("home");
        std::fs::write(&home, "").unwrap();
        assert_eq!(install(&exe, &home), None);
        assert_eq!(install(&tmp.path().join("missing"), tmp.path()), None);
    }
}
