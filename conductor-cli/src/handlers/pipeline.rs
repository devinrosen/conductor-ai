use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use conductor_core::pipeline::{self, DriftReport};
use rusqlite::Connection;

use crate::commands::PipelineCommands;

/// Run a `pipeline` subcommand and return the process exit code.
pub fn handle_pipeline(command: PipelineCommands) -> Result<i32> {
    match command {
        PipelineCommands::Drift { repo, base, json } => {
            let config = conductor_core::config::load_config()?;
            let conn = open_db_or_warn();
            handle_drift(conn.as_ref(), &config, repo, base, json)
        }
        PipelineCommands::Fetch {
            version,
            repo,
            force,
            json,
        } => {
            let repo_root = match &repo {
                Some(_) => {
                    let config = conductor_core::config::load_config()?;
                    let conn = open_db_or_warn();
                    resolve_repo_root(conn.as_ref(), &config, &repo)?
                }
                // A version argument makes the repo irrelevant: don't require a git repo.
                None if version.is_some() => PathBuf::new(),
                None => resolve_repo_root(None, &Default::default(), &None)?,
            };
            handle_fetch(&repo_root, version, force, json)
        }
    }
}

/// Open the conductor database read-only; a failure warns and yields `None`, so a repo path
/// or the current directory still works without it.
fn open_db_or_warn() -> Option<Connection> {
    let db_path = conductor_core::config::db_path();
    match conductor_core::db::open_database_read_only(&db_path) {
        Ok(conn) => conn,
        Err(e) => {
            eprintln!(
                "warning: not using the conductor database at {}: {e}",
                db_path.display()
            );
            None
        }
    }
}

pub fn handle_drift(
    conn: Option<&Connection>,
    config: &conductor_core::config::Config,
    repo: Option<String>,
    base: Option<String>,
    json: bool,
) -> Result<i32> {
    let repo_root = resolve_repo_root(conn, config, &repo)?;
    let report = pipeline::drift_for_repo(conn, config, &repo_root, base.as_deref())?;
    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print!("{}", render_drift_text(&report));
    }
    Ok(exit_code(&report))
}

fn resolve_repo_root(
    conn: Option<&Connection>,
    config: &conductor_core::config::Config,
    repo: &Option<String>,
) -> Result<PathBuf> {
    Ok(match repo {
        Some(slug) => {
            let Some(conn) = conn else {
                bail!("--repo needs the conductor database, which is not available");
            };
            let r = conductor_core::repo::RepoManager::new(conn, config).get_by_slug(slug)?;
            PathBuf::from(r.local_path)
        }
        None => git_toplevel(&std::env::current_dir()?)?,
    })
}

/// Fetch a pipeline base into the cache. The version is the argument, else the pin of
/// `repo_root`. Exit 0, or an error.
pub fn handle_fetch(
    repo_root: &Path,
    version: Option<String>,
    force: bool,
    json: bool,
) -> Result<i32> {
    let version = match version {
        Some(v) => v,
        None => match pipeline::read_pin(repo_root)? {
            Some(v) => v,
            None => bail!(
                "no pipeline.toml in {}; pass a version, for example `conductor pipeline fetch 0.24.0`",
                repo_root.display()
            ),
        },
    };
    let fetched = pipeline::fetch_base(
        &pipeline::base_cache_root(),
        &version,
        &pipeline::default_release_url(),
        force,
        &pipeline::http_download,
    )?;
    if json {
        println!("{}", render_fetch_json(&fetched));
    } else {
        println!("{}", render_fetch_text(&fetched));
    }
    Ok(0)
}

pub fn render_fetch_text(f: &pipeline::FetchedBase) -> String {
    let what = if f.fetched {
        "fetched"
    } else {
        "already cached"
    };
    format!(
        "pipeline base {} {what} at {} (sha256 {})",
        f.version,
        f.path.display(),
        f.sha256
    )
}

pub fn render_fetch_json(f: &pipeline::FetchedBase) -> String {
    serde_json::to_string_pretty(&serde_json::json!({
        "version": f.version,
        "path": f.path.display().to_string(),
        "sha256": f.sha256,
        "commit": f.commit,
        "cached": !f.fetched,
    }))
    .expect("json value serializes")
}

/// 0 with no drift, 2 with overrides or missing files.
pub fn exit_code(report: &DriftReport) -> i32 {
    if report.has_drift() {
        2
    } else {
        0
    }
}

fn git_toplevel(dir: &Path) -> Result<PathBuf> {
    let out = std::process::Command::new("git")
        .current_dir(dir)
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .context("failed to run git")?;
    if !out.status.success() {
        bail!(
            "{} is not inside a git repo; run from a repo or pass --repo <slug>",
            dir.display()
        );
    }
    Ok(PathBuf::from(
        String::from_utf8_lossy(&out.stdout).trim().to_string(),
    ))
}

