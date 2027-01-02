//! A service as a launchd user agent. A user agent and not a system daemon: the server and the
//! queue runner need the user's keychain, home folder and Tailscale, so they run while the user
//! is logged in.

use std::ffi::OsStr;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use super::{plist, service_error, Installed, Job, RunState, ServiceManager, ServiceSpec};
use crate::error::Result;
use crate::notify::repo_hooks::shell_quote;

/// How often loading the agent is tried: launchd takes a moment to let go of the old one.
const BOOTSTRAP_TRIES: u32 = 10;

/// The agent of one [`Job`] of one user, named by [`Job::label`].
pub struct Launchd {
    pub(super) job: Job,
    pub(super) launchctl: PathBuf,
    pub(super) agents_dir: PathBuf,
    pub(super) uid: u32,
    /// The pause between two tries to load the agent.
    pub(super) retry_delay: Duration,
    /// How long a stopped agent may take to go. launchd kills it after 20 seconds.
    pub(super) stop_timeout: Duration,
}

impl Launchd {
    /// This user's launchd, for `job`.
    pub(super) fn system(job: Job) -> Result<Self> {
        let home = dirs::home_dir()
            .ok_or_else(|| service_error("can't find the home folder".to_string()))?;
        #[cfg(unix)]
        // SAFETY: getuid has no preconditions and can't fail.
        let uid = unsafe { libc::getuid() };
        #[cfg(not(unix))]
        let uid = 0;
        Ok(Self {
            job,
            launchctl: PathBuf::from("launchctl"),
            agents_dir: home.join("Library").join("LaunchAgents"),
            uid,
            retry_delay: Duration::from_secs(2),
            stop_timeout: Duration::from_secs(30),
        })
    }

    fn domain(&self) -> String {
        format!("gui/{}", self.uid)
    }

    fn label(&self) -> &'static str {
        self.job.label()
    }

    fn target(&self) -> String {
        format!("{}/{}", self.domain(), self.label())
    }

    fn launchctl<S: AsRef<OsStr>>(&self, args: &[S]) -> Result<Output> {
        Command::new(&self.launchctl)
            .args(args)
            .stdin(Stdio::null())
            .output()
            .map_err(|e| service_error(format!("can't run {}: {e}", self.launchctl.display())))
    }

    /// Stop the agent, and wait until launchd has let go of it.
    fn unload(&self) -> Result<()> {
        // Also fails while the agent is on its way out, so `state` decides.
        let out = self.launchctl(&["bootout", &self.target()])?;
        let deadline = Instant::now() + self.stop_timeout;
        while self.state()?.loaded {
            if Instant::now() >= deadline {
                return Err(service_error(format!(
                    "launchd didn't stop {}: {}",
                    self.label(),
                    said(&out)
                )));
            }
            std::thread::sleep(self.retry_delay.min(Duration::from_millis(200)));
        }
        Ok(())
    }

    /// Load the agent, which starts it.
    fn load(&self) -> Result<()> {
        // A label disabled once stays disabled, and can't be loaded.
        self.launchctl(&["enable", &self.target()])?;
        let file = self.definition_path();
        let domain = self.domain();
        let mut tries = 0;
        loop {
            let out =
                self.launchctl(&[OsStr::new("bootstrap"), domain.as_ref(), file.as_os_str()])?;
            if out.status.success() {
                return Ok(());
            }
            let said = said(&out);
            if names_no_domain(&said) {
                return Err(service_error(format!(
                    "launchd has no session for this user ({said}): log in on the Mac itself, \
                     not only over SSH. The agent is in {} and starts at that login",
                    file.display()
                )));
            }
            tries += 1;
            if tries >= BOOTSTRAP_TRIES {
                return Err(service_error(format!(
                    "launchd didn't load {}: {said}. The {} isn't running; try `{}`",
                    file.display(),
                    self.job.noun(),
                    self.job.start_command()
                )));
            }
            std::thread::sleep(self.retry_delay);
        }
    }
}

impl ServiceManager for Launchd {
    fn definition_path(&self) -> PathBuf {
        self.agents_dir.join(format!("{}.plist", self.label()))
    }

    fn installed(&self) -> Result<Option<Installed>> {
        let path = self.definition_path();
        match std::fs::read(&path) {
            Ok(bytes) => Ok(Some(plist::parse(&bytes, self.job))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(service_error(format!("can't read {}: {e}", path.display()))),
        }
    }

    fn state(&self) -> Result<RunState> {
        let out = self.launchctl(&["print", &self.target()])?;
        // It fails when the agent isn't loaded.
        if !out.status.success() {
            return Ok(RunState::default());
        }
        Ok(parse_print(&String::from_utf8_lossy(&out.stdout)))
    }

    fn install(&self, spec: &ServiceSpec, keep_old: bool) -> Result<Option<PathBuf>> {
        let path = self.definition_path();
        // Everything that can fail on the disk comes before the old agent stops.
        let io = |what: &str, at: &Path| {
            let (what, at) = (what.to_string(), at.display().to_string());
            move |e: std::io::Error| service_error(format!("can't {what} {at}: {e}"))
        };
        std::fs::create_dir_all(&self.agents_dir)
            .map_err(io("create the agents folder", &self.agents_dir))?;
        let mut new = tempfile::NamedTempFile::new_in(&self.agents_dir)
            .map_err(io("create a temporary file in", &self.agents_dir))?;
        let temp = new.path().to_path_buf();
        new.write_all(&plist::to_xml(spec)?)
            .map_err(io("write", &temp))?;
        new.as_file().sync_all().map_err(io("sync", &temp))?;
        let kept = if keep_old { Some(keep(&path)?) } else { None };

        if self.state()?.loaded {
            self.unload()?;
        }
        new.persist(&path)
            .map_err(|e| service_error(format!("can't write {}: {}", path.display(), e.error)))?;
        self.load()?;
        Ok(kept)
    }

    fn remove(&self) -> Result<()> {
        if self.state()?.loaded {
            self.unload()?;
        }
        match std::fs::remove_file(self.definition_path()) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(service_error(format!(
                "can't remove {}: {e}",
                self.definition_path().display()
            ))),
            _ => Ok(()),
        }
    }

