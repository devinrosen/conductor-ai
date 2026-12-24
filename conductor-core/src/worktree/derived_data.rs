//! The build folders Xcode makes outside a worktree (#4333).
//!
//! Opening or building a project makes `~/Library/Developer/Xcode/DerivedData/<Project>-<hash>`.
//! The hash comes from the project's path, so once the worktree is gone nothing uses the folder
//! again. Each folder's `info.plist` names its project in `WorkspacePath`, which is how a folder
//! is matched to a worktree.
//!
//! Every removal here is best-effort: a failure is logged as a warning. The DerivedData folder is
//! always passed in, so a test never reaches the real one.

use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

/// Set by the test isolation: [`default_dir`] returns `None` in this process.
static DEFAULT_DIR_OFF: AtomicBool = AtomicBool::new(false);

/// Xcode's default DerivedData folder. `None` off macOS and in tests. A custom location set in
/// Xcode isn't looked up.
pub(crate) fn default_dir() -> Option<PathBuf> {
    if cfg!(test) || !cfg!(target_os = "macos") || DEFAULT_DIR_OFF.load(Ordering::Relaxed) {
        return None;
    }
    dirs::home_dir().map(|home| home.join("Library/Developer/Xcode/DerivedData"))
}

/// Make [`default_dir`] return `None` for the rest of this process, so that no test binary
/// touches the real folder.
#[cfg(any(test, feature = "test-helpers"))]
pub(crate) fn turn_off_default_dir() {
    DEFAULT_DIR_OFF.store(true, Ordering::Relaxed);
}

/// The forms in which Xcode may have recorded a path below `path`: as given, and with its parent's
/// symlinks resolved (`/var` is `/private/var` on macOS). Only the parent has to exist, but call
/// this before removing `path` all the same, because the parent may go with it.
///
/// Empty when `path` is no safe root to match against (see [`is_plain_absolute`]) or is too close
/// to `/` to be a worktree: every path starts with an empty one.
pub(super) fn path_forms(path: &Path) -> Vec<PathBuf> {
    let mut forms = Vec::new();
    if !is_plain_absolute(path) || path.components().count() < 3 {
        return forms;
    }
    forms.push(path.to_path_buf());
    if let (Some(parent), Some(name)) = (path.parent(), path.file_name()) {
        if let Ok(parent) = parent.canonicalize() {
            let resolved = parent.join(name);
            if resolved != path {
                forms.push(resolved);
            }
        }
    }
    forms
}

/// Whether `path` is absolute and has no `..`, so that comparing it by component is reliable.
fn is_plain_absolute(path: &Path) -> bool {
    path.is_absolute() && !path.components().any(|c| c == Component::ParentDir)
}

/// Whether nothing is at `path`. An error other than "not found" counts as still there.
pub(super) fn is_gone(path: &Path) -> bool {
    matches!(path.symlink_metadata(), Err(e) if e.kind() == ErrorKind::NotFound)
}

/// Remove the build folders of the projects inside a removed worktree. `roots` are the worktree's
/// [`path_forms`]. The caller makes sure that the worktree's folder is gone. Returns the number
/// of folders removed.
pub(super) fn remove_for_worktree(derived_data: &Path, roots: &[PathBuf]) -> usize {
    remove_matching(derived_data, |project| {
        roots.iter().any(|root| project.starts_with(root))
    })
}

/// Remove the build folders of worktrees that are already gone: those whose project is inside
/// `workspace_root` and no longer exists. Returns the number of folders removed.
///
/// The worktree's own folder (`<workspace_root>/<repo>/<worktree>`) must be gone too: a live
/// worktree can lack its project for a moment (a generated project, a branch switch). Without
/// `workspace_root` itself, such as on an unmounted volume, nothing is removed.
pub(super) fn remove_leftovers(derived_data: &Path, workspace_root: &Path) -> usize {
    if !workspace_root.is_dir() {
        return 0;
    }
    let mut roots = path_forms(workspace_root);
    // Unlike a worktree, the workspaces folder may itself be a symlink.
    if let Ok(resolved) = workspace_root.canonicalize() {
        roots.extend(path_forms(&resolved));
    }
    remove_matching(derived_data, |project| {
        is_gone(project)
            && roots.iter().any(|root| {
                worktree_folder(root, project).is_some_and(|worktree| is_gone(&worktree))
            })
    })
}

