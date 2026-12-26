//! This machine's Tailscale names (#4272): the MagicDNS name and the tailnet IPs that
//! `tailscale status --json` reports for `Self`. The server adds them, once when it starts, to the
//! host names the server answers under, beside `[server] hosts`. `[server] tailscale_hosts = false`
//! turns that off.
//!
//! A missing, failing or hung `tailscale` adds nothing and writes one info line. One that prints
//! something else than a status adds nothing and writes a warning with the start of what it printed:
//! the names it gave before are then refused. The server starts in every case.

use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use conductor_core::config::ServerConfig;
use runkon_http::HttpConfig;
use serde::Deserialize;

/// How long `tailscale status --json` may take before it counts as failed.
const TIMEOUT: Duration = Duration::from_secs(5);

/// The CLI inside the macOS app, which doesn't put `tailscale` on `PATH`.
const MACOS_APP_CLI: &str = "/Applications/Tailscale.app/Contents/MacOS/Tailscale";

/// How many characters of an answer that isn't a status the log shows.
const SHOWN_CHARS: usize = 200;

#[derive(Deserialize)]
struct Status {
    #[serde(rename = "Self")]
    me: Option<Peer>,
}

#[derive(Deserialize)]
struct Peer {
    #[serde(rename = "DNSName", default)]
    dns_name: String,
    #[serde(rename = "TailscaleIPs", default)]
    ips: Vec<IpAddr>,
}

/// An address as a URL's host has it: IPv6 in brackets.
pub(crate) fn url_host(ip: IpAddr) -> String {
    match ip {
        IpAddr::V4(ip) => ip.to_string(),
        IpAddr::V6(ip) => format!("[{ip}]"),
    }
}

/// The names in the output of `tailscale status --json`: `Self.DNSName` without its trailing dot,
/// then each of `Self.TailscaleIPs`. `None` when the output isn't such a status.
fn parse_status(json: &[u8]) -> Option<Vec<String>> {
    let status: Status = serde_json::from_slice(json).ok()?;
    let Some(me) = status.me else {
        return Some(Vec::new());
    };
    let name = me.dns_name.strip_suffix('.').unwrap_or(&me.dns_name);
    let name = (!name.is_empty()).then(|| name.to_string());
    Some(
        name.into_iter()
            .chain(me.ips.into_iter().map(url_host))
            .collect(),
    )
}

/// What a `tailscale` that gave no status printed instead, for the log: the start of its stdout, or
/// of its stderr when stdout is blank, on one line.
fn printed_instead(stdout: &[u8], stderr: &[u8]) -> String {
    let text = [stdout, stderr]
        .into_iter()
        .map(|bytes| String::from_utf8_lossy(bytes).trim().to_string())
        .find(|text| !text.is_empty());
    match text {
        Some(text) => {
            let start: String = text.chars().take(SHOWN_CHARS).collect();
            format!("printed no status, but {start:?}")
        }
        None => "printed nothing".to_string(),
    }
}

/// This machine's Tailscale names, from `program status --json`. Empty, with one log line that says
/// why, when the program can't run, fails or takes too long (info), or prints something else (a
/// warning).
pub async fn tailscale_hosts(program: &Path) -> Vec<String> {
    let mut command = tokio::process::Command::new(program);
    command
        .args(["status", "--json"])
        // The binary of the macOS app is both the app and the CLI. Without a terminal's
        // environment, as under launchd, it acts as the app unless this is set.
        .env("TAILSCALE_BE_CLI", "1")
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    let shown = program.display();
    let output = match tokio::time::timeout(TIMEOUT, command.output()).await {
        Err(_) => {
            tracing::info!(
                "No Tailscale host names: `{shown} status --json` took longer than {}s",
                TIMEOUT.as_secs()
            );
            return Vec::new();
        }
        Ok(Err(e)) => {
            tracing::info!("No Tailscale host names: can't run `{shown}`: {e}");
            return Vec::new();
        }
        Ok(Ok(output)) => output,
    };
    if !output.status.success() {
        tracing::info!(
            "No Tailscale host names: `{shown} status --json` failed ({})",
            output.status
        );
        return Vec::new();
    }
    match parse_status(&output.stdout) {
        Some(names) => names,
        None => {
            tracing::warn!(
                "No Tailscale host names: `{shown} status --json` {}",
                printed_instead(&output.stdout, &output.stderr)
            );
            Vec::new()
        }
    }
}

/// The `tailscale` to run: the one on `PATH`, else, on macOS, the app's own CLI when it is
/// installed. Otherwise plain `tailscale`, which then fails to start.
pub fn tailscale_program() -> PathBuf {
    let on_path = std::env::var_os("PATH").and_then(|path| {
        std::env::split_paths(&path)
            .map(|dir| dir.join("tailscale"))
            .find(|candidate| candidate.is_file())
    });
    if let Some(program) = on_path {
        return program;
    }
    if cfg!(target_os = "macos") && Path::new(MACOS_APP_CLI).is_file() {
        return PathBuf::from(MACOS_APP_CLI);
    }
    PathBuf::from("tailscale")
}

/// The host names from `config`: `[server] hosts`, then, when `[server] tailscale_hosts` is on, this
/// machine's Tailscale names from `program` that aren't there yet. A Tailscale name that can't be
/// a host is left out with an info line, so it never stops the start.
pub async fn accepted_hosts(config: &ServerConfig, program: &Path) -> Vec<String> {
    let mut hosts = config.hosts.clone();
    if !config.tailscale_hosts {
        return hosts;
    }
    for name in tailscale_hosts(program).await {
        if hosts.iter().any(|host| host.eq_ignore_ascii_case(&name)) {
            continue;
        }
        if HttpConfig::default().with_hosts([name.clone()]).is_err() {
            tracing::info!("Tailscale host name {name:?} left out: it can't be a host");
            continue;
        }
        hosts.push(name);
    }
    hosts
}