    fn restart(&self) -> Result<()> {
        if !self.state()?.loaded {
            return self.load();
        }
        let out = self.launchctl(&["kickstart", "-k", &self.target()])?;
        if out.status.success() {
            return Ok(());
        }
        Err(service_error(format!(
            "launchd didn't restart {}: {}",
            self.label(),
            said(&out)
        )))
    }

    fn reload_commands(&self) -> [String; 2] {
        let file = self.definition_path();
        [
            format!("launchctl bootout {}", self.target()),
            format!(
                "launchctl bootstrap {} {}",
                self.domain(),
                shell_quote(&file.display().to_string())
            ),
        ]
    }

    fn job_of(&self, pid: u32) -> Option<String> {
        let out = self.launchctl(&["list"]).ok()?;
        // PID, last exit status and label, one job per line.
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .find_map(|line| {
                let mut fields = line.split_whitespace();
                let is_it = fields.next()?.parse() == Ok(pid);
                is_it.then(|| fields.nth(1)).flatten().map(str::to_string)
            })
            .map(|label| format!("launchd job {label}"))
    }
}

/// Copy the definition at `path`, with its mode, to the first free name of `<path>.bak`,
/// `<path>.bak.1` and so on. launchd loads only names that end in `.plist`.
fn keep(path: &Path) -> Result<PathBuf> {
    let name = |n: u32| {
        let mut name = path.as_os_str().to_os_string();
        name.push(".bak");
        if n > 0 {
            name.push(format!(".{n}"));
        }
        PathBuf::from(name)
    };
    let mut n = 0;
    while name(n).symlink_metadata().is_ok() {
        n += 1;
    }
    let copy = name(n);
    std::fs::copy(path, &copy).map_err(|e| {
        service_error(format!(
            "can't copy {} to {}: {e}",
            path.display(),
            copy.display()
        ))
    })?;
    Ok(copy)
}

/// What a failed launchctl said.
fn said(out: &Output) -> String {
    let text = String::from_utf8_lossy(&out.stderr).trim().to_string();
    if text.is_empty() {
        format!("launchctl gave no reason ({})", out.status)
    } else {
        text
    }
}

/// Whether launchctl failed because the user has no login session.
fn names_no_domain(said: &str) -> bool {
    said.contains("Domain does not support specified action")
        || said.contains("Could not find domain")
}

/// The fields of `launchctl print` that count. Its output isn't a stable interface: only the
/// fields at the top level, which have one leading tab, are read, and without a pid the agent
/// isn't running.
fn parse_print(text: &str) -> RunState {
    let field = |name: &str| {
        text.lines().find_map(|line| {
            let line = line.strip_prefix('\t')?;
            line.strip_prefix(name)?.strip_prefix(" = ")
        })
    };
    RunState {
        loaded: true,
        pid: field("pid").and_then(|pid| pid.trim().parse().ok()),
        // A job that was submitted by a program has no file.
        definition: field("path")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn print_is_read_at_the_top_level_only() {
        let text = "gui/501/com.devinrosen.conductor-server = {\n\
                    \tactive count = 1\n\
                    \tpath = /Users/x/Library/LaunchAgents/a b.plist\n\
                    \ttype = LaunchAgent\n\
                    \tstate = running\n\n\
                    \tdefault environment = {\n\
                    \t\tpath = /nested\n\
                    \t\tpid = 1\n\
                    \t}\n\n\
                    \tpid = 17719\n\
                    }\n";
        assert_eq!(
            parse_print(text),
            RunState {
                loaded: true,
                pid: Some(17719),
                definition: Some("/Users/x/Library/LaunchAgents/a b.plist".into()),
            }
        );
        let stopped = parse_print("x = {\n\tstate = not running\n\t\tpid = 4\n}\n");
        assert_eq!((stopped.loaded, stopped.pid), (true, None));
        let submitted = parse_print("x = {\n\tpath = (submitted by launchctl.1)\n}\n");
        assert_eq!(submitted.definition, None);
    }

    #[test]
    fn only_a_missing_session_names_no_domain() {
        assert!(names_no_domain(
            "Bootstrap failed: 125: Domain does not support specified action"
        ));
        assert!(!names_no_domain("Bootstrap failed: 5: Input/output error"));
    }
}
