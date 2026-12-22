//! Starting the conductor-web binary: a web token on a non-loopback plain-HTTP bind is refused,
//! and so is a `[web] hosts` entry that can't be a host.

use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

conductor_core::isolate_test_home!();

/// Start conductor-web in `home` with `env`, which has to fail. Returns what it says.
fn refused_start(home: &Path, env: &[(&str, &str)]) -> String {
    // Under a nextest archive (CI's split Test jobs) the compile-time path is the build job's:
    // nextest's NEXTEST_BIN_EXE_conductor-web names the extracted copy (#4234).
    let exe = std::env::var_os("NEXTEST_BIN_EXE_conductor-web")
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_conductor-web").into());
    let mut child = Command::new(exe)
        .env_clear()
        .env("CONDUCTOR_HOME", home)
        .env("HOME", home)
        .env("CONDUCTOR_PORT", "0")
        .envs(env.iter().copied())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start conductor-web");

    // The process exits at once. Kill it if it doesn't, so a regression can't hang the suite.
    let deadline = Instant::now() + Duration::from_secs(30);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("conductor-web started instead of refusing {env:?}");
        }
        std::thread::sleep(Duration::from_millis(50));
    };

    let mut stderr = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();
    assert!(!status.success(), "exited successfully; stderr: {stderr}");
    stderr
}

#[test]
fn token_on_non_loopback_bind_is_refused_without_allow_plain_http() {
    let home = tempfile::tempdir().unwrap();
    let env = [("CONDUCTOR_HOST", "0.0.0.0"), ("CONDUCTOR_WEB_TOKEN", "x")];
    let stderr = refused_start(home.path(), &env);
    assert!(stderr.contains("--allow-plain-http"), "stderr: {stderr}");
    // The check runs before the database opens and before the bind: the refused start leaves no
    // database behind.
    assert!(!home.path().join("conductor.db").exists());
}

#[test]
fn a_web_host_that_can_never_match_is_refused() {
    let home = tempfile::tempdir().unwrap();
    let config = "[web]\nhosts = [\"https://mac.example.ts.net\"]\n";
    std::fs::write(home.path().join("config.toml"), config).unwrap();
    let stderr = refused_start(home.path(), &[]);
    assert!(stderr.contains("`[web] hosts`"), "stderr: {stderr}");
    assert!(
        stderr.contains("https://mac.example.ts.net"),
        "stderr: {stderr}"
    );
}
