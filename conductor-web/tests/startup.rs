//! Starting the conductor-web binary: a web token on a non-loopback plain-HTTP bind is refused.

use std::io::Read;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

conductor_core::isolate_test_home!();

#[test]
fn token_on_non_loopback_bind_is_refused_without_allow_plain_http() {
    let home = tempfile::tempdir().unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_conductor-web"))
        .env_clear()
        .env("CONDUCTOR_HOME", home.path())
        .env("HOME", home.path())
        .env("CONDUCTOR_HOST", "0.0.0.0")
        .env("CONDUCTOR_PORT", "0")
        .env("CONDUCTOR_WEB_TOKEN", "x")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start conductor-web");

    // The check runs before the database opens and before the bind, so the process exits at
    // once. Kill it if it doesn't, so a regression can't hang the suite.
    let deadline = Instant::now() + Duration::from_secs(30);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("conductor-web started instead of refusing the token on 0.0.0.0");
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
    assert!(stderr.contains("--allow-plain-http"), "stderr: {stderr}");
    // Nothing was opened: the refused start leaves no database behind.
    assert!(!home.path().join("conductor.db").exists());
}
