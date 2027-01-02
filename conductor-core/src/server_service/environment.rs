//! The environment of a service: a `PATH` with the tools the server or the queue runner runs,
//! and the `CONDUCTOR_HOME` of `conductor server install` or `conductor queue service install`.
//! The `PATH` is the given one, that of the replaced agent or a fixed list; the caller's only
//! fills in for a tool found nowhere else. Everything else stays out, and what the user may have
//! expected to be stored gives a warning.

use std::ffi::OsString;
use std::net::IpAddr;
use std::path::{Path, PathBuf};

use super::{service_error, Job, JobSpec, ServiceSpec};
use crate::error::Result;
use crate::server_token;

/// The programs the server and the queue runner's runs use.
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
#[derive(Debug, Clone, Default)]
pub struct InstallOptions {
    pub host: Option<IpAddr>,
    pub port: Option<u16>,
    pub allow_plain_http: bool,
    /// The `PATH` to store as it is.
    pub path: Option<String>,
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

    /// The server's service to install, and the warnings about what isn't stored or wasn't found.
    /// `replaced_path` is the `PATH` of the agent it replaces ([`super::Service::installed_path`]).
    pub fn spec(
        &self,
        options: InstallOptions,
        replaced_path: Option<&str>,
    ) -> Result<(ServiceSpec, Vec<String>)> {
        self.spec_for(Job::Server, options, replaced_path)
    }

    /// The queue runner's service to install, and the warnings, as [`Self::spec`]. It has no
    /// options: the runner listens on nothing, and its `PATH` is chosen as for a server without
    /// `--path`.
    pub fn runner_spec(&self, replaced_path: Option<&str>) -> Result<(ServiceSpec, Vec<String>)> {
        self.spec_for(Job::QueueRunner, InstallOptions::default(), replaced_path)
    }

