//! The four commands against a fake `launchctl` that keeps its state in a scratch folder. No test
//! here reaches the real launchd or `~/Library/LaunchAgents`.

use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use super::environment::{
    tests::{caller, tool},
    InstallOptions,
};
use super::launchd::Launchd;
use super::queue_runner::QueueRunnerService;
use super::*;
use crate::process_registry::ProcessKind;
use crate::queue::runner;

/// A process that can't exist, so that looking up its terminal finds nothing.
const NO_PID: u32 = 99_999_999;

/// The pid of the fake agent after its first start; each start after that adds one.
const FIRST_PID: u32 = 90_000_001;

/// What the fake `launchctl` does, with its state in the folder `@S@`:
/// `loaded` (the plist it was loaded from), `pid`, `list` (what `list` prints), `busy` (how many
/// times `bootstrap` still fails), `no-session` (`bootstrap` finds no login session), `flapping`
/// (each `print` shows another pid), `stopped` (its process exited, until the next start) and
/// `calls`. A start appends the file `says` to the log.
const LAUNCHCTL: &str = r#"#!/bin/sh
S='@S@'
echo "$1" >> "$S/calls"
start() {
  echo $(( $(cat "$S/pid") + 1 )) > "$S/pid"
  rm -f "$S/stopped"
  if [ -f "$S/says" ]; then cat "$S/says" >> "$S/home/.conductor/logs/conductor-server.log"; fi
}
case "$1" in
  print)
    if [ ! -f "$S/loaded" ]; then echo "Could not find service" >&2; exit 113; fi
    if [ -f "$S/flapping" ]; then echo $(( $(cat "$S/pid") + 1 )) > "$S/pid"; fi
    printf '%s = {\n\tpath = %s\n\tstate = running\n\tnested = {\n\t\tpid = 1\n\t}\n' "$2" "$(cat "$S/loaded")"
    if [ ! -f "$S/stopped" ]; then printf '\tpid = %s\n' "$(cat "$S/pid")"; fi
    echo '}' ;;
  list) if [ -f "$S/list" ]; then cat "$S/list"; fi ;;
  bootstrap)
    if [ -f "$S/no-session" ]; then
      echo "Bootstrap failed: 125: Domain does not support specified action" >&2; exit 125
    fi
    if [ -f "$S/busy" ] && [ "$(cat "$S/busy")" -gt 0 ]; then
      echo $(( $(cat "$S/busy") - 1 )) > "$S/busy"
      echo "Bootstrap failed: 5: Input/output error" >&2; exit 5
    fi
    [ -f "$3" ] || exit 5
    echo "$3" > "$S/loaded"
    start ;;
  bootout) [ -f "$S/loaded" ] || exit 3; rm "$S/loaded" ;;
  kickstart) [ "$2" = -k ] && [ -f "$S/loaded" ] || exit 113; start ;;
  enable) ;;
  *) exit 64 ;;
esac
"#;

/// A scratch home with a fake launchd for the agent of `job`, and a server that answers
/// `/health` when it is told to.
struct Mac {
    dir: tempfile::TempDir,
    health: Health,
    job: Job,
}

/// An HTTP listener that stands in for the server: 200 while `healthy`, else 503.
struct Health {
    address: SocketAddr,
    healthy: Arc<AtomicBool>,
}

impl Health {
    fn start() -> Self {
        let listener = TcpListener::bind((DEFAULT_HOST, 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let healthy = Arc::new(AtomicBool::new(true));
        let answer = Arc::clone(&healthy);
        // Ends with the test process.
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                if stream.read(&mut [0; 1024]).unwrap_or(0) == 0 {
                    continue;
                }
                let status = if answer.load(Ordering::SeqCst) {
                    "200 OK"
                } else {
                    "503 Service Unavailable"
                };
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
            }
        });
        Self { address, healthy }
    }
}

impl Mac {
    fn new() -> Self {
        Self::for_job(Job::Server)
    }

    /// A Mac whose fake launchd has the agent of `job`.
    fn for_job(job: Job) -> Self {
        let mac = Self {
            dir: tempfile::tempdir().unwrap(),
            health: Health::start(),
            job,
        };
        std::fs::create_dir_all(mac.agents()).unwrap();
        std::fs::create_dir_all(mac.log().parent().unwrap()).unwrap();
        mac.set("pid", &(FIRST_PID - 1).to_string());
        let script = LAUNCHCTL.replace("@S@", mac.dir.path().to_str().unwrap());
        // Written by another process: a test thread that forks while this one has the file open
        // for writing would make running it fail with "text file busy".
        let mut sh = Command::new("sh")
            .args(["-c", "cat > \"$1\" && chmod 755 \"$1\"", "sh"])
            .arg(mac.dir.path().join("launchctl"))
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = sh.stdin.take().unwrap();
        stdin.write_all(script.as_bytes()).unwrap();
        drop(stdin);
        assert!(sh.wait().unwrap().success());
        mac
    }

    fn home(&self) -> PathBuf {
        self.dir.path().join("home")
    }

    fn agents(&self) -> PathBuf {
        self.home().join("Library/LaunchAgents")
    }

    fn plist(&self) -> PathBuf {
        self.agents().join(format!("{}.plist", self.job.label()))
    }

    fn conductor_dir(&self) -> PathBuf {
        self.home().join(".conductor")
    }

    fn log(&self) -> PathBuf {
        log::path(&self.conductor_dir())
    }

    /// Set the state `name` of the fake launchctl.
    fn set(&self, name: &str, value: &str) {
        std::fs::write(self.dir.path().join(name), value).unwrap();
    }

    /// The fake launchd's agent of the Mac's job.
    fn launchd(&self) -> Launchd {
        Launchd {
            job: self.job,
            launchctl: self.dir.path().join("launchctl"),
            agents_dir: self.agents(),
            uid: 501,
            retry_delay: Duration::from_millis(1),
            stop_timeout: Duration::from_secs(10),
        }
    }

    fn service(&self) -> Service {
        Service {
            manager: Box::new(self.launchd()),
            conductor_dir: self.conductor_dir(),
            healthy_within: Duration::from_secs(10),
            poll: Duration::from_millis(5),
        }
    }

    /// A service that gives up soon, for a server that never answers.
    fn impatient(&self) -> Service {
        Service {
            healthy_within: Duration::from_millis(100),
            ..self.service()
        }
    }

    /// Without the listener's address the default one applies, which this machine may use.
    fn spec(&self) -> ServiceSpec {
        self.spec_from(&[], None).0
    }

