use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use conductor_core::pipeline::{self, DriftReport};
use rusqlite::Connection;

use crate::commands::PipelineCommands;

/// Test/advanced override for where the cached conductor-ai clone is cloned from.
const BASE_URL_ENV: &str = "CONDUCTOR_PIPELINE_BASE_URL";

/// Run a `pipeline` subcommand and return the process exit code.
pub fn handle_pipeline(command: PipelineCommands) -> Result<i32> {
    match command {
        PipelineCommands::Drift { repo, base, json } => {
            let config = conductor_core::config::load_config()?;
            let db_path = conductor_core::config::db_path();
            let conn = match conductor_core::db::open_database_read_only(&db_path) {
                Ok(conn) => conn,
                Err(e) => {
                    eprintln!(
                        "warning: not using the conductor database at {}: {e}",
                        db_path.display()
                    );
                    None
                }
            };
            handle_drift(conn.as_ref(), &config, repo, base, json)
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
    let repo_root: PathBuf = match &repo {
        Some(slug) => {
            let Some(conn) = conn else {
                bail!("--repo needs the conductor database, which is not available");
            };
            let r = conductor_core::repo::RepoManager::new(conn, config).get_by_slug(slug)?;
            PathBuf::from(r.local_path)
        }
        None => git_toplevel(&std::env::current_dir()?)?,
    };
    let source_checkout = match conn {
        Some(conn) => pipeline::find_source_checkout(conn, config)?,
        None => None,
    };
    let base_ref = base.unwrap_or_else(pipeline::default_base_ref);
    let clone_url =
        std::env::var(BASE_URL_ENV).unwrap_or_else(|_| pipeline::BASE_CLONE_URL.to_string());
    let report = pipeline::drift(
        &repo_root,
        &base_ref,
        source_checkout.as_deref(),
        &pipeline::default_cache_dir(),
        &clone_url,
    )?;
    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print!("{}", render_drift_text(&report));
    }
    Ok(exit_code(&report))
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
    let mut out = format!(
        "Comparing {}/.conductor with conductor-ai {} ({short}, from {})\n",
        r.repo_path,
        r.base_ref,
        r.base_source.as_str()
    );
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
    let sections: [(&str, &Vec<String>, &str); 3] = [
        ("Missing", &r.missing, ""),
        ("Repo-only", &r.repo_only, ""),
        (
            "Unchanged copies",
            &r.unchanged,
            " (can be deleted once layered resolution lands)",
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
        "\n{} unchanged, {} overrides, {} missing, {} repo-only\n",
        r.unchanged.len(),
        r.overrides.len(),
        r.missing.len(),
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
}
