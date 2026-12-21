//! `conductor github …`: GitHub helpers that need no run.

use std::io::Read;

use conductor_core::error::ConductorError;
use conductor_core::private_names::{self, CheckOutcome, GhVisibility, VisibilitySource};
use conductor_core::Conductor;

use crate::commands::GithubCommands;

/// Exit code: the text may be posted, or the target is private.
pub const EXIT_ALLOWED: i32 = 0;
/// Exit code: the text names a private registered repo.
pub const EXIT_REFUSED: i32 = 1;
/// Exit code: the target or the text couldn't be read.
pub const EXIT_ERROR: i32 = 2;

/// `conductor github …`, returning the process exit code.
pub fn handle_github(command: GithubCommands) -> i32 {
    match command {
        GithubCommands::CheckText { repo, file } => {
            let conductor = match Conductor::open() {
                Ok(c) => c,
                Err(e) => {
                    eprintln!("error: {e}");
                    return EXIT_ERROR;
                }
            };
            let source = GhVisibility::default_cache();
            check_text(&conductor, &source, repo.as_deref(), file.as_deref())
        }
    }
}

/// `conductor github check-text` with the visibilities from `source`.
fn check_text(
    conductor: &Conductor,
    source: &dyn VisibilitySource,
    repo: Option<&str>,
    file: Option<&std::path::Path>,
) -> i32 {
    let text = match read_text(file) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("error: could not read the text: {e}");
            return EXIT_ERROR;
        }
    };
    let target = match repo {
        Some(r) => r.to_string(),
        None => match cwd_target(conductor) {
            Ok(t) => t,
            Err(e) => {
                eprintln!("error: {e}; pass --repo <slug|owner/name>");
                return EXIT_ERROR;
            }
        },
    };
    let guard = private_names::PrivateNamesGuard::new(&conductor.conn, &conductor.config, source);
    match guard.check_target(&target, &[&text]) {
        Ok(CheckOutcome::PrivateTarget) | Ok(CheckOutcome::Allowed) => EXIT_ALLOWED,
        Err(ConductorError::PrivateNamesInText(refusal)) => {
            for m in &refusal.matches {
                println!("match: {} ({})", m.text, m.describe());
            }
            eprintln!("{}", refusal.message());
            EXIT_REFUSED
        }
        Err(e) => {
            eprintln!("error: {e}");
            EXIT_ERROR
        }
    }
}

fn read_text(file: Option<&std::path::Path>) -> std::io::Result<String> {
    match file {
        Some(path) => {
            let bytes = std::fs::read(path)?;
            Ok(String::from_utf8_lossy(&bytes).into_owned())
        }
        None => {
            let mut bytes = Vec::new();
            std::io::stdin().read_to_end(&mut bytes)?;
            Ok(String::from_utf8_lossy(&bytes).into_owned())
        }
    }
}

/// The target when `--repo` is left out: the registered repo of the current directory (a
/// worktree or the main checkout), else the directory's `origin` remote as `owner/name`.
fn cwd_target(conductor: &Conductor) -> anyhow::Result<String> {
    let dir = std::env::current_dir()?;
    if let Some(repo) = crate::helpers::repo_for_dir(&conductor.conn, &conductor.config, &dir)? {
        return Ok(repo.slug);
    }
    let output = std::process::Command::new("git")
        .args(["remote", "get-url", "origin"])
        .current_dir(&dir)
        .output()?;
    let url = String::from_utf8_lossy(&output.stdout).trim().to_string();
    match conductor_core::github::parse_github_remote(&url) {
        Some((owner, name)) if output.status.success() => Ok(format!("{owner}/{name}")),
        _ => anyhow::bail!(
            "{} is in no registered repo and has no GitHub origin remote",
            dir.display()
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use conductor_core::private_names::{FixedVisibility, RepoVisibility};
    use conductor_core::repo::RepoManager;

    fn setup() -> (tempfile::NamedTempFile, Conductor, FixedVisibility) {
        let f = tempfile::NamedTempFile::new().unwrap();
        let conductor = Conductor {
            conn: conductor_core::db::open_database(f.path()).unwrap(),
            config: conductor_core::config::Config::default(),
        };
        let mgr = RepoManager::new(&conductor.conn, &conductor.config);
        mgr.register(
            "secret-app",
            "/tmp/sa",
            "git@github.com:acme/secret-app.git",
            None,
        )
        .unwrap();
        mgr.register(
            "open-lib",
            "/tmp/ol",
            "https://github.com/devco/open-lib",
            None,
        )
        .unwrap();
        let src = FixedVisibility::default()
            .with("acme/secret-app", RepoVisibility::Private)
            .with("devco/open-lib", RepoVisibility::Public);
        (f, conductor, src)
    }

    fn text_file(text: &str) -> tempfile::NamedTempFile {
        let f = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(f.path(), text).unwrap();
        f
    }

    #[test]
    fn exit_codes() {
        let (_f, conductor, src) = setup();
        let named = text_file("seen in secret-app");
        let clean = text_file("seen in a downstream app, run 01MAD2KSHQ3RBCMGTQSHVAT1FE");
        let check = |repo: &str, f: &tempfile::NamedTempFile| {
            check_text(&conductor, &src, Some(repo), Some(f.path()))
        };
        assert_eq!(check("open-lib", &named), EXIT_REFUSED);
        assert_eq!(check("devco/open-lib", &named), EXIT_REFUSED);
        assert_eq!(check("open-lib", &clean), EXIT_ALLOWED);
        assert_eq!(check("secret-app", &named), EXIT_ALLOWED);
        assert_eq!(check("not-a-target", &named), EXIT_ERROR);
        let missing = std::path::Path::new("/nonexistent/conductor-check-text");
        assert_eq!(
            check_text(&conductor, &src, Some("open-lib"), Some(missing)),
            EXIT_ERROR
        );
    }
}
