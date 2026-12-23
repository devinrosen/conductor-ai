//! What the service gets from the environment of `conductor server install`: a `PATH` with the
//! tools the server runs, and `CONDUCTOR_HOME`. Everything else stays out, and what the user may
//! have expected to be stored gives a warning.

use std::collections::HashSet;
use std::ffi::OsString;
use std::net::IpAddr;
use std::path::{Path, PathBuf};

use super::{log, service_error, ServiceSpec};
use crate::error::Result;
use crate::server_token;

/// The programs the server runs.
const TOOLS: [&str; 4] = ["gh", "git", "claude", "tmux"];

/// Folders that belong on every `PATH`.
const STANDARD_DIRS: [&str; 6] = [
    "/opt/homebrew/bin",
    "/usr/local/bin",
    "/usr/bin",
    "/bin",
    "/usr/sbin",
    "/sbin",
];

/// The options of `conductor server install`.
#[derive(Debug, Clone, Copy, Default)]
pub struct InstallOptions {
    pub host: Option<IpAddr>,
    pub port: Option<u16>,
    pub allow_plain_http: bool,
}

/// Reads one environment variable; `None` when it is unset.
type VarReader = Box<dyn Fn(&str) -> Option<OsString>>;

/// The process that installs the service.
pub struct Caller {
    var: VarReader,
    home: PathBuf,
    conductor_dir: PathBuf,
    current_exe: PathBuf,
    standard_dirs: Vec<PathBuf>,
}

impl Caller {
    /// This process.
    pub fn current() -> Result<Self> {
        let home =
            dirs::home_dir().ok_or_else(|| service_error("can't find the home folder".into()))?;
        Ok(Self {
            var: Box::new(|name| std::env::var_os(name)),
            home,
            conductor_dir: crate::config::conductor_dir().clone(),
            current_exe: std::env::current_exe()?,
            standard_dirs: STANDARD_DIRS.iter().map(PathBuf::from).collect(),
        })
    }

    /// The value of a variable; `None` when it is unset or blank.
    fn var(&self, name: &str) -> Option<OsString> {
        (self.var)(name).filter(|value| !value.to_string_lossy().trim().is_empty())
    }

    /// The service to install, and the warnings about what isn't stored or wasn't found.
    pub fn spec(&self, options: InstallOptions) -> Result<(ServiceSpec, Vec<String>)> {
        let program = self.program();
        let (path, missing) = self.service_path(&program);
        let mut warnings: Vec<String> = missing
            .into_iter()
            .map(|tool| {
                format!(
                    "can't find `{tool}`, which the server needs: install it, then run \
                     `conductor server install` again to store its folder"
                )
            })
            .collect();
        warnings.extend(self.warnings_for_unstored_variables());
        let conductor_home = match self.var("CONDUCTOR_HOME") {
            Some(home) => Some(std::path::absolute(&home).map_err(|e| {
                service_error(format!("can't resolve CONDUCTOR_HOME {home:?}: {e}"))
            })?),
            None => None,
        };
        let spec = ServiceSpec {
            program,
            host: options.host,
            port: options.port,
            allow_plain_http: options.allow_plain_http,
            path,
            conductor_home,
            log: log::path(&std::path::absolute(&self.conductor_dir).map_err(|e| {
                service_error(format!(
                    "can't resolve the conductor folder {}: {e}",
                    self.conductor_dir.display()
                ))
            })?),
            working_dir: self.home.clone(),
        };
        Ok((spec, warnings))
    }

    /// The installed `conductor`, else the running one. The installed one comes first so that a
    /// checkout's build, which `cargo clean` removes, doesn't end up in the service.
    fn program(&self) -> PathBuf {
        let cargo_home = self
            .var("CARGO_HOME")
            .map(PathBuf::from)
            .filter(|dir| dir.is_absolute())
            .unwrap_or_else(|| self.home.join(".cargo"));
        let installed = cargo_home.join("bin").join("conductor");
        if is_executable(&installed) {
            installed
        } else {
            self.current_exe.clone()
        }
    }

    /// The `PATH` to store, and the [`TOOLS`] that aren't on it. The caller's folders come first
    /// and in their order, so the service finds the same programs as the caller's shell.
    fn service_path(&self, program: &Path) -> (String, Vec<&'static str>) {
        let callers = self.var("PATH").unwrap_or_default();
        let mut seen = HashSet::new();
        let mut dirs: Vec<PathBuf> = std::env::split_paths(&callers)
            .chain(program.parent().map(Path::to_path_buf))
            .chain(self.standard_dirs.iter().cloned())
            .filter(|dir| storable(dir) && seen.insert(dir.clone()))
            .collect();
        let local = self.home.join(".local").join("bin");
        let mut missing = Vec::new();
        for tool in TOOLS {
            if dirs.iter().any(|dir| is_executable(&dir.join(tool))) {
                continue;
            }
            if storable(&local) && is_executable(&local.join(tool)) {
                dirs.push(local.clone());
            } else {
                missing.push(tool);
            }
        }
        let dirs: Vec<&str> = dirs.iter().filter_map(|dir| dir.to_str()).collect();
        (dirs.join(":"), missing)
    }

    /// A warning for each set variable that changes a server started by hand and that the service
    /// doesn't get. Never the value: it may be a token.
    fn warnings_for_unstored_variables(&self) -> Vec<String> {
        const USE_THE_FLAG: &str = "the service uses the address given with --host and --port";
        [
            (
                server_token::ENV_VAR,
                "the service uses the token file (`conductor server token`)",
            ),
            (
                server_token::OLD_ENV_VAR,
                "the service uses the token file (`conductor server token`)",
            ),
            ("CONDUCTOR_HOST", USE_THE_FLAG),
            ("CONDUCTOR_PORT", USE_THE_FLAG),
            (
                "CONDUCTOR_DB_PATH",
                "the service uses the database in the conductor home",
            ),
        ]
        .into_iter()
        .filter(|(name, _)| self.var(name).is_some())
        .map(|(name, instead)| format!("{name} is set here and isn't stored: {instead}"))
        .collect()
    }
}