#[cfg(test)]
mod tests {
    use super::*;

    const STATUS: &str = r#"{"Self": {"DNSName": "mac.example.ts.net.", "TailscaleIPs": ["100.64.0.1", "fd7a:115c:a1e0::1"]}}"#;
    const NAMES: [&str; 3] = ["mac.example.ts.net", "100.64.0.1", "[fd7a:115c:a1e0::1]"];

    #[test]
    fn a_status_gives_the_dns_name_and_the_ips() {
        assert_eq!(parse_status(STATUS.as_bytes()).unwrap(), NAMES);
    }

    #[test]
    fn a_status_without_self_or_a_name_gives_what_is_there() {
        assert_eq!(parse_status(b"{}").unwrap(), Vec::<String>::new());
        assert_eq!(
            parse_status(br#"{"Self": {"DNSName": ""}}"#).unwrap(),
            Vec::<String>::new()
        );
        assert_eq!(
            parse_status(br#"{"Self": {"DNSName": "", "TailscaleIPs": ["100.64.0.1"]}}"#).unwrap(),
            ["100.64.0.1"]
        );
    }

    #[test]
    fn other_output_is_no_status() {
        assert!(parse_status(b"not json").is_none());
        assert!(parse_status(br#"{"Self": {"TailscaleIPs": ["nope"]}}"#).is_none());
    }

    #[test]
    fn an_answer_that_is_no_status_is_shown_by_its_start() {
        let long = "é".repeat(SHOWN_CHARS + 1);
        assert_eq!(
            printed_instead(long.as_bytes(), b"unused"),
            format!("printed no status, but \"{}\"", "é".repeat(SHOWN_CHARS))
        );
        assert_eq!(
            printed_instead(b" \n", b"The GUI\nfailed\n"),
            r#"printed no status, but "The GUI\nfailed""#
        );
        assert_eq!(printed_instead(b"", b"\n"), "printed nothing");
    }

    #[cfg(unix)]
    mod stubs {
        use super::*;
        use std::os::unix::fs::PermissionsExt;

        /// A `tailscale` that runs `script` with `sh`.
        fn stub(dir: &Path, script: &str) -> PathBuf {
            let path = dir.join("tailscale");
            std::fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            path
        }

        fn server(hosts: &[&str], tailscale_hosts: bool) -> ServerConfig {
            ServerConfig {
                hosts: hosts.iter().map(|host| host.to_string()).collect(),
                tailscale_hosts,
                ..ServerConfig::default()
            }
        }

        #[tokio::test]
        async fn the_names_come_from_tailscale_status() {
            let dir = tempfile::tempdir().unwrap();
            let program = stub(dir.path(), &format!("cat <<'EOF'\n{STATUS}\nEOF"));
            assert_eq!(tailscale_hosts(&program).await, NAMES);
        }

        /// The macOS app's binary: the CLI only when it is told so.
        #[tokio::test]
        async fn tailscale_is_told_to_act_as_the_cli() {
            let dir = tempfile::tempdir().unwrap();
            let script = format!(
                "if [ \"$TAILSCALE_BE_CLI\" != 1 ]; then\n\
                 echo 'The Tailscale GUI failed to start'; exit 0\nfi\ncat <<'EOF'\n{STATUS}\nEOF"
            );
            let program = stub(dir.path(), &script);
            assert_eq!(tailscale_hosts(&program).await, NAMES);
            assert_eq!(accepted_hosts(&server(&[], true), &program).await, NAMES);
        }

        #[tokio::test]
        async fn a_missing_failing_or_confused_tailscale_adds_nothing() {
            let dir = tempfile::tempdir().unwrap();
            let missing = dir.path().join("no-such-tailscale");
            assert!(tailscale_hosts(&missing).await.is_empty());

            let failing = stub(dir.path(), "exit 1");
            assert!(tailscale_hosts(&failing).await.is_empty());

            let confused = stub(dir.path(), "echo 'not json'");
            assert!(tailscale_hosts(&confused).await.is_empty());

            let config = server(&["proxy.example.com"], true);
            assert_eq!(
                accepted_hosts(&config, &missing).await,
                ["proxy.example.com"]
            );
        }

        #[tokio::test]
        async fn the_names_follow_web_hosts_once() {
            let dir = tempfile::tempdir().unwrap();
            let program = stub(dir.path(), &format!("cat <<'EOF'\n{STATUS}\nEOF"));
            let config = server(&["proxy.example.com", "MAC.example.ts.net"], true);
            assert_eq!(
                accepted_hosts(&config, &program).await,
                [
                    "proxy.example.com",
                    "MAC.example.ts.net",
                    "100.64.0.1",
                    "[fd7a:115c:a1e0::1]"
                ]
            );
        }

        #[tokio::test]
        async fn turned_off_tailscale_is_not_asked() {
            let dir = tempfile::tempdir().unwrap();
            let marker = dir.path().join("ran");
            let script = format!("touch '{}'\ncat <<'EOF'\n{STATUS}\nEOF", marker.display());
            let program = stub(dir.path(), &script);
            let config = server(&["proxy.example.com"], false);
            assert_eq!(
                accepted_hosts(&config, &program).await,
                ["proxy.example.com"]
            );
            assert!(!marker.exists(), "tailscale ran");
        }
    }
}