/// The `<root>/<repo>/<worktree>` folder that `project` is in or is, if any.
fn worktree_folder(root: &Path, project: &Path) -> Option<PathBuf> {
    let mut parts = project.strip_prefix(root).ok()?.components();
    let (repo, worktree) = (parts.next()?, parts.next()?);
    Some(root.join(repo).join(worktree))
}

/// Remove the direct children of `derived_data` whose project `is_match` accepts.
fn remove_matching(derived_data: &Path, is_match: impl Fn(&Path) -> bool) -> usize {
    let entries = match std::fs::read_dir(derived_data) {
        Ok(entries) => entries,
        Err(e) => {
            if e.kind() != ErrorKind::NotFound {
                tracing::warn!(
                    derived_data = %derived_data.display(),
                    error = %e,
                    "could not list the Xcode build folders"
                );
            }
            return 0;
        }
    };

    let mut removed = 0;
    for entry in entries.flatten() {
        // `file_type` doesn't follow a symlink, so one never counts as a directory.
        if !entry.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let folder = entry.path();
        if !project_of(&folder).is_some_and(|project| is_match(&project)) {
            continue;
        }
        match std::fs::remove_dir_all(&folder) {
            Ok(()) => removed += 1,
            // Another conductor process got there first.
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => tracing::warn!(
                folder = %folder.display(),
                error = %e,
                "could not remove an Xcode build folder"
            ),
        }
    }
    if removed > 0 {
        tracing::info!(
            removed,
            derived_data = %derived_data.display(),
            "removed the Xcode build folders of removed worktrees"
        );
    }
    removed
}