    /// The spec and warnings of `conductor server install`, called with the environment `vars` and
    /// `--path`, for the agent that is installed now.
    fn spec_from(&self, vars: &[(&str, &str)], path: Option<&str>) -> (ServiceSpec, Vec<String>) {
        let options = InstallOptions {
            port: Some(self.health.address.port()),
            path: path.map(str::to_string),
            ..InstallOptions::default()
        };
        let replaced = self.service().installed_path().unwrap();
        caller(&self.home(), vars)
            .spec(options, replaced.as_deref())
            .unwrap()
    }

    /// The plan for [`Self::spec`].
    fn plan(&self, servers: &[ProcessRecord]) -> Result<InstallPlan> {
        self.plan_for(self.spec(), servers)
    }

    /// The plan for `spec`. The listener has the address before the agent does, unlike a real
    /// server, so planning goes through a port that is free.
    fn plan_for(&self, spec: ServiceSpec, servers: &[ProcessRecord]) -> Result<InstallPlan> {
        let mut free = spec.clone();
        if let JobSpec::Server { port, .. } = &mut free.job {
            *port = Some(free_port());
        }
        let mut plan = self.service().plan_install(free, servers)?;
        plan.spec = spec;
        Ok(plan)
    }

    /// Install `spec`, and return the `PATH` that the agent's file then has.
    fn stored_path(&self, spec: ServiceSpec) -> String {
        let plan = self.plan_for(spec, &[]).unwrap();
        self.service().install(plan).unwrap();
        self.service().installed_path().unwrap().unwrap()
    }

    /// The folder of the `conductor` that is installed.
    fn program_dir(&self) -> String {
        let dir = self.home().join("checkout/target/debug");
        dir.to_str().unwrap().to_string()
    }

    /// A new folder `name` with the programs `tools`.
    fn bin(&self, name: &str, tools: &[&str]) -> String {
        let dir = self.dir.path().join(name);
        std::fs::create_dir_all(&dir).unwrap();
        for name in tools {
            tool(&dir, name);
        }
        dir.to_str().unwrap().to_string()
    }

    fn install(&self) -> Started {
        self.service().install(self.plan(&[]).unwrap()).unwrap()
    }

    /// An agent a person set up: `body` is the inside of its dictionary. It is loaded and runs.
    fn by_hand(&self, body: &str) {
        std::fs::write(
            self.plist(),
            format!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<plist version=\"1.0\"><dict>\
                 <key>Label</key><string>{LABEL}</string>{body}</dict></plist>"
            ),
        )
        .unwrap();
        self.set("loaded", self.plist().to_str().unwrap());
        self.set("pid", &NO_PID.to_string());
    }

    /// The launchctl commands so far that change something, and forget them.
    fn changes(&self) -> Vec<String> {
        let calls = self.dir.path().join("calls");
        let text = std::fs::read_to_string(&calls).unwrap_or_default();
        let _ = std::fs::remove_file(calls);
        text.lines()
            .filter(|call| !matches!(*call, "print" | "list"))
            .map(str::to_string)
            .collect()
    }
}

/// A port nothing listens on.
fn free_port() -> u16 {
    let listener = TcpListener::bind((DEFAULT_HOST, 0)).unwrap();
    listener.local_addr().unwrap().port()
}

fn record(kind: ProcessKind, pid: u32, parent_pid: Option<u32>) -> ProcessRecord {
    ProcessRecord {
        pid,
        kind,
        exe: "/bin/conductor".into(),
        git_sha: "abc1234".into(),
        commit_time: String::new(),
        version: "0.43.0".into(),
        started_at: String::new(),
        parent_pid,
        cwd: Some("/work/checkout".into()),
    }
}

/// The body of an agent that runs the old program on port 4000 with `token` in its environment.
fn conductor_web(token: &str) -> String {
    format!(
        "<key>ProgramArguments</key><array><string>/home/x/.cargo/bin/conductor-web</string>\
         </array><key>EnvironmentVariables</key><dict><key>CONDUCTOR_PORT</key>\
         <string>4000</string><key>LANG</key><string>C</string><key>CONDUCTOR_WEB_TOKEN</key>\
         <string>{token}</string></dict>"
    )
}

/// The body of an agent with `vars` in its environment.
fn agent_with(vars: &[(&str, &str)]) -> String {
    let vars: String = vars
        .iter()
        .map(|(name, value)| format!("<key>{name}</key><string>{value}</string>"))
        .collect();
    format!(
        "<key>Program</key><string>/usr/bin/true</string>\
         <key>EnvironmentVariables</key><dict>{vars}</dict>"
    )
}

fn mode(path: &Path) -> u32 {
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}

// --- The property list ---------------------------------------------------------------------------

#[test]
fn the_plist_holds_the_program_the_log_and_nothing_else_of_the_environment() {
    let home = tempfile::tempdir().unwrap();
    let bin = home.path().join("bin");
    std::fs::create_dir(&bin).unwrap();
    let bin = bin.to_str().unwrap();
    let vars = [
        ("PATH", bin),
        ("CONDUCTOR_HOME", "/data/conductor"),
        ("CONDUCTOR_SERVER_TOKEN", "s3cret"),
        ("CONDUCTOR_WEB_TOKEN", "s3cret"),
        ("CONDUCTOR_HOST", "10.0.0.9"),
        ("ANTHROPIC_API_KEY", "s3cret"),
        ("GH_TOKEN", "s3cret"),
        ("LANG", "C"),
    ];
    let options = InstallOptions {
        host: Some("0.0.0.0".parse().unwrap()),
        port: Some(4000),
        allow_plain_http: true,
        path: None,
    };
    let (spec, _) = caller(home.path(), &vars).spec(options, None).unwrap();
    let job = plist::build(&spec).unwrap();

    let string = |key: &str| job.get(key).unwrap().as_string().unwrap();
    assert_eq!(string("Label"), "com.devinrosen.conductor-server");
    let program = home.path().join("checkout/target/debug/conductor");
    let args: Vec<&str> = job
        .get("ProgramArguments")
        .unwrap()
        .as_array()
        .unwrap()
        .iter()
        .map(|arg| arg.as_string().unwrap())
        .collect();
    assert_eq!(
        args,
        [
            program.to_str().unwrap(),
            "server",
            "run",
            "--host",
            "0.0.0.0",
            "--port",
            "4000",
            "--allow-plain-http"
        ]
    );
    let env: Vec<(&str, &str)> = job
        .get("EnvironmentVariables")
        .unwrap()
        .as_dictionary()
        .unwrap()
        .iter()
        .map(|(name, value)| (name.as_str(), value.as_string().unwrap()))
        .collect();
    let path = ["checkout/target/debug", ".local/bin", ".cargo/bin"]
        .map(|dir| home.path().join(dir).display().to_string())
        .join(":");
    assert_eq!(
        env,
        [
            ("PATH", path.as_str()),
            ("CONDUCTOR_HOME", "/data/conductor")
        ]
    );
    assert_eq!(string("WorkingDirectory"), home.path().to_str().unwrap());
    assert_eq!(job.get("RunAtLoad").unwrap().as_boolean(), Some(true));
    assert_eq!(job.get("KeepAlive").unwrap().as_boolean(), Some(true));
    let log = log::path(&home.path().join(".conductor"));
    for key in ["StandardOutPath", "StandardErrorPath"] {
        assert_eq!(string(key), log.to_str().unwrap());
    }
    assert_eq!(job.len(), 8, "{job:?}");
    let xml = String::from_utf8(plist::to_xml(&spec).unwrap()).unwrap();
    assert!(!xml.contains("s3cret"), "{xml}");
}

