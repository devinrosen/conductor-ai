//! The rule, and the git settings it gives an agent, run with real git in scratch repos.

use std::collections::HashMap;
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::Output;

use super::*;
use crate::pipeline::base::base_cache_root;
use crate::pipeline::pin::pin_path;
use crate::pipeline::resolve::install_fixture_base;

fn write(root: &Path, rel: &str, text: &str) {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn repo_with(pipeline_toml: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join(".conductor")).unwrap();
    std::fs::write(pin_path(dir.path()), pipeline_toml).unwrap();
    dir
}

/// Nothing inherited.
fn none(_: &str) -> Option<String> {
    None
}

/// `env` as the inherited environment.
fn from(env: &[(String, String)]) -> impl Fn(&str) -> Option<String> {
    let env: HashMap<String, String> = env.iter().cloned().collect();
    move |name| env.get(name).cloned()
}

/// The git settings `env` gives, as `key=value`.
fn settings(env: &[(String, String)]) -> Vec<String> {
    inherited_settings(&from(env))
        .into_iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect()
}

const OURS: [&str; 3] = [
    "url.agent-push-refused::.pushInsteadOf=https://",
    "url.agent-push-refused::.pushInsteadOf=ssh://",
    "url.agent-push-refused::.pushInsteadOf=git@",
];

// --- the setting ---

#[test]
fn only_the_agents_in_can_push_may_push() {
    let repo = repo_with("[agents]\ncan_push = [\"sync-docs\"]\n");
    let push = |agent| resolve_agent_push(agent, Some(repo.path())).unwrap();
    assert_eq!(push(Some("sync-docs")), AgentPush::Allowed);
    assert_eq!(
        push(Some(".conductor/agents/sync-docs.md")),
        AgentPush::Allowed
    );
    assert_eq!(push(Some("implement")), AgentPush::Refused);
    assert_eq!(push(Some("")), AgentPush::Refused);
    assert_eq!(push(None), AgentPush::Refused);
}

#[test]
fn without_the_key_or_a_file_no_agent_may_push() {
    for text in ["base = \"0.27.5\"\n", "[agents]\nisolate = false\n"] {
        let repo = repo_with(text);
        let got = resolve_agent_push(Some("sync-docs"), Some(repo.path())).unwrap();
        assert_eq!(got, AgentPush::Refused, "{text}");
    }
    let empty = tempfile::tempdir().unwrap();
    let got = resolve_agent_push(Some("sync-docs"), Some(empty.path())).unwrap();
    assert_eq!(got, AgentPush::Refused);
    // No registered checkout: nothing to read, so nothing is allowed.
    assert_eq!(
        resolve_agent_push(Some("sync-docs"), None).unwrap(),
        AgentPush::Refused
    );
}

#[test]
fn an_invalid_file_refuses_with_a_warning_and_a_valid_one_has_none() {
    let bad = repo_with("[agents]\ncan_push = \"sync-docs\"\n");
    let (push, warning) = resolve_agent_push_or_refuse(Some("sync-docs"), Some(bad.path()));
    assert_eq!(push, AgentPush::Refused);
    let warning = warning.expect("a warning");
    assert!(warning.contains("pipeline.toml"), "{warning}");
    assert!(warning.contains("refusing the agent's pushes"), "{warning}");

    let good = repo_with("[agents]\ncan_push = [\"sync-docs\"]\n");
    let got = resolve_agent_push_or_refuse(Some("sync-docs"), Some(good.path()));
    assert_eq!(got, (AgentPush::Allowed, None));
    let got = resolve_agent_push_or_refuse(Some("implement"), None);
    assert_eq!(got, (AgentPush::Refused, None));
}

#[test]
fn push_warnings_name_the_open_remotes_of_a_refused_agent_only() {
    let s = Scratch::new();
    s.ok(&["remote", "add", "token", "https://example.com/o/r.git"]);
    s.ok(&[
        "remote",
        "set-url",
        "--push",
        "token",
        "https://user:secret@example.com/o/r.git",
    ]);
    let warnings = push_warnings(AgentPush::Refused, &s.repo);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].contains("remote 'token'"), "{warnings:?}");
    assert!(!warnings[0].contains("secret"), "{warnings:?}");
    assert!(push_warnings(AgentPush::Allowed, &s.repo).is_empty());
}

#[test]
fn an_invalid_file_is_an_error_and_the_default_refuses() {
    let repo = repo_with("[agents]\ncan_push = \"sync-docs\"\n");
    let msg = resolve_agent_push(Some("sync-docs"), Some(repo.path()))
        .unwrap_err()
        .to_string();
    assert!(msg.contains("pipeline.toml"), "{msg}");
    assert_eq!(AgentPush::default(), AgentPush::Refused);
}