/// The project a build folder belongs to: `WorkspacePath` in its `info.plist` (XML or binary).
/// `None` for a folder without a readable one, such as the shared `ModuleCache.noindex`.
fn project_of(folder: &Path) -> Option<PathBuf> {
    let info = plist::Value::from_file(folder.join("info.plist")).ok()?;
    let project = info
        .as_dictionary()?
        .get("WorkspacePath")?
        .as_string()
        .map(PathBuf::from)?;
    is_plain_absolute(&project).then_some(project)
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    fn info(key: &str, value: &Path) -> plist::Value {
        let mut dict = plist::Dictionary::new();
        dict.insert(key.into(), value.to_str().unwrap().into());
        plist::Value::Dictionary(dict)
    }

    /// Make the build folder `name` of `project`, with an XML `info.plist` and a file in a
    /// subfolder.
    pub(in crate::worktree) fn build_folder(
        derived_data: &Path,
        name: &str,
        project: &Path,
    ) -> PathBuf {
        let folder = derived_data.join(name);
        fs::create_dir_all(folder.join("Build")).unwrap();
        fs::write(folder.join("Build/out.o"), "x").unwrap();
        info("WorkspacePath", project)
            .to_file_xml(folder.join("info.plist"))
            .unwrap();
        folder
    }

    /// A scratch DerivedData folder and a scratch workspaces folder.
    fn scratch() -> (TempDir, PathBuf, PathBuf) {
        let tmp = TempDir::new().unwrap();
        let derived_data = tmp.path().join("DerivedData");
        let workspaces = tmp.path().join("workspaces");
        fs::create_dir_all(&derived_data).unwrap();
        fs::create_dir_all(workspaces.join("app")).unwrap();
        (tmp, derived_data, workspaces)
    }

    #[test]
    fn removes_only_the_worktrees_folders() {
        let (tmp, dd, workspaces) = scratch();
        let worktree = workspaces.join("app/feat-1");
        let project = worktree.join("App.xcodeproj");

        let own = build_folder(&dd, "App-aaa", &project);
        let own_nested = build_folder(&dd, "Kit-bbb", &worktree.join("ios/Kit.xcworkspace"));

        let sibling = build_folder(
            &dd,
            "App-ccc",
            &workspaces.join("app/feat-10/App.xcodeproj"),
        );
        let elsewhere = build_folder(&dd, "App-ddd", &tmp.path().join("code/App.xcodeproj"));
        let no_info = dd.join("ModuleCache.noindex");
        fs::create_dir_all(&no_info).unwrap();
        let broken = build_folder(&dd, "App-eee", &project);
        fs::write(broken.join("info.plist"), "<plist><dict><key>Works").unwrap();
        let no_key = build_folder(&dd, "App-fff", &project);
        info("LastAccessedDate", &project)
            .to_file_xml(no_key.join("info.plist"))
            .unwrap();

        assert_eq!(remove_for_worktree(&dd, &path_forms(&worktree)), 2);

        assert!(!own.exists());
        assert!(!own_nested.exists());
        for kept in [&sibling, &elsewhere, &no_info, &broken, &no_key] {
            assert!(kept.exists(), "{} should stay", kept.display());
        }
    }

    #[cfg(unix)]
    #[test]
    fn leaves_a_symlink_and_its_target() {
        let (tmp, dd, workspaces) = scratch();
        let worktree = workspaces.join("app/feat-1");
        let target = build_folder(tmp.path(), "App-real", &worktree.join("App.xcodeproj"));
        let link = dd.join("App-aaa");
        std::os::unix::fs::symlink(&target, &link).unwrap();

        assert_eq!(remove_for_worktree(&dd, &path_forms(&worktree)), 0);

        assert!(link.symlink_metadata().is_ok());
        assert!(target.join("Build/out.o").exists());
    }

    #[test]
    fn reads_an_xml_info_plist() {
        let (_tmp, dd, workspaces) = scratch();
        let project = workspaces.join("app/feat-1/App.xcodeproj");
        let folder = build_folder(&dd, "App-aaa", &project);

        let bytes = fs::read(folder.join("info.plist")).unwrap();
        assert!(bytes.starts_with(b"<?xml"));
        assert_eq!(project_of(&folder), Some(project));
    }

    #[test]
    fn reads_a_binary_info_plist() {
        let (_tmp, dd, workspaces) = scratch();
        let project = workspaces.join("app/feat-1/App.xcodeproj");
        let folder = build_folder(&dd, "App-aaa", &project);
        info("WorkspacePath", &project)
            .to_file_binary(folder.join("info.plist"))
            .unwrap();

        let bytes = fs::read(folder.join("info.plist")).unwrap();
        assert!(bytes.starts_with(b"bplist"));
        assert_eq!(project_of(&folder), Some(project));
    }

    /// Xcode may record the resolved path of a worktree that conductor knows through a symlink.
    #[cfg(unix)]
    #[test]
    fn matches_the_resolved_path_of_a_worktree_that_is_gone() {
        let (tmp, dd, workspaces) = scratch();
        let link = tmp.path().join("link");
        std::os::unix::fs::symlink(&workspaces, &link).unwrap();
        let resolved = workspaces.canonicalize().unwrap();
        let folder = build_folder(&dd, "App-aaa", &resolved.join("app/feat-1/App.xcodeproj"));

        let roots = path_forms(&link.join("app/feat-1"));
        assert_eq!(remove_for_worktree(&dd, &roots), 1);
        assert!(!folder.exists());
    }

    #[test]
    fn an_unsafe_worktree_path_matches_nothing() {
        let (_tmp, dd, workspaces) = scratch();
        let folder = build_folder(&dd, "App-aaa", &workspaces.join("app/feat-1/App.xcodeproj"));

        for path in ["", "/", "app/feat-1", "/tmp", "/tmp/a/../.."] {
            let roots = path_forms(Path::new(path));
            assert!(roots.is_empty(), "{path:?} gave {roots:?}");
            assert_eq!(remove_for_worktree(&dd, &roots), 0);
        }
        assert!(folder.exists());
    }

    #[test]
    fn a_missing_derived_data_folder_is_fine() {
        let (tmp, _dd, workspaces) = scratch();
        let missing = tmp.path().join("none");
        let roots = path_forms(&workspaces.join("app/feat-1"));
        assert_eq!(remove_for_worktree(&missing, &roots), 0);
        assert_eq!(remove_leftovers(&missing, &workspaces), 0);
    }

    #[test]
    fn the_sweep_keeps_the_folder_of_a_live_worktree_without_its_project() {
        let (_tmp, dd, workspaces) = scratch();
        fs::create_dir_all(workspaces.join("app/feat-live")).unwrap();
        let live = build_folder(
            &dd,
            "App-aaa",
            &workspaces.join("app/feat-live/App.xcodeproj"),
        );
        let gone = build_folder(
            &dd,
            "App-bbb",
            &workspaces.join("app/feat-gone/App.xcodeproj"),
        );

        assert_eq!(remove_leftovers(&dd, &workspaces), 1);
        assert!(live.exists());
        assert!(!gone.exists());
    }

    #[test]
    fn the_sweep_removes_nothing_without_the_workspaces_folder() {
        let (tmp, dd, _workspaces) = scratch();
        let unmounted = tmp.path().join("unmounted");
        let folder = build_folder(&dd, "App-aaa", &unmounted.join("app/feat-1/App.xcodeproj"));

        assert_eq!(remove_leftovers(&dd, &unmounted), 0);
        assert!(folder.exists());
    }
}