/// Whether `dir` is a folder that a `PATH` in a property list can hold.
fn storable(dir: &Path) -> bool {
    dir.is_absolute() && dir.to_str().is_some_and(|d| !d.contains(':')) && dir.is_dir()
}

fn is_executable(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.is_file() && meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        meta.is_file()
    }
}

#[cfg(all(test, unix))]
pub(super) mod tests {
    use super::*;
    use std::collections::HashMap;

    /// A caller with `vars` and a home of its own, and no standard folders.
    pub(crate) fn caller(home: &Path, vars: &[(&str, &str)]) -> Caller {
        let vars: HashMap<String, OsString> = vars
            .iter()
            .map(|(name, value)| (name.to_string(), OsString::from(value)))
            .collect();
        Caller {
            var: Box::new(move |name| vars.get(name).cloned()),
            home: home.to_path_buf(),
            conductor_dir: home.join(".conductor"),
            current_exe: home.join("checkout/target/debug/conductor"),
            standard_dirs: Vec::new(),
        }
    }

    fn tool(dir: &Path, name: &str) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::create_dir_all(dir).unwrap();
        let path = dir.join(name);
        std::fs::write(&path, "").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn str(path: &Path) -> &str {
        path.to_str().unwrap()
    }

    #[test]
    fn the_path_keeps_the_callers_order_and_drops_what_launchd_cant_use() {
        let home = tempfile::tempdir().unwrap();
        let (a, b) = (home.path().join("a"), home.path().join("b"));
        let standard = home.path().join("standard");
        for name in ["gh", "git"] {
            tool(&b, name);
        }
        tool(&a, "claude");
        tool(&standard, "tmux");
        let gone = home.path().join("gone");
        let path = [str(&b), "relative/bin", str(&gone), str(&a), str(&b), ""].join(":");
        let mut caller = caller(home.path(), &[("PATH", &path)]);
        caller.standard_dirs = vec![a.clone(), standard.clone()];
        let (stored, missing) = caller.service_path(Path::new("/nowhere/conductor"));
        assert_eq!(stored, [str(&b), str(&a), str(&standard)].join(":"));
        assert!(missing.is_empty(), "{missing:?}");
    }

    #[test]
    fn a_tool_in_local_bin_adds_that_folder_and_a_missing_one_warns() {
        let home = tempfile::tempdir().unwrap();
        let bin = home.path().join("bin");
        tool(&bin, "git");
        // Not executable, so it doesn't count.
        std::fs::write(bin.join("gh"), "").unwrap();
        let local = home.path().join(".local/bin");
        tool(&local, "claude");
        tool(&local, "tmux");
        let caller = caller(home.path(), &[("PATH", str(&bin))]);
        let (spec, warnings) = caller.spec(InstallOptions::default()).unwrap();
        assert_eq!(spec.path, [str(&bin), str(&local)].join(":"));
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("`gh`"), "{warnings:?}");
    }

    #[test]
    fn the_installed_conductor_comes_before_the_running_one() {
        let home = tempfile::tempdir().unwrap();
        let running = home.path().join("checkout/target/debug/conductor");
        assert_eq!(caller(home.path(), &[]).program(), running);

        let default = home.path().join(".cargo/bin");
        tool(&default, "conductor");
        assert_eq!(
            caller(home.path(), &[]).program(),
            default.join("conductor")
        );

        let cargo_home = home.path().join("cargo");
        tool(&cargo_home.join("bin"), "conductor");
        let caller = caller(home.path(), &[("CARGO_HOME", str(&cargo_home))]);
        assert_eq!(caller.program(), cargo_home.join("bin/conductor"));
    }

    #[test]
    fn variables_that_arent_stored_warn_without_their_value() {
        let home = tempfile::tempdir().unwrap();
        let names = [
            "CONDUCTOR_SERVER_TOKEN",
            "CONDUCTOR_WEB_TOKEN",
            "CONDUCTOR_HOST",
            "CONDUCTOR_PORT",
            "CONDUCTOR_DB_PATH",
        ];
        let vars: Vec<(&str, &str)> = names.iter().map(|name| (*name, "s3cret")).collect();
        let warnings = caller(home.path(), &vars).warnings_for_unstored_variables();
        assert_eq!(warnings.len(), names.len(), "{warnings:?}");
        for (warning, name) in warnings.iter().zip(names) {
            assert!(warning.starts_with(name), "{warning}");
            assert!(!warning.contains("s3cret"), "{warning}");
        }
        assert!(warnings[0].contains("token file"), "{warnings:?}");
        // Blank counts as unset.
        let blank = caller(home.path(), &[("CONDUCTOR_SERVER_TOKEN", " ")]);
        assert!(blank.warnings_for_unstored_variables().is_empty());
    }

    #[test]
    fn conductor_home_is_stored_absolute_and_only_when_set() {
        let home = tempfile::tempdir().unwrap();
        let spec = |value: &str| {
            let caller = caller(home.path(), &[("CONDUCTOR_HOME", value)]);
            caller.spec(InstallOptions::default()).unwrap().0
        };
        assert_eq!(spec("").conductor_home, None);
        assert_eq!(spec("/x/home").conductor_home, Some("/x/home".into()));
        assert_eq!(
            spec("scratch").conductor_home,
            Some(std::env::current_dir().unwrap().join("scratch"))
        );
    }
}