#[test]
fn without_options_the_plist_holds_the_bare_command_and_reads_back() {
    let home = tempfile::tempdir().unwrap();
    let (spec, _) = caller(home.path(), &[])
        .spec(InstallOptions::default(), None)
        .unwrap();
    let job = plist::build(&spec).unwrap();
    assert_eq!(
        job.get("ProgramArguments")
            .unwrap()
            .as_array()
            .unwrap()
            .len(),
        3
    );
    let env = job.get("EnvironmentVariables").unwrap();
    assert!(!env.as_dictionary().unwrap().contains_key("CONDUCTOR_HOME"));

    let read = plist::parse(&plist::to_xml(&spec).unwrap(), Job::Server);
    assert!(read.by_conductor && !read.runs_conductor_web, "{read:?}");
    assert_eq!((read.host, read.port), (None, None));
    assert_eq!(read.address(), spec.address());
    assert_eq!(read.log, Some(spec.log));
}

#[test]
fn an_agent_set_up_by_hand_is_read_whatever_its_form() {
    let mac = Mac::new();
    mac.by_hand(&conductor_web("s3cret"));
    let xml = std::fs::read(mac.plist()).unwrap();
    let mut binary = Vec::new();
    ::plist::Value::from_reader_xml(&xml[..])
        .unwrap()
        .to_writer_binary(&mut binary)
        .unwrap();
    for bytes in [xml, binary] {
        let read = plist::parse(&bytes, Job::Server);
        assert!(read.runs_conductor_web && !read.by_conductor, "{read:?}");
        assert_eq!((read.host, read.port), (None, Some(4000)));
        assert_eq!(read.token, Some(Secret("s3cret".into())));
        assert!(!format!("{read:?}").contains("s3cret"), "{read:?}");
    }

    let wrapper = mac.dir.path().join("start.sh");
    let agent = format!(
        "<key>ProgramArguments</key><array><string>{}</string></array>",
        wrapper.display()
    );
    for (script, old) in [
        ("#!/bin/sh\nexec conductor-web\n", true),
        ("#!/bin/sh\nexec conductor server run\n", false),
    ] {
        std::fs::write(&wrapper, script).unwrap();
        mac.by_hand(&agent);
        let read = plist::parse(&std::fs::read(mac.plist()).unwrap(), Job::Server);
        assert_eq!(read.runs_conductor_web, old, "{script}");
        assert!(!read.by_conductor);
    }
    assert!(plist::parse(b"not a plist", Job::Server).problem.is_some());
}

// --- install -------------------------------------------------------------------------------------

#[test]
fn install_writes_the_agent_and_starts_it() {
    let mac = Mac::new();
    // launchd lets go of a job slowly, so the first tries to load it may fail.
    mac.set("busy", "2");
    let started = mac.install();
    assert_eq!(started.pid, FIRST_PID);
    assert_eq!(started.address, mac.health.address);
    assert_eq!(started.notes, Vec::<String>::new());
    assert_eq!(
        mac.changes(),
        ["enable", "bootstrap", "bootstrap", "bootstrap"]
    );
    let installed = mac.service().manager.installed().unwrap().unwrap();
    assert!(installed.by_conductor);
    assert_eq!(installed.port, Some(mac.health.address.port()));
    // Nothing else is left beside it.
    assert_eq!(std::fs::read_dir(mac.agents()).unwrap().count(), 1);
}

#[test]
fn installing_again_replaces_the_agent_and_says_when_the_address_changes() {
    let mac = Mac::new();
    mac.install();
    mac.changes();
    let plan = mac.plan(&[]).unwrap();
    assert_eq!(plan.changes.len(), 1, "{:?}", plan.changes);
    assert!(
        plan.changes[0].contains("the address changes"),
        "{:?}",
        plan.changes
    );
    let same = mac.service().plan_install(mac.spec(), &[]).unwrap();
    assert_eq!(same.changes, Vec::<String>::new());

    let started = mac.service().install(same).unwrap();
    assert_eq!(started.pid, FIRST_PID + 1);
    assert_eq!(started.notes, Vec::<String>::new());
    assert_eq!(mac.changes(), ["bootout", "enable", "bootstrap"]);
    assert_eq!(std::fs::read_dir(mac.agents()).unwrap().count(), 1);
}

#[test]
fn install_replaces_an_agent_set_up_by_hand_whatever_it_runs() {
    let other = "<key>Program</key><string>/usr/bin/true</string>";
    for (body, program) in [
        (conductor_web(""), "conductor-web"),
        (other.to_string(), "/usr/bin/true"),
    ] {
        let mac = Mac::new();
        mac.by_hand(&body);
        std::fs::set_permissions(mac.plist(), std::fs::Permissions::from_mode(0o640)).unwrap();
        let before = std::fs::read(mac.plist()).unwrap();
        // One backup is there already.
        let bak = mac.agents().join(format!("{LABEL}.plist.bak"));
        std::fs::write(&bak, "first").unwrap();

        let plan = mac.plan(&[]).unwrap();
        assert!(plan.changes[0].contains(program), "{:?}", plan.changes);
        let started = mac.service().install(plan).unwrap();
        let kept = mac.agents().join(format!("{LABEL}.plist.bak.1"));
        assert_eq!(std::fs::read(&kept).unwrap(), before);
        assert_eq!(mode(&kept), 0o640);
        assert_eq!(std::fs::read(&bak).unwrap(), b"first");
        assert_eq!(started.notes.len(), 1, "{:?}", started.notes);
        assert!(
            started.notes[0].contains(".plist.bak.1"),
            "{:?}",
            started.notes
        );
        let installed = mac.service().manager.installed().unwrap().unwrap();
        assert!(installed.by_conductor);
        assert_eq!(mac.changes(), ["bootout", "enable", "bootstrap"]);
    }
}