#[test]
fn an_allowed_agent_gets_neither_the_git_settings_nor_the_reduced_token() {
    let repo = repo_with("[agents]\ncan_push = [\"sync-docs\"]\n");
    let allowed = resolve_agent_push(Some("sync-docs"), Some(repo.path())).unwrap();
    assert!(push_env(allowed, none).is_empty());
    assert_eq!(allowed.token_access(), TokenAccess::Full);

    let refused = resolve_agent_push(Some("implement"), Some(repo.path())).unwrap();
    assert_eq!(settings(&push_env(refused, none)), OURS);
    assert_eq!(refused.token_access(), TokenAccess::ReadContents);
}

// --- the environment ---

#[test]
fn inherited_git_settings_are_kept_and_ours_are_not_doubled() {
    let person = [
        ("GIT_CONFIG_COUNT".to_string(), "1".to_string()),
        ("GIT_CONFIG_KEY_0".to_string(), "user.name".to_string()),
        ("GIT_CONFIG_VALUE_0".to_string(), "someone".to_string()),
    ];
    let refused = push_env(AgentPush::Refused, from(&person));
    let mut expected = vec!["user.name=someone"];
    expected.extend(OURS);
    assert_eq!(settings(&refused), expected);
    assert_eq!(
        push_env(AgentPush::Refused, from(&refused)),
        refused,
        "a refused agent below a refused one"
    );
    assert_eq!(
        push_env(AgentPush::Allowed, from(&refused)),
        person,
        "what may push below a refused agent"
    );
    assert!(push_env(AgentPush::Allowed, from(&person)).is_empty());
}

#[test]
fn a_bad_inherited_count_is_replaced() {
    let bad = [("GIT_CONFIG_COUNT".to_string(), "many".to_string())];
    assert_eq!(settings(&push_env(AgentPush::Refused, from(&bad))), OURS);
}

// --- with real git ---

/// A repo with one commit, and the environment of a refused agent without the developer's own git
/// config.
struct Scratch {
    dir: tempfile::TempDir,
    repo: PathBuf,
    env: Vec<(String, String)>,
}

impl Scratch {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        let mut env = push_env(AgentPush::Refused, none);
        for (k, v) in [
            ("GIT_CONFIG_GLOBAL", "/dev/null"),
            ("GIT_CONFIG_NOSYSTEM", "1"),
            ("GIT_AUTHOR_NAME", "t"),
            ("GIT_AUTHOR_EMAIL", "t@example.com"),
            ("GIT_COMMITTER_NAME", "t"),
            ("GIT_COMMITTER_EMAIL", "t@example.com"),
        ] {
            env.push((k.to_string(), v.to_string()));
        }
        let scratch = Self { dir, repo, env };
        scratch.ok(&["init", "-q", "-b", "main"]);
        scratch.ok(&["commit", "-q", "--allow-empty", "-m", "first"]);
        scratch
    }

    fn git(&self, args: &[&str]) -> Output {
        git_in(&self.repo)
            .envs(self.env.iter().map(|(k, v)| (k, v)))
            .args(args)
            .output()
            .unwrap()
    }

    #[track_caller]
    fn ok(&self, args: &[&str]) -> String {
        let out = self.git(args);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "git {args:?}: {stderr}");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn open(&self) -> Vec<String> {
        unrefused_remotes(&self.repo, &self.env)
    }
}

/// An `ssh` that only writes down that it was called.
#[cfg(unix)]
fn ssh_recorder(dir: &Path) -> (PathBuf, PathBuf) {
    use std::os::unix::fs::PermissionsExt;
    let (ssh, calls) = (dir.join("ssh.sh"), dir.join("ssh-calls"));
    let text = format!("#!/bin/sh\necho \"$*\" >> '{}'\nexit 1\n", calls.display());
    std::fs::write(&ssh, text).unwrap();
    std::fs::set_permissions(&ssh, std::fs::Permissions::from_mode(0o755)).unwrap();
    (ssh, calls)
}

#[cfg(unix)]
#[test]
fn a_push_to_a_server_fails_without_a_network_call() {
    let mut s = Scratch::new();
    let (ssh, calls) = ssh_recorder(s.dir.path());
    s.env
        .push(("GIT_SSH_COMMAND".into(), ssh.display().to_string()));
    let server = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    server.set_nonblocking(true).unwrap();
    let port = server.local_addr().unwrap().port();

    for (name, url) in [
        ("https", format!("https://127.0.0.1:{port}/o/r.git")),
        ("ssh", format!("ssh://git@127.0.0.1:{port}/o/r.git")),
        ("scp", "git@127.0.0.1:o/r.git".to_string()),
    ] {
        s.ok(&["remote", "add", name, &url]);
        for args in [
            vec!["push", name, "main"],
            vec!["push", name, "--delete", "main"],
            vec!["push", url.as_str(), "main"],
        ] {
            let out = s.git(&args);
            let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
            assert!(!out.status.success(), "git {args:?} passed");
            assert!(
                stderr.contains("remote-agent-push-refused"),
                "git {args:?}: {stderr}"
            );
        }
        assert_eq!(s.ok(&["remote", "get-url", name]), url, "a fetch's address");
    }
    assert!(!calls.exists(), "a refused push called ssh");
    let refused = server.accept().unwrap_err();
    assert_eq!(refused.kind(), std::io::ErrorKind::WouldBlock);
    assert!(s.open().is_empty(), "no remote needs a warning");

    // The recorder does see a push that isn't refused.
    s.env.push(("GIT_CONFIG_COUNT".into(), "0".into()));
    s.git(&["push", "scp", "main"]);
    assert!(calls.exists(), "the push without the settings called ssh");
}