    fn spec_for(
        &self,
        job: Job,
        options: InstallOptions,
        replaced_path: Option<&str>,
    ) -> Result<(ServiceSpec, Vec<String>)> {
        let program = self.program();
        let noun = job.noun();
        let (path, mut warnings) = match options.path {
            Some(path) => {
                let dirs = entries(&path);
                let warnings: Vec<String> = TOOLS
                    .into_iter()
                    .filter(|tool| !has_tool(&dirs, tool))
                    .map(|tool| {
                        format!("the given `--path` has no `{tool}`, which the {noun} needs")
                    })
                    .collect();
                (path, warnings)
            }
            None => {
                let (path, missing) = self.service_path(&program, replaced_path);
                let warnings = missing
                    .into_iter()
                    .map(|tool| {
                        format!(
                            "can't find `{tool}`, which the {noun} needs: install it, then run \
                             `conductor {} install` again to store its folder",
                            job.command()
                        )
                    })
                    .collect();
                (path, warnings)
            }
        };
        warnings.extend(self.warnings_for_unstored_variables(job));
        let conductor_home = match self.var("CONDUCTOR_HOME") {
            Some(home) => Some(std::path::absolute(&home).map_err(|e| {
                service_error(format!("can't resolve CONDUCTOR_HOME {home:?}: {e}"))
            })?),
            None => None,
        };
        let spec = ServiceSpec {
            job: match job {
                Job::Server => JobSpec::Server {
                    host: options.host,
                    port: options.port,
                    allow_plain_http: options.allow_plain_http,
                },
                Job::QueueRunner => JobSpec::QueueRunner,
            },
            program,
            path,
            conductor_home,
            log: job.log(&std::path::absolute(&self.conductor_dir).map_err(|e| {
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

    /// The `PATH` to store when none is given, and the [`TOOLS`] that aren't on it. It starts from
    /// `replaced`, the `PATH` of the agent being replaced, unchanged, or else from a fixed list.
    ///
    /// The caller can be an agent's session, whose `PATH` isn't the person's: its folders can be
    /// gone later or hold wrappers meant for that session. So a folder of the caller is added only
    /// for a tool that is found nowhere else.
    fn service_path(&self, program: &Path, replaced: Option<&str>) -> (String, Vec<&'static str>) {
        let mut dirs = replaced.map_or_else(Vec::new, entries);
        if let Some(dir) = program.parent() {
            add_dir(&mut dirs, dir);
        }
        if replaced.is_none() {
            // Also those that don't exist yet: a tool installed there later is then found.
            for dir in [".local/bin", ".cargo/bin"] {
                add_dir(&mut dirs, &self.home.join(dir));
            }
            for dir in &self.standard_dirs {
                add_dir(&mut dirs, dir);
            }
        }
        let callers = self.var("PATH").unwrap_or_default();
        let mut missing = Vec::new();
        for tool in TOOLS {
            if has_tool(&dirs, tool) {
                continue;
            }
            let found = std::env::split_paths(&callers)
                .find(|dir| path_entry(dir).is_some() && is_executable(&dir.join(tool)));
            match found {
                Some(dir) => add_dir(&mut dirs, &dir),
                None => missing.push(tool),
            }
        }
        (dirs.join(":"), missing)
    }

    /// A warning for each set variable that changes a server or runner started by hand and that
    /// the service of `job` doesn't get. Never the value: it may be a token.
    fn warnings_for_unstored_variables(&self, job: Job) -> Vec<String> {
        const USE_THE_FLAG: &str = "the service uses the address given with --host and --port";
        let runner = [(
            "CONDUCTOR_DB_PATH",
            "the runner uses the database in the conductor home",
        )];
        let server = [
            (
                server_token::ENV_VAR,
                "the service uses the token file (~/.conductor/server-token), or a server key",
            ),
            (
                server_token::OLD_ENV_VAR,
                "the service uses the token file (~/.conductor/server-token), or a server key",
            ),
            ("CONDUCTOR_HOST", USE_THE_FLAG),
            ("CONDUCTOR_PORT", USE_THE_FLAG),
            (
                "CONDUCTOR_DB_PATH",
                "the service uses the database in the conductor home",
            ),
        ];
        let vars: &[(&str, &str)] = match job {
            Job::Server => &server,
            Job::QueueRunner => &runner,
        };
        vars.iter()
            .filter(|(name, _)| self.var(name).is_some())
            .map(|(name, instead)| format!("{name} is set here and isn't stored: {instead}"))
            .collect()
    }
}

/// The entries of `path`, which `join(":")` turns back into the same text.
fn entries(path: &str) -> Vec<String> {
    path.split(':').map(str::to_string).collect()
}

/// `dir` as an entry of a `PATH` in a property list; `None` when that can't hold it.
fn path_entry(dir: &Path) -> Option<&str> {
    dir.to_str()
        .filter(|entry| dir.is_absolute() && !entry.contains(':'))
}

/// Add `dir` at the end of `dirs`, unless it is there or can't be stored.
fn add_dir(dirs: &mut Vec<String>, dir: &Path) {
    if let Some(entry) = path_entry(dir) {
        if !dirs.iter().any(|there| Path::new(there) == dir) {
            dirs.push(entry.to_string());
        }
    }
}

/// Whether one of `dirs` has the program `tool`. A relative folder doesn't count: the service has
/// another working folder than the caller.
fn has_tool(dirs: &[String], tool: &str) -> bool {
    dirs.iter()
        .map(Path::new)
        .any(|dir| dir.is_absolute() && is_executable(&dir.join(tool)))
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

    pub(crate) fn tool(dir: &Path, name: &str) {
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
    fn a_new_agent_gets_the_fixed_list_without_repeats() {
        let home = tempfile::tempdir().unwrap();
        let (local, cargo) = (
            home.path().join(".local/bin"),
            home.path().join(".cargo/bin"),
        );
        let mut caller = caller(home.path(), &[]);
        caller.standard_dirs = STANDARD_DIRS.iter().map(PathBuf::from).collect();
        let standard = "/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin";
        let (stored, _) = caller.service_path(Path::new("/x/conductor"), None);
        assert_eq!(stored, ["/x", str(&local), str(&cargo), standard].join(":"));
        let (stored, _) = caller.service_path(&cargo.join("conductor"), None);
        assert_eq!(stored, [str(&cargo), str(&local), standard].join(":"));
    }

    #[test]
    fn a_new_agent_takes_only_the_callers_folders_it_needs() {
        let home = tempfile::tempdir().unwrap();
        let dir = |name: &str| home.path().join(name);
        let (session, unused, a, b) = (dir("session"), dir("unused"), dir("a"), dir("b"));
        let standard = dir("standard");
        // The session wraps a tool that a standard folder has.
        tool(&session, "git");
        tool(&standard, "git");
        tool(&unused, "other");
        tool(&a, "gh");
        tool(&b, "claude");
        tool(&b, "tmux");
        let gone = dir("gone");
        let path = [
            str(&session),
            "relative/bin",
            str(&gone),
            str(&unused),
            str(&a),
            str(&b),
            str(&a),
            "",
        ]
        .join(":");
        let mut caller = caller(home.path(), &[("PATH", &path)]);
        caller.standard_dirs = vec![standard.clone()];
        let (stored, missing) = caller.service_path(Path::new("/x/conductor"), None);
        let (local, cargo) = (dir(".local/bin"), dir(".cargo/bin"));
        let expected = [
            "/x",
            str(&local),
            str(&cargo),
            str(&standard),
            str(&a),
            str(&b),
        ];
        assert_eq!(stored, expected.join(":"));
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
        let (spec, warnings) = caller.spec(InstallOptions::default(), None).unwrap();
        let program = home.path().join("checkout/target/debug");
        let cargo = home.path().join(".cargo/bin");
        assert_eq!(
            spec.path,
            [str(&program), str(&local), str(&cargo), str(&bin)].join(":")
        );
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
        let warnings = caller(home.path(), &vars).warnings_for_unstored_variables(Job::Server);
        assert_eq!(warnings.len(), names.len(), "{warnings:?}");
        for (warning, name) in warnings.iter().zip(names) {
            assert!(warning.starts_with(name), "{warning}");
            assert!(!warning.contains("s3cret"), "{warning}");
        }
        assert!(warnings[0].contains("token file"), "{warnings:?}");
        // Blank counts as unset.
        let blank = caller(home.path(), &[("CONDUCTOR_SERVER_TOKEN", " ")]);
        assert!(blank
            .warnings_for_unstored_variables(Job::Server)
            .is_empty());
    }

    #[test]
    fn conductor_home_is_stored_absolute_and_only_when_set() {
        let home = tempfile::tempdir().unwrap();
        let spec = |value: &str| {
            let caller = caller(home.path(), &[("CONDUCTOR_HOME", value)]);
            caller.spec(InstallOptions::default(), None).unwrap().0
        };
        assert_eq!(spec("").conductor_home, None);
        assert_eq!(spec("/x/home").conductor_home, Some("/x/home".into()));
        assert_eq!(
            spec("scratch").conductor_home,
            Some(std::env::current_dir().unwrap().join("scratch"))
        );
    }
}