#[test]
fn install_names_the_variables_it_leaves_out_and_how_to_set_one_again() {
    let mac = Mac::new();
    let vars = [
        ("TAILSCALE_BE_CLI", "value-one"),
        ("LANG", "value-two"),
        ("NO_COLOR", "value-three"),
    ];
    mac.by_hand(&agent_with(&vars));
    let (spec, warnings) = mac.spec_from(&[], None);
    let plan = mac.plan_for(spec, &[]).unwrap();
    let mut said = format!("{plan:?}\n{}\n", plan.changes.join("\n"));
    said.push_str(&warnings.join("\n"));
    let started = mac.service().install(plan).unwrap();
    assert_eq!(started.notes.len(), 1, "{:?}", started.notes);
    let note = &started.notes[0];
    let plist = mac.plist().display().to_string();
    for expected in [
        "TAILSCALE_BE_CLI, LANG, NO_COLOR".to_string(),
        format!("kept as {plist}.bak\n"),
        format!("EnvironmentVariables in {plist}, "),
        format!("launchctl bootout gui/501/{LABEL}\n"),
        format!("launchctl bootstrap gui/501 '{plist}'\n"),
        "`conductor server restart` doesn't reload".to_string(),
    ] {
        assert!(note.contains(&expected), "no {expected:?} in {note}");
    }
    let backup = std::fs::read_to_string(format!("{plist}.bak")).unwrap();
    said.push_str(note);
    said.push_str(&std::fs::read_to_string(mac.plist()).unwrap());
    for (_, value) in vars {
        assert!(backup.contains(value), "{backup}");
        assert!(!said.contains(value), "{value} in {said}");
    }
}

#[test]
fn the_variables_an_installation_handles_arent_named_as_left_out() {
    let mac = Mac::new();
    mac.by_hand(&agent_with(&[
        ("PATH", "/usr/bin"),
        ("CONDUCTOR_HOME", "/data"),
        ("CONDUCTOR_SERVER_TOKEN", "s3cret"),
        ("CONDUCTOR_WEB_TOKEN", "s3cret"),
    ]));
    let notes = mac.install().notes.join("\n");
    assert!(notes.contains("kept the replaced agent as"), "{notes}");
    assert!(!notes.contains("doesn't have these variables"), "{notes}");
}

#[test]
fn a_session_folder_is_stored_for_neither_a_new_nor_a_replaced_agent() {
    let tools = ["gh", "git", "claude", "tmux"];
    // A new agent finds the tools in ~/.local/bin.
    let mac = Mac::new();
    let session = mac.bin("session", &tools);
    let local = mac.bin("home/.local/bin", &tools);
    let cargo = mac.home().join(".cargo/bin").display().to_string();
    let callers = format!("{session}:{local}");
    let vars = [("PATH", callers.as_str())];
    let new = mac.stored_path(mac.spec_from(&vars, None).0);
    assert_eq!(new, [mac.program_dir(), local, cargo].join(":"));

    // A replaced one keeps its own PATH, with what is odd in it.
    let own = mac.bin("own", &tools);
    let old = format!("/gone:{own}:/gone:relative");
    mac.by_hand(&agent_with(&[("PATH", &old)]));
    let expected = format!("{old}:{}", mac.program_dir());
    // The second time the folder of conductor is there.
    for _ in 0..2 {
        let kept = mac.stored_path(mac.spec_from(&vars, None).0);
        assert_eq!(kept, expected);
    }
}

#[test]
fn a_tool_found_only_through_the_caller_has_its_folder_stored() {
    let mac = Mac::new();
    let git = mac.bin("with-git", &["git"]);
    let gh = mac.bin("with-gh", &["gh"]);
    let callers = format!("{git}:{gh}");
    let vars = [("PATH", callers.as_str())];
    let (spec, warnings) = mac.spec_from(&vars, None);
    let warnings = warnings.join("\n");
    assert!(!warnings.contains("`git`"), "{warnings}");
    assert!(!warnings.contains("`gh`"), "{warnings}");
    let new = mac.stored_path(spec);
    // `gh` comes first in the list of tools.
    assert!(new.ends_with(&format!(":{gh}:{git}")), "{new}");

    mac.by_hand(&agent_with(&[("PATH", "/gone")]));
    let kept = mac.stored_path(mac.spec_from(&vars, None).0);
    assert_eq!(kept, format!("/gone:{}:{gh}:{git}", mac.program_dir()));
}

#[test]
fn a_given_path_is_stored_as_it_is() {
    let mac = Mac::new();
    let some = mac.bin("some", &["gh", "claude", "tmux"]);
    let session = mac.bin("session", &["git"]);
    let given = format!("{some}/::relative:{some}:/gone");
    let vars = [("PATH", session.as_str())];
    let check = || {
        let (spec, warnings) = mac.spec_from(&vars, Some(&given));
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].contains("`--path` has no `git`"),
            "{warnings:?}"
        );
        assert_eq!(mac.stored_path(spec), given);
    };
    check();
    mac.by_hand(&agent_with(&[("PATH", "/usr/bin:/bin")]));
    check();
}

#[test]
fn install_refuses_while_another_server_runs_and_changes_nothing() {
    let mac = Mac::new();
    mac.by_hand(&conductor_web(""));
    let before = std::fs::read(mac.plist()).unwrap();
    for kind in [ProcessKind::Server, ProcessKind::Web] {
        let err = mac.plan(&[record(kind, 1234567, None)]).unwrap_err();
        let err = err.to_string();
        assert!(
            err.contains("pid 1234567 (started in /work/checkout)"),
            "{err}"
        );
    }
    mac.set("list", "PID\tStatus\tLabel\n1234567\t0\tcom.example.api\n");
    let err = mac
        .plan(&[record(ProcessKind::Server, 1234567, None)])
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("pid 1234567 (launchd job com.example.api)"),
        "{err}"
    );
    assert_eq!(mac.changes(), Vec::<String>::new());
    assert_eq!(std::fs::read(mac.plist()).unwrap(), before);
}

#[test]
fn the_agents_own_server_and_other_processes_dont_count_as_another() {
    let mac = Mac::new();
    mac.by_hand(&conductor_web(""));
    for own in [
        record(ProcessKind::Web, NO_PID, None),
        // Started by a wrapper script, which is the agent's process.
        record(ProcessKind::Web, 1234567, Some(NO_PID)),
        record(ProcessKind::Mcp, 1234567, None),
    ] {
        mac.plan(&[own]).unwrap();
    }
}