#[test]
fn a_fetch_and_a_push_to_a_local_repo_work() {
    let s = Scratch::new();
    let bare = s.dir.path().join("bare.git");
    let bare = bare.to_str().unwrap();
    s.ok(&["init", "-q", "--bare", "-b", "main", bare]);
    s.ok(&["remote", "add", "origin", bare]);
    s.ok(&["remote", "add", "by-url", &format!("file://{bare}")]);
    s.ok(&["push", "-q", "origin", "main"]);
    s.ok(&["push", "-q", "by-url", "main:other"]);
    s.ok(&["fetch", "-q", "origin"]);
    assert_eq!(
        s.ok(&["rev-parse", "origin/other"]),
        s.ok(&["rev-parse", "HEAD"])
    );
    assert!(s.open().is_empty(), "no local remote needs a warning");
}

#[test]
fn a_remote_with_its_own_push_address_on_a_server_is_named() {
    let s = Scratch::new();
    let local = s.dir.path().join("bare.git").display().to_string();
    for (name, push_url) in [
        ("token", "https://user:secret@example.com/o/r.git"),
        ("scp", "git@example.com:o/r.git"),
        ("local", local.as_str()),
    ] {
        s.ok(&["remote", "add", name, "https://example.com/o/r.git"]);
        s.ok(&["remote", "set-url", "--push", name, push_url]);
    }
    s.ok(&["remote", "add", "covered", "https://example.com/o/r.git"]);
    // Names only: an address can hold a token.
    assert_eq!(s.open(), ["scp", "token"]);
}

#[test]
fn a_remote_that_the_persons_own_git_settings_open_is_named() {
    let s = Scratch::new();
    s.ok(&[
        "config",
        "url.git@example.com:.pushInsteadOf",
        "https://example.com/",
    ]);
    s.ok(&["config", "url.https://example.org/.insteadOf", "ex:"]);
    s.ok(&["remote", "add", "longer", "https://example.com/o/r.git"]);
    s.ok(&["remote", "add", "alias", "ex:o/r.git"]);
    s.ok(&["remote", "add", "covered", "https://example.net/o/r.git"]);
    assert_eq!(s.open(), ["alias", "longer"]);
}

#[test]
fn a_folder_without_a_repo_has_no_remotes_to_name() {
    let dir = tempfile::tempdir().unwrap();
    assert!(unrefused_remotes(&dir.path().join("gone"), &[]).is_empty());
}

#[test]
fn addresses_on_a_server_are_told_from_folders() {
    for address in [
        "https://example.com/o/r",
        "git://example.com/r",
        "someone@example.com:o/r",
        "example.com:o/r",
    ] {
        assert!(points_to_server(address), "{address}");
    }
    for address in [
        "/srv/git/r.git",
        "../r.git",
        "./a:b",
        "file:///srv/r.git",
        "agent-push-refused::example.com/o/r",
    ] {
        assert!(!points_to_server(address), "{address}");
    }
}

// --- names without an agent file ---

const AGENT: &str = "---\nrole: actor\n---\n\nAn agent.\n";

#[test]
fn a_name_without_an_agent_file_is_found() {
    let version = "7.8.93";
    install_fixture_base(&base_cache_root(), version, &[]);
    let repo = repo_with(&format!(
        "base = \"{version}\"\n\n[agents]\ncan_push = [\"sync-docs\", \"gone\", \"local\", \".conductor/agents/sync-docs.md\", \"agents/gone.md\"]\n"
    ));
    write(repo.path(), ".conductor/agents/sync-docs.md", AGENT);
    write(
        repo.path(),
        ".conductor/workflows/wf/agents/local.md",
        AGENT,
    );
    assert_eq!(
        unknown_can_push(repo.path()).unwrap(),
        ["gone", "agents/gone.md"]
    );
    let none = repo_with(&format!("base = \"{version}\"\n"));
    assert!(unknown_can_push(none.path()).unwrap().is_empty());
}

#[test]
fn the_cached_bases_agents_count_and_an_uncached_base_says_nothing() {
    let version = "7.8.91";
    install_fixture_base(
        &base_cache_root(),
        version,
        &[
            ("agents/from-base.md", AGENT),
            ("workflows/wf/agents/base-local.md", AGENT),
        ],
    );
    let can_push = "[agents]\ncan_push = [\"from-base\", \"base-local\", \"gone\"]\n";
    let repo = repo_with(&format!("base = \"{version}\"\n\n{can_push}"));
    assert_eq!(unknown_can_push(repo.path()).unwrap(), ["gone"]);
    let uncached = repo_with(&format!("base = \"7.8.92\"\n\n{can_push}"));
    assert!(unknown_can_push(uncached.path()).unwrap().is_empty());
}
