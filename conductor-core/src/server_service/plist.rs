//! The launchd property list of the service: written from a [`ServiceSpec`], and read back from
//! whatever is on disk, which may have been written by hand.

use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};

use ::plist::{Dictionary, Value};

use super::{service_error, Installed, Job, JobSpec, Secret, ServiceSpec};
use crate::error::Result;
use crate::server_token;

/// The server's program until 0.42.
const OLD_PROGRAM: &str = "conductor-web";

/// The keys [`build`] writes for the server. A property list with any other key was changed or
/// written by hand.
const KEYS: [&str; 8] = [
    "Label",
    "ProgramArguments",
    "EnvironmentVariables",
    "WorkingDirectory",
    "RunAtLoad",
    "KeepAlive",
    "StandardOutPath",
    "StandardErrorPath",
];

/// The keys [`build`] writes for the queue runner.
const RUNNER_KEYS: [&str; 9] = [
    "Label",
    "ProgramArguments",
    "EnvironmentVariables",
    "WorkingDirectory",
    "RunAtLoad",
    "KeepAlive",
    "AbandonProcessGroup",
    "StandardOutPath",
    "StandardErrorPath",
];

/// The arguments after the program with which the queue runner's agent runs it.
const RUNNER_ARGS: [&str; 3] = ["queue", "run", "--foreground"];

/// The two variables an installation stores in the agent file.
const PATH_VAR: &str = "PATH";
const HOME_VAR: &str = "CONDUCTOR_HOME";

/// The variables of a replaced agent that an installation handles by itself: the first two are
/// stored, and a token moves to the token file.
const HANDLED_VARS: [&str; 4] = [
    PATH_VAR,
    HOME_VAR,
    server_token::ENV_VAR,
    server_token::OLD_ENV_VAR,
];

/// `path` as text, which a property list holds.
fn text(path: &Path) -> Result<Value> {
    path.to_str()
        .map(|s| Value::String(s.to_string()))
        .ok_or_else(|| {
            service_error(format!(
                "{} is not valid UTF-8, so launchd can't be given it",
                path.display()
            ))
        })
}

/// The property list of `spec`. Its environment is `PATH` and, when set, `CONDUCTOR_HOME`;
/// nothing else, since anyone who can read the file can read it.
///
/// The server's agent starts at login and again whenever it exits. The queue runner's starts at
/// login and again only after an exit with an error: `conductor queue stop` makes it exit with 0,
/// and it stays down. Its runs outlive it: launchd leaves the processes of its group alone when it
/// stops (`AbandonProcessGroup`), and each run has a session of its own besides.
pub(super) fn build(spec: &ServiceSpec) -> Result<Dictionary> {
    let mut args = vec![text(&spec.program)?];
    match &spec.job {
        JobSpec::Server {
            host,
            port,
            allow_plain_http,
        } => {
            args.extend(["server".into(), "run".into()]);
            if let Some(host) = host {
                args.extend(["--host".into(), host.to_string().into()]);
            }
            if let Some(port) = port {
                args.extend(["--port".into(), port.to_string().into()]);
            }
            if *allow_plain_http {
                args.push("--allow-plain-http".into());
            }
        }
        JobSpec::QueueRunner => args.extend(RUNNER_ARGS.map(Value::from)),
    }

    let mut env = Dictionary::new();
    env.insert(PATH_VAR.into(), spec.path.clone().into());
    if let Some(home) = &spec.conductor_home {
        env.insert(HOME_VAR.into(), text(home)?);
    }

    let mut job = Dictionary::new();
    job.insert("Label".into(), spec.job.kind().label().into());
    job.insert("ProgramArguments".into(), Value::Array(args));
    job.insert("EnvironmentVariables".into(), Value::Dictionary(env));
    job.insert("WorkingDirectory".into(), text(&spec.working_dir)?);
    job.insert("RunAtLoad".into(), true.into());
    match &spec.job {
        JobSpec::Server { .. } => {
            job.insert("KeepAlive".into(), true.into());
        }
        JobSpec::QueueRunner => {
            let mut keep_alive = Dictionary::new();
            keep_alive.insert("SuccessfulExit".into(), false.into());
            job.insert("KeepAlive".into(), Value::Dictionary(keep_alive));
            job.insert("AbandonProcessGroup".into(), true.into());
        }
    }
    job.insert("StandardOutPath".into(), text(&spec.log)?);
    job.insert("StandardErrorPath".into(), text(&spec.log)?);
    Ok(job)
}

/// [`build`] as an XML file.
pub(super) fn to_xml(spec: &ServiceSpec) -> Result<Vec<u8>> {
    let mut xml = Vec::new();
    Value::Dictionary(build(spec)?)
        .to_writer_xml(&mut xml)
        .map_err(|e| service_error(format!("can't write the property list: {e}")))?;
    xml.push(b'\n');
    Ok(xml)
}