#[test]
fn install_refuses_an_address_another_program_has() {
    let mac = Mac::new();
    // The listener has it, and no agent runs.
    let err = mac.service().plan_install(mac.spec(), &[]).unwrap_err();
    assert!(err.to_string().contains("already listens on"), "{err}");
    // Nor may the agent move to it from another address.
    mac.by_hand(&conductor_web(""));
    let err = mac.service().plan_install(mac.spec(), &[]).unwrap_err();
    assert!(err.to_string().contains("already listens on"), "{err}");
    assert_eq!(mac.changes(), Vec::<String>::new());
}

#[test]
fn an_agent_loaded_from_another_file_is_left_alone() {
    let mac = Mac::new();
    let real = mac.dir.path().join("real-home/agent.plist");
    mac.set("loaded", real.to_str().unwrap());
    let service = mac.service();
    for err in [
        mac.plan(&[]).unwrap_err(),
        service.uninstall().unwrap_err(),
        service.restart(&[]).unwrap_err(),
    ] {
        assert!(err.to_string().contains(real.to_str().unwrap()), "{err}");
    }
    assert_eq!(mac.changes(), Vec::<String>::new());
    let status = service.status(&[], &[]).unwrap();
    assert!(!status.installed && !status.loaded && !status.running);
    assert_eq!(status.loaded_from, Some(real));
}

#[test]
fn a_token_that_only_the_old_agent_has_moves_to_the_token_file() {
    let mac = Mac::new();
    mac.by_hand(&conductor_web("paired"));
    let plan = mac.plan(&[]).unwrap();
    assert!(plan.has_token);
    assert!(!format!("{plan:?}").contains("paired"), "{plan:?}");
    let file = mac.conductor_dir().join("server-token");
    assert!(!file.exists(), "planning wrote the token");

    let started = mac.service().install(plan).unwrap();
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "paired\n");
    assert_eq!(mode(&file), 0o600);
    let notes = started.notes.join("\n");
    assert!(notes.contains("server-token"), "{notes}");
    assert!(!notes.contains("paired"), "{notes}");
    let plist = std::fs::read_to_string(mac.plist()).unwrap();
    assert!(!plist.contains("paired"), "{plist}");
}

#[test]
fn an_existing_token_file_wins_over_the_old_agents_token() {
    let mac = Mac::new();
    let file = server_token::store_new(&mac.conductor_dir(), "in-file").unwrap();
    mac.by_hand(&conductor_web("in-agent"));
    let plan = mac.plan(&[]).unwrap();
    let changes = plan.changes.join("\n");
    assert!(changes.contains("another server token"), "{changes}");
    assert!(!changes.contains("in-agent"), "{changes}");
    mac.service().install(plan).unwrap();
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "in-file\n");

    // The same token in both is nothing to talk about.
    let mac = Mac::new();
    server_token::store_new(&mac.conductor_dir(), "same").unwrap();
    mac.by_hand(&conductor_web("same"));
    let changes = mac.plan(&[]).unwrap().changes.join("\n");
    assert!(!changes.contains("token"), "{changes}");
}

#[test]
fn without_a_login_session_install_says_to_log_in() {
    let mac = Mac::new();
    mac.set("no-session", "");
    let plan = mac.plan(&[]).unwrap();
    let err = mac.service().install(plan).unwrap_err().to_string();
    assert!(err.contains("log in on the Mac"), "{err}");
    // Trying again can't help.
    assert_eq!(mac.changes(), ["enable", "bootstrap"]);
}

#[test]
fn an_install_whose_server_never_answers_says_the_agent_stays() {
    let mac = Mac::new();
    mac.health.healthy.store(false, Ordering::SeqCst);
    mac.set("says", "error: config.toml:2: bad\n");
    let plan = mac.plan(&[]).unwrap();
    let err = mac.impatient().install(plan).unwrap_err().to_string();
    assert!(err.contains("config.toml:2: bad"), "{err}");
    assert!(err.contains("The agent stays installed"), "{err}");
    assert!(mac.plist().exists());
}

#[test]
fn a_failed_start_still_names_the_variables_left_out() {
    let mac = Mac::new();
    mac.health.healthy.store(false, Ordering::SeqCst);
    mac.by_hand(&agent_with(&[("HTTPS_PROXY", "s3cret")]));
    let plan = mac.plan(&[]).unwrap();
    let err = mac.impatient().install(plan).unwrap_err().to_string();
    assert!(err.contains("HTTPS_PROXY"), "{err}");
    assert!(err.contains(".plist.bak"), "{err}");
    assert!(err.contains("launchctl bootstrap gui/501"), "{err}");
    assert!(!err.contains("s3cret"), "{err}");
}

// --- restart -------------------------------------------------------------------------------------

#[test]
fn restart_waits_for_the_new_process() {
    let mac = Mac::new();
    mac.install();
    mac.changes();
    let started = mac.service().restart(&[]).unwrap();
    assert_eq!(started.pid, FIRST_PID + 1);
    assert_eq!(started.address, mac.health.address);
    assert_eq!(mac.changes(), ["kickstart"]);
}

#[test]
fn restart_fails_with_the_end_of_the_log_when_the_server_never_answers() {
    let mac = Mac::new();
    mac.install();
    std::fs::write(mac.log(), "from the last start\n").unwrap();
    let lines: String = (1..=30).map(|n| format!("line {n}\n")).collect();
    mac.set("says", &lines);
    mac.health.healthy.store(false, Ordering::SeqCst);
    let err = mac.impatient().restart(&[]).unwrap_err().to_string();
    assert!(err.contains("didn't answer"), "{err}");
    assert!(err.contains(mac.log().to_str().unwrap()), "{err}");
    assert!(err.ends_with("line 28\nline 29\nline 30"), "{err}");
    assert!(err.contains("line 11\n"), "{err}");
    assert!(!err.contains("line 10\n"), "{err}");
    assert!(!err.contains("from the last start"), "{err}");
}

#[test]
fn an_answer_doesnt_count_while_the_process_keeps_changing() {
    let mac = Mac::new();
    mac.install();
    // Something else answers at the address, and the agent dies at every start.
    mac.set("flapping", "");
    let err = mac.impatient().restart(&[]).unwrap_err().to_string();
    assert!(err.contains("didn't answer"), "{err}");
}

#[test]
fn restart_needs_an_agent_that_runs_this_server() {
    let mac = Mac::new();
    let err = mac.service().restart(&[]).unwrap_err().to_string();
    assert!(err.contains("isn't installed"), "{err}");
    mac.by_hand(&conductor_web(""));
    let err = mac.service().restart(&[]).unwrap_err().to_string();
    assert!(err.contains("`conductor server install`"), "{err}");
    assert_eq!(mac.changes(), Vec::<String>::new());
}