pub fn render_drift_text(r: &DriftReport) -> String {
    let short = &r.base_commit[..r.base_commit.len().min(7)];
    let mut out = match r.base_source {
        pipeline::BaseSource::Pinned => format!(
            "Comparing {}/.conductor with pinned base {} ({short})\n",
            r.repo_path, r.base_ref
        ),
        _ => format!(
            "Comparing {}/.conductor with conductor-ai {} ({short}, from {})\n",
            r.repo_path,
            r.base_ref,
            r.base_source.as_str()
        ),
    };
    if !r.overrides.is_empty() {
        out.push_str(&format!("\nOverrides ({}):\n", r.overrides.len()));
        for o in &r.overrides {
            if o.binary {
                out.push_str(&format!("  {}  (binary)\n", o.path));
            } else {
                out.push_str(&format!("  {}  +{} -{}\n", o.path, o.added, o.removed));
            }
        }
    }
    let pinned = r.base_source == pipeline::BaseSource::Pinned;
    let sections: [(&str, &Vec<String>, &str); 3] = [
        if pinned {
            (
                "From base",
                &r.missing,
                " (not copied; a run resolves them from the pinned base)",
            )
        } else {
            ("Missing", &r.missing, "")
        },
        ("Repo-only", &r.repo_only, ""),
        (
            "Unchanged copies",
            &r.unchanged,
            if pinned {
                " (identical to the base's; can be deleted, a run resolves them from the base)"
            } else {
                " (identical to the reference's)"
            },
        ),
    ];
    for (title, files, hint) in sections {
        if files.is_empty() {
            continue;
        }
        out.push_str(&format!("\n{title} ({}){hint}:\n", files.len()));
        for f in files {
            out.push_str(&format!("  {f}\n"));
        }
    }
    out.push_str(&format!(
        "\n{} unchanged, {} overrides, {} {}, {} repo-only\n",
        r.unchanged.len(),
        r.overrides.len(),
        r.missing.len(),
        if pinned { "from base" } else { "missing" },
        r.repo_only.len()
    ));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use conductor_core::pipeline::{BaseSource, Override};

    fn report(overrides: Vec<Override>, missing: Vec<String>) -> DriftReport {
        let mut r = DriftReport {
            repo_path: "/r".into(),
            base_ref: "v1.0.0".into(),
            base_commit: "abcdef0123456789".into(),
            base_source: BaseSource::Cache,
            base_checksum: None,
            unchanged: vec!["scripts/a.sh".into()],
            overrides,
            missing,
            repo_only: vec!["prompts/x.md".into()],
            drift: false,
        };
        r.drift = r.has_drift();
        r
    }

    #[test]
    fn exit_code_is_2_only_for_overrides_or_missing() {
        assert_eq!(exit_code(&report(vec![], vec![])), 0);
        assert_eq!(exit_code(&report(vec![], vec!["agents/a.md".into()])), 2);
        let o = Override {
            path: "workflows/t.wf".into(),
            added: 12,
            removed: 3,
            binary: false,
        };
        assert_eq!(exit_code(&report(vec![o], vec![])), 2);
    }

    #[test]
    fn text_lists_each_category_and_summary() {
        let o = Override {
            path: "workflows/t.wf".into(),
            added: 12,
            removed: 3,
            binary: false,
        };
        let text = render_drift_text(&report(vec![o], vec!["agents/a.md".into()]));
        assert!(
            text.contains("conductor-ai v1.0.0 (abcdef0, from cache)"),
            "{text}"
        );
        assert!(text.contains("workflows/t.wf  +12 -3"), "{text}");
        assert!(text.contains("Missing (1)"), "{text}");
        assert!(text.contains("Repo-only (1)"), "{text}");
        assert!(text.contains("Unchanged copies (1)"), "{text}");
        assert!(
            text.contains("1 unchanged, 1 overrides, 1 missing, 1 repo-only"),
            "{text}"
        );
    }

    #[test]
    fn pinned_text_names_the_pinned_base() {
        let mut r = report(vec![], vec![]);
        r.base_source = BaseSource::Pinned;
        r.base_ref = "0.24.0".into();
        let text = render_drift_text(&r);
        assert!(text.contains("with pinned base 0.24.0 (abcdef0)"), "{text}");
    }

    #[test]
    fn fetch_output_says_whether_it_downloaded() {
        let mut f = pipeline::FetchedBase {
            path: "/c/0.24.0".into(),
            version: "0.24.0".into(),
            sha256: "ab".repeat(32),
            commit: "abc".into(),
            fetched: true,
        };
        assert!(render_fetch_text(&f).contains("0.24.0 fetched at /c/0.24.0 (sha256 abab"));
        f.fetched = false;
        assert!(render_fetch_text(&f).contains("already cached"));
        let v: serde_json::Value = serde_json::from_str(&render_fetch_json(&f)).unwrap();
        assert_eq!(v["cached"], true);
        assert_eq!(v["version"], "0.24.0");
    }
}