/// What the property list in `bytes` (XML or binary) of the service of `kind` runs. One that
/// can't be read gives an [`Installed`] that says why, so that it can still be replaced or
/// removed.
pub(super) fn parse(bytes: &[u8], kind: Job) -> Installed {
    match Value::from_reader(Cursor::new(bytes)) {
        Ok(Value::Dictionary(job)) => read(&job, kind),
        Ok(_) => unreadable("it holds no dictionary".to_string()),
        Err(e) => unreadable(e.to_string()),
    }
}

fn unreadable(problem: String) -> Installed {
    Installed {
        problem: Some(problem),
        ..Installed::default()
    }
}

fn read(job: &Dictionary, kind: Job) -> Installed {
    let string = |key: &str| job.get(key).and_then(Value::as_string);
    let args: Vec<&str> = job
        .get("ProgramArguments")
        .and_then(Value::as_array)
        .map(|args| args.iter().filter_map(Value::as_string).collect())
        .unwrap_or_default();
    // launchd runs Program when it is set, with ProgramArguments as its argv.
    let program = string("Program").or_else(|| args.first().copied());
    let env = job
        .get("EnvironmentVariables")
        .and_then(Value::as_dictionary);
    let env_var = |name: &str| {
        env.and_then(|env| env.get(name))
            .and_then(Value::as_string)
            .map(str::trim)
            .filter(|value| !value.is_empty())
    };

    let is_server = kind == Job::Server;
    let (runs_command, keys): (bool, &[&str]) = match kind {
        // The server's flags come after the command.
        Job::Server => (args.get(1..3) == Some(&["server", "run"][..]), &KEYS),
        Job::QueueRunner => (args.get(1..) == Some(&RUNNER_ARGS[..]), &RUNNER_KEYS),
    };
    let runs_job = program.is_some_and(|p| file_name(p) == Some("conductor")) && runs_command;
    let runs_conductor_web = is_server
        && !runs_job
        && program
            .iter()
            .chain(&args)
            .any(|word| word.contains(OLD_PROGRAM) || script_names_old_program(word));
    let by_conductor = runs_job
        && job.keys().all(|key| keys.contains(&key.as_str()))
        && env.is_some_and(|env| env.keys().all(|key| key == PATH_VAR || key == HOME_VAR));
    // The program reads only its own variable.
    let token_vars = if runs_conductor_web {
        [server_token::OLD_ENV_VAR, server_token::ENV_VAR]
    } else {
        [server_token::ENV_VAR, server_token::OLD_ENV_VAR]
    };
    // Only the server's agent has a token to move, or an address.
    let handled: &[&str] = if is_server {
        &HANDLED_VARS
    } else {
        &[PATH_VAR, HOME_VAR]
    };

    Installed {
        program: program.map(str::to_string),
        host: flag(&args, "--host")
            .or_else(|| env_var("CONDUCTOR_HOST"))
            .filter(|_| is_server)
            .and_then(|host| host.parse().ok()),
        port: flag(&args, "--port")
            .or_else(|| env_var("CONDUCTOR_PORT"))
            .filter(|_| is_server)
            .and_then(|port| port.parse().ok()),
        allow_plain_http: is_server && args.contains(&"--allow-plain-http"),
        runs_conductor_web,
        by_conductor,
        conductor_home: env_var(HOME_VAR).map(PathBuf::from),
        path: env
            .and_then(|env| env.get(PATH_VAR))
            .and_then(Value::as_string)
            .filter(|path| !path.trim().is_empty())
            .map(str::to_string),
        left_out: env
            .into_iter()
            .flat_map(Dictionary::keys)
            .filter(|name| !handled.contains(&name.as_str()))
            .cloned()
            .collect(),
        log: string("StandardErrorPath")
            .or_else(|| string("StandardOutPath"))
            .map(PathBuf::from),
        token: token_vars
            .into_iter()
            .find_map(env_var)
            .filter(|_| is_server)
            .map(|token| Secret(token.to_string())),
        problem: None,
    }
}

fn file_name(program: &str) -> Option<&str> {
    Path::new(program).file_name()?.to_str()
}

/// The value of `--name value` or `--name=value` in `args`.
fn flag<'a>(args: &[&'a str], name: &str) -> Option<&'a str> {
    args.iter().enumerate().find_map(|(i, arg)| {
        if *arg == name {
            return args.get(i + 1).copied();
        }
        arg.strip_prefix(name)?.strip_prefix('=')
    })
}

/// Whether `word` is the path of a script that names the old program: a wrapper around it.
fn script_names_old_program(word: &str) -> bool {
    let path = Path::new(word);
    if !path.is_absolute() || !path.is_file() {
        return false;
    }
    let mut start = Vec::new();
    let read = std::fs::File::open(path).and_then(|f| f.take(65536).read_to_end(&mut start));
    read.is_ok()
        && start.starts_with(b"#!")
        && String::from_utf8_lossy(&start).contains(OLD_PROGRAM)
}