#[test]
fn restart_refuses_while_another_server_runs() {
    let mac = Mac::new();
    mac.install();
    mac.changes();
    let other = record(ProcessKind::Server, 1234567, None);
    let err = mac.service().restart(&[other]).unwrap_err().to_string();
    assert!(err.contains("pid 1234567"), "{err}");
    assert_eq!(mac.changes(), Vec::<String>::new());
}

// --- status and uninstall ------------------------------------------------------------------------

#[test]
fn status_follows_the_agent_from_nothing_to_running_to_gone() {
    let mac = Mac::new();
    let service = mac.service();
    let status = service.status(&[], &[]).unwrap();
    assert!(!status.installed && !status.loaded && !status.running);
    assert_eq!((status.address, status.pid), (None, None));
    assert_eq!((status.plist, status.log), (mac.plist(), mac.log()));

    mac.install();
    let server = record(ProcessKind::Server, FIRST_PID, None);
    let stale = StaleInfo {
        record: server.clone(),
        exe_modified_at: None,
        disk_git_sha: Some("def5678".into()),
        reason: "binary on disk is build def5678".into(),
        is_self: false,
    };
    let current = service.status(std::slice::from_ref(&server), &[]).unwrap();
    assert!(current.installed && current.loaded && current.running && !current.stale);
    assert_eq!(current.pid, Some(FIRST_PID));
    assert_eq!(current.address, Some(mac.health.address.to_string()));
    assert_eq!(current.build.unwrap().git_sha, "abc1234");
    let old = service.status(&[server], &[stale]).unwrap();
    assert!(old.stale);
    assert_eq!(old.stale_reason.unwrap(), "binary on disk is build def5678");

    mac.set("stopped", "");
    let stopped = service.status(&[], &[]).unwrap();
    assert!(stopped.loaded && !stopped.running && stopped.build.is_none());

    std::fs::remove_file(mac.dir.path().join("loaded")).unwrap();
    let unloaded = service.status(&[], &[]).unwrap();
    assert!(unloaded.installed && !unloaded.loaded);
}

#[test]
fn status_reads_the_address_of_an_old_agent_from_its_environment() {
    let mac = Mac::new();
    mac.by_hand(&conductor_web("s3cret"));
    let web = record(ProcessKind::Web, NO_PID, None);
    let status = mac.service().status(&[web], &[]).unwrap();
    assert!(status.runs_conductor_web && status.running);
    let json = serde_json::to_value(&status).unwrap();
    assert_eq!(json["host"], serde_json::Value::Null);
    assert_eq!(json["port"], 4000);
    assert_eq!(json["address"], "127.0.0.1:4000");
    assert_eq!(json["build"]["version"], "0.43.0");
    assert!(json.get("loaded_from").is_none(), "{json}");
    assert!(!json.to_string().contains("s3cret"), "{json}");
}

#[test]
fn uninstall_removes_the_agent_and_keeps_the_log_and_token() {
    let mac = Mac::new();
    let service = mac.service();
    assert!(!service.uninstall().unwrap());
    assert_eq!(mac.changes(), Vec::<String>::new());

    let token = server_token::store_new(&mac.conductor_dir(), "t").unwrap();
    mac.install();
    std::fs::write(mac.log(), "kept\n").unwrap();
    mac.changes();
    assert!(service.uninstall().unwrap());
    assert_eq!(mac.changes(), ["bootout"]);
    assert!(!mac.plist().exists());
    assert!(token.exists() && mac.log().exists());

    // Loaded, with its file gone.
    mac.install();
    std::fs::remove_file(mac.plist()).unwrap();
    assert!(service.uninstall().unwrap());
    assert!(!service.status(&[], &[]).unwrap().loaded);
    // Not loaded, with its file there.
    mac.install();
    std::fs::remove_file(mac.dir.path().join("loaded")).unwrap();
    assert!(service.uninstall().unwrap());
    assert!(!mac.plist().exists());
}

// --- The queue runner's agent (#4597) -----------------------------------------------------------

impl Mac {
    /// The queue runner's service on the fake launchd, which waits 300 ms for a runner to exit
    /// and 50 ms for one to claim the queue.
    fn runner_service(&self) -> QueueRunnerService {
        let [stop, claim, poll] = [300, 50, 5].map(Duration::from_millis);
        let service = QueueRunnerService::new(
            Box::new(self.launchd()),
            &self.conductor_dir(),
            &self.home(),
        );
        service.with_waits(stop, claim, poll)
    }

    /// The spec of `conductor queue service install`, called without variables.
    fn runner_spec(&self) -> ServiceSpec {
        caller(&self.home(), &[]).runner_spec(None).unwrap().0
    }
}

/// The runner with pid `pid` holds the claim of `conn` from now on, for an hour.
fn runner_holds_the_queue(conn: &rusqlite::Connection, pid: u32) {
    let hour = chrono::Duration::hours(1);
    crate::queue::seed_runner_at(conn, pid, "0.55.0 1a2b3c4d", hour, chrono::Utc::now());
}

#[test]
fn the_runners_plist_starts_at_login_restarts_after_an_error_and_holds_path_and_home() {
    let home = tempfile::tempdir().unwrap();
    let bin = home.path().join("bin");
    std::fs::create_dir(&bin).unwrap();
    let vars = [
        ("PATH", bin.to_str().unwrap()),
        ("CONDUCTOR_HOME", "/data/conductor"),
        ("CONDUCTOR_SERVER_TOKEN", "s3cret"),
        ("CONDUCTOR_DB_PATH", "/data/other.db"),
        ("ANTHROPIC_API_KEY", "s3cret"),
        ("GH_TOKEN", "s3cret"),
        ("LANG", "C"),
    ];
    let (spec, warnings) = caller(home.path(), &vars).runner_spec(None).unwrap();
    assert_eq!(spec.job, JobSpec::QueueRunner);
    // Of the variables, only the database is named: the runner stores no token, nor needs one.
    let unstored: Vec<&String> = warnings
        .iter()
        .filter(|w| w.contains("isn't stored"))
        .collect();
    assert_eq!(unstored.len(), 1, "{warnings:?}");
    assert!(
        unstored[0].starts_with("CONDUCTOR_DB_PATH is set here and isn't stored"),
        "{warnings:?}"
    );
    let gh = "can't find `gh`, which the queue runner needs: install it, then run `conductor \
              queue service install` again";
    assert!(warnings.iter().any(|w| w.starts_with(gh)), "{warnings:?}");
    let job = plist::build(&spec).unwrap();

    let string = |key: &str| job.get(key).unwrap().as_string().unwrap();
    assert_eq!(string("Label"), "com.devinrosen.conductor-queue");
    let program = home.path().join("checkout/target/debug/conductor");
    let args: Vec<&str> = job
        .get("ProgramArguments")
        .unwrap()
        .as_array()
        .unwrap()
        .iter()
        .map(|arg| arg.as_string().unwrap())
        .collect();
    let program = program.to_str().unwrap();
    assert_eq!(args, [program, "queue", "run", "--foreground"]);
    // At login, and again only after an exit with an error: `queue stop` exits with 0.
    assert_eq!(job.get("RunAtLoad").unwrap().as_boolean(), Some(true));
    let keep_alive = job.get("KeepAlive").unwrap().as_dictionary().unwrap();
    assert_eq!(keep_alive.len(), 1, "{keep_alive:?}");
    let on_success = keep_alive.get("SuccessfulExit").unwrap().as_boolean();
    assert_eq!(on_success, Some(false));
    // launchd leaves the runs it started alone when it stops the runner.
    let abandon = job.get("AbandonProcessGroup").unwrap().as_boolean();
    assert_eq!(abandon, Some(true));

    let env: Vec<(&str, &str)> = job
        .get("EnvironmentVariables")
        .unwrap()
        .as_dictionary()
        .unwrap()
        .iter()
        .map(|(name, value)| (name.as_str(), value.as_string().unwrap()))
        .collect();
    let path = ["checkout/target/debug", ".local/bin", ".cargo/bin"]
        .map(|dir| home.path().join(dir).display().to_string())
        .join(":");
    assert_eq!(
        env,
        [
            ("PATH", path.as_str()),
            ("CONDUCTOR_HOME", "/data/conductor")
        ]
    );
    assert_eq!(string("WorkingDirectory"), home.path().to_str().unwrap());
    let log = log::runner_path(&home.path().join(".conductor"));
    for key in ["StandardOutPath", "StandardErrorPath"] {
        assert_eq!(string(key), log.to_str().unwrap());
    }
    assert_eq!(job.len(), 9, "{job:?}");
    let xml = plist::to_xml(&spec).unwrap();
    let text = String::from_utf8(xml.clone()).unwrap();
    assert!(!text.contains("s3cret"), "{text}");
    assert!(!text.contains("other.db"), "{text}");

    // It reads back as the runner's, as conductor wrote it, and isn't a server's.
    let read = plist::parse(&xml, Job::QueueRunner);
    assert!(read.by_conductor && !read.runs_conductor_web, "{read:?}");
    assert_eq!(read.program.as_deref(), Some(program));
    assert_eq!(read.conductor_home, Some("/data/conductor".into()));
    assert_eq!(read.log, Some(log));
    assert!(read.left_out.is_empty(), "{read:?}");
    assert!(!plist::parse(&xml, Job::Server).by_conductor);

    // Without CONDUCTOR_HOME, only the PATH.
    let (spec, _) = caller(home.path(), &[]).runner_spec(None).unwrap();
    let job = plist::build(&spec).unwrap();
    let env = job.get("EnvironmentVariables").unwrap();
    let names: Vec<&String> = env.as_dictionary().unwrap().keys().collect();
    assert_eq!(names, ["PATH"]);
}

#[test]
fn an_edited_runner_plist_isnt_conductors() {
    let home = tempfile::tempdir().unwrap();
    let (spec, _) = caller(home.path(), &[]).runner_spec(None).unwrap();
    let mut job = plist::build(&spec).unwrap();
    job.insert("KeepAlive".into(), true.into());
    let env = job.get_mut("EnvironmentVariables").unwrap();
    env.as_dictionary_mut()
        .unwrap()
        .insert("GH_TOKEN".into(), "s3cret".into());
    let mut xml = Vec::new();
    ::plist::Value::Dictionary(job)
        .to_writer_xml(&mut xml)
        .unwrap();
    let read = plist::parse(&xml, Job::QueueRunner);
    assert!(!read.by_conductor, "{read:?}");
    assert_eq!(read.left_out, ["GH_TOKEN"]);
    assert_eq!(read.token, None);
}

#[test]
fn install_asks_a_running_runner_to_stop_and_waits_for_it_first() {
    let mac = Mac::for_job(Job::QueueRunner);
    let conn = crate::test_helpers::create_test_conn();
    let mut child = Command::new("sleep").arg("60").spawn().unwrap();
    let pid = child.id();
    runner_holds_the_queue(&conn, pid);

    // It exits a moment after it was asked to stop; the agent isn't there yet then.
    let plist = mac.plist();
    let exits = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(200));
        let installed_before = plist.exists();
        child.kill().unwrap();
        child.wait().unwrap();
        installed_before
    });
    let [stop, claim, poll] = [20_000, 50, 5].map(Duration::from_millis);
    let service = mac.runner_service().with_waits(stop, claim, poll);
    let installed = service.install(&conn, &mac.runner_spec()).unwrap();
    let installed_first = exits.join().unwrap();
    assert!(!installed_first, "installed before the runner exited");

    assert_eq!(installed.stopped, Some(pid));
    let alive = |_: u32| true;
    let asked = runner::runner_status_with(&conn, chrono::Utc::now(), &alive).unwrap();
    assert!(asked.stop_requested_at.is_some(), "{asked:?}");
    assert!(mac.plist().exists());
    assert_eq!(mac.changes(), ["enable", "bootstrap"]);
    // The fake agent claims nothing, so a note says where to look.
    assert_eq!(installed.pid, None);
    assert!(
        installed.notes[0].contains("hasn't claimed the queue yet"),
        "{:?}",
        installed.notes
    );
}

#[test]
fn install_fails_with_the_pid_of_a_runner_that_doesnt_exit_and_installs_nothing() {
    let mac = Mac::for_job(Job::QueueRunner);
    let conn = crate::test_helpers::create_test_conn();
    // This test's own process, which doesn't exit.
    let pid = std::process::id();
    runner_holds_the_queue(&conn, pid);

    let err = mac
        .runner_service()
        .install(&conn, &mac.runner_spec())
        .unwrap_err();
    assert!(matches!(err, ConductorError::Service(_)), "{err:?}");
    let err = err.to_string();
    assert!(
        err.contains(&format!("the queue runner (pid {pid}) didn't exit")),
        "{err}"
    );
    assert!(err.contains("nothing is installed"), "{err}");
    assert!(!mac.plist().exists());
    assert_eq!(mac.changes(), Vec::<String>::new());
    // The stop it asked for is withdrawn, so the queue isn't left without a runner.
    let status = runner::runner_status(&conn).unwrap();
    assert!(status.running);
    assert_eq!(status.stop_requested_at, None);
}

#[test]
fn the_runners_status_has_the_fields_of_each_state() {
    use serde_json::json;

    let mac = Mac::for_job(Job::QueueRunner);
    let service = mac.runner_service();
    let (plist, log) = (mac.plist(), log::runner_path(&mac.conductor_dir()));
    let status = |runners: &[ProcessRecord], stale: &[StaleInfo]| {
        serde_json::to_value(service.status(runners, stale).unwrap()).unwrap()
    };

    assert_eq!(
        status(&[], &[]),
        json!({
            "installed": false, "loaded": false, "running": false, "pid": null,
            "program": null, "build": null, "stale": false, "stale_reason": null,
            "plist": plist, "log": log,
        }),
        "not installed"
    );

    let conn = crate::test_helpers::create_test_conn();
    service.install(&conn, &mac.runner_spec()).unwrap();
    let program = mac.home().join("checkout/target/debug/conductor");
    mac.set("stopped", "");
    assert_eq!(
        status(&[], &[]),
        json!({
            "installed": true, "loaded": true, "running": false, "pid": null,
            "program": program, "build": null, "stale": false, "stale_reason": null,
            "plist": plist, "log": log,
        }),
        "installed and stopped"
    );

    std::fs::remove_file(mac.dir.path().join("stopped")).unwrap();
    let agents = record(ProcessKind::QueueRunner, FIRST_PID, None);
    let build = json!({ "version": "0.43.0", "git_sha": "abc1234" });
    assert_eq!(
        status(std::slice::from_ref(&agents), &[]),
        json!({
            "installed": true, "loaded": true, "running": true, "pid": FIRST_PID,
            "program": program, "build": build, "stale": false, "stale_reason": null,
            "plist": plist, "log": log,
        }),
        "running on the installed build"
    );

    let stale = StaleInfo {
        record: agents.clone(),
        exe_modified_at: None,
        disk_git_sha: None,
        reason: "the installed conductor is 0.56.0".into(),
        is_self: false,
    };
    assert_eq!(
        status(std::slice::from_ref(&agents), &[stale]),
        json!({
            "installed": true, "loaded": true, "running": true, "pid": FIRST_PID,
            "program": program, "build": build, "stale": true,
            "stale_reason": "the installed conductor is 0.56.0",
            "plist": plist, "log": log,
        }),
        "running on an older build"
    );
}

#[test]
fn a_runner_started_without_the_agent_isnt_the_agents() {
    let mac = Mac::for_job(Job::QueueRunner);
    let service = mac.runner_service();
    let detached = record(ProcessKind::QueueRunner, 4711, None);
    let server = record(ProcessKind::Server, 4712, None);

    let status = service
        .status(&[detached.clone(), server.clone()], &[])
        .unwrap();
    assert!(!status.running && status.pid.is_none(), "{status:?}");
    assert_eq!(status.other_runner, Some(4711));
    assert_eq!(status.build, None);
    let json = serde_json::to_value(&status).unwrap();
    assert!(json.get("other_runner").is_none(), "{json}");

    // Beside the agent's own, it is still another.
    let conn = crate::test_helpers::create_test_conn();
    service.install(&conn, &mac.runner_spec()).unwrap();
    let agents = record(ProcessKind::QueueRunner, FIRST_PID, None);
    let status = service.status(&[agents, detached, server], &[]).unwrap();
    assert_eq!(status.pid, Some(FIRST_PID));
    assert_eq!(status.other_runner, Some(4711));
    assert!(status.build.is_some());
}

#[test]
fn uninstall_stops_the_agents_runner_and_removes_the_agent() {
    let mac = Mac::for_job(Job::QueueRunner);
    let service = mac.runner_service();
    let conn = crate::test_helpers::create_test_conn();
    assert!(!service.uninstall(&conn).unwrap(), "nothing to remove");

    service.install(&conn, &mac.runner_spec()).unwrap();
    mac.changes();
    // A runner started without the agent is left alone.
    runner_holds_the_queue(&conn, std::process::id());
    assert!(service.uninstall(&conn).unwrap());
    assert!(!mac.plist().exists());
    assert_eq!(mac.changes(), ["bootout"]);
    let status = runner::runner_status(&conn).unwrap();
    assert!(status.running, "{status:?}");
    assert_eq!(status.stop_requested_at, None);
}

#[test]
fn start_leaves_a_running_agent_and_starts_a_stopped_one() {
    let mac = Mac::for_job(Job::QueueRunner);
    let service = mac.runner_service();
    let conn = crate::test_helpers::create_test_conn();
    service.install(&conn, &mac.runner_spec()).unwrap();
    mac.changes();
    assert_eq!(service.start().unwrap(), FIRST_PID);
    assert_eq!(mac.changes(), Vec::<String>::new());

    // It exited with 0 after `queue stop`, and launchd keeps it loaded.
    mac.set("stopped", "");
    assert_eq!(service.start().unwrap(), FIRST_PID + 1);
    assert_eq!(mac.changes(), ["kickstart"]);

    // Not loaded any more: it is loaded again.
    std::fs::remove_file(mac.dir.path().join("loaded")).unwrap();
    assert_eq!(service.start().unwrap(), FIRST_PID + 2);
    assert_eq!(mac.changes(), ["enable", "bootstrap"]);
}

#[test]
fn the_agent_serves_the_database_of_its_conductor_home() {
    let mac = Mac::for_job(Job::QueueRunner);
    let service = mac.runner_service();
    let default_db = mac.conductor_dir().join("conductor.db");
    std::fs::create_dir_all(mac.conductor_dir()).unwrap();
    assert!(
        !service.serves(&default_db).unwrap(),
        "nothing is installed"
    );

    let conn = crate::test_helpers::create_test_conn();
    service.install(&conn, &mac.runner_spec()).unwrap();
    assert!(service.serves(&default_db).unwrap());
    assert!(!service
        .serves(&mac.dir.path().join("scratch/conductor.db"))
        .unwrap());

    let scratch = mac.dir.path().join("scratch");
    std::fs::create_dir_all(&scratch).unwrap();
    let home = scratch.to_str().unwrap();
    let (spec, _) = caller(&mac.home(), &[("CONDUCTOR_HOME", home)])
        .runner_spec(None)
        .unwrap();
    service.install(&conn, &spec).unwrap();
    assert!(service.serves(&scratch.join("conductor.db")).unwrap());
    assert!(!service.serves(&default_db).unwrap());
}
