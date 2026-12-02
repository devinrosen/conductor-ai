use anyhow::{anyhow, Result};
use chrono::Utc;

use conductor_core::config::{hooks_as_runkon, Config, HookConfig};
use conductor_core::notify::catalog::{events_json, events_text};
use conductor_core::notify::repo_hooks::{declared_repo_hooks, LoadedRepoHooks, RepoHook};
use conductor_core::notify::{build_synthetic_event, HookRunner};
use conductor_core::repo::RepoManager;

use crate::commands::NotificationsCommands;

pub fn handle_notifications(
    command: NotificationsCommands,
    conn: &rusqlite::Connection,
    config: &Config,
) -> Result<()> {
    match command {
        NotificationsCommands::Events { json } => {
            print!("{}", render_events(json)?);
            Ok(())
        }
        NotificationsCommands::Hooks { json } => {
            let listing = collect_listing(conn, config)?;
            print!("{}", render_hooks(&listing, json)?);
            Ok(())
        }
        NotificationsCommands::Test { event } => {
            let hooks = &config.notify.hooks;
            if hooks.is_empty() {
                println!("No hooks configured in ~/.conductor/config.toml");
                println!("See docs/examples/hooks/ for example scripts and config snippets.");
                return Ok(());
            }

            let now = Utc::now().to_rfc3339();
            let event_obj = build_synthetic_event(&event, now).map_err(|e| anyhow!("{e}"))?;

            let runner = HookRunner::new(&hooks_as_runkon(hooks));
            runner.fire(&event_obj);

            println!(
                "Test event '{}' dispatched through {} configured hook(s).",
                event,
                hooks.len()
            );
            println!("Hooks fire asynchronously — check hook output/logs for results.");
            Ok(())
        }
    }
}

/// One repo's declared hooks, for `notify hooks`.
struct RepoListing {
    repo: String,
    trusted: bool,
    loaded: LoadedRepoHooks,
}

struct HooksListing<'a> {
    user: &'a [HookConfig],
    repos: Vec<RepoListing>,
}

/// The user's hooks plus what each registered repo declares on its default branch. Repos
/// that declare nothing (and have nothing rejected) are left out; a repo whose branch can't
/// be read is listed with the reason.
fn collect_listing<'a>(
    conn: &rusqlite::Connection,
    config: &'a Config,
) -> Result<HooksListing<'a>> {
    let mut repos = Vec::new();
    for repo in RepoManager::new(conn, config).list()? {
        let loaded = declared_repo_hooks(
            &repo.slug,
            &repo.local_path,
            &config.defaults.default_branch,
        )
        .unwrap_or_else(|e| LoadedRepoHooks {
            rejected: vec![e],
            ..Default::default()
        });
        if loaded.hooks.is_empty() && loaded.rejected.is_empty() {
            continue;
        }
        repos.push(RepoListing {
            trusted: config.repos.get(&repo.slug).is_some_and(|s| s.trust_hooks),
            repo: repo.slug,
            loaded,
        });
    }
    Ok(HooksListing {
        user: &config.notify.hooks,
        repos,
    })
}

fn user_hook_target(h: &HookConfig) -> String {
    match (&h.run, &h.url) {
        (Some(run), _) => format!("run: {run}"),
        (None, Some(url)) => format!("url: {url}"),
        (None, None) => "(no run or url)".to_string(),
    }
}

/// The `notify hooks` output: text, or pretty JSON.
fn render_hooks(listing: &HooksListing<'_>, json: bool) -> Result<String> {
    if json {
        let mut entries = vec![serde_json::json!({
            "source": "user",
            "repo": null,
            "trusted": true,
            "hooks": listing.user.iter().map(|h| serde_json::json!({
                "on": h.on,
                "run": h.run,
                "url": h.url,
                "timeout_ms": h.timeout_ms,
            })).collect::<Vec<_>>(),
            "rejected": [],
        })];
        for r in &listing.repos {
            entries.push(serde_json::json!({
                "source": format!("repo:{}", r.repo),
                "repo": r.repo,
                "trusted": r.trusted,
                "branch": r.loaded.branch,
                "commit": r.loaded.commit,
                "hooks": r.loaded.hooks.iter().map(|h| serde_json::json!({
                    "on": h.config.on,
                    "script": h.script,
                    "timeout_ms": h.config.timeout_ms,
                })).collect::<Vec<_>>(),
                "rejected": r.loaded.rejected,
            }));
        }
        return Ok(format!("{}\n", serde_json::to_string_pretty(&entries)?));
    }

    let mut out = String::from("user (~/.conductor/config.toml)\n");
    if listing.user.is_empty() {
        out.push_str("  (none)\n");
    }
    for h in listing.user {
        out.push_str(&format!("  {}  {}\n", h.on, user_hook_target(h)));
    }
    for r in &listing.repos {
        let status = if r.trusted {
            "trusted".to_string()
        } else {
            format!(
                "declared but not trusted; set [repos.{}] trust_hooks = true to run them",
                r.repo
            )
        };
        out.push_str(&format!(
            "{} ({}@{}) \u{2014} {status}\n",
            r.repo,
            r.loaded.branch,
            r.loaded.short_commit()
        ));
        for RepoHook { script, config } in &r.loaded.hooks {
            out.push_str(&format!("  {}  script: {script}", config.on));
            if let Some(ms) = config.timeout_ms {
                out.push_str(&format!("  timeout {ms}ms"));
            }
            out.push('\n');
        }
        for msg in &r.loaded.rejected {
            out.push_str(&format!("  rejected: {msg}\n"));
        }
    }
    Ok(out)
}

/// The `notify events` output: the registry as text, or as pretty JSON.
fn render_events(json: bool) -> Result<String> {
    if json {
        Ok(format!(
            "{}\n",
            serde_json::to_string_pretty(&events_json())?
        ))
    } else {
        Ok(format!(
            "{}\n`conductor notify hooks` lists the hooks configured for these events.\n",
            events_text()
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::{render_events, render_hooks, HooksListing, RepoListing};
    use conductor_core::config::HookConfig;
    use conductor_core::notify::repo_hooks::{LoadedRepoHooks, RepoHook};
    use conductor_core::notify::{build_synthetic_event, EVENTS};

    #[test]
    fn events_json_lists_every_event_with_env_vars() {
        let v: serde_json::Value = serde_json::from_str(&render_events(true).unwrap()).unwrap();
        let names: Vec<&str> = v
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, EVENTS.iter().map(|e| e.name).collect::<Vec<_>>());
        let gate = v
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["name"] == "gate.waiting")
            .unwrap();
        assert!(gate["fields"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f["env"] == "RUNKON_NOTIFY_FIELD_STEP_NAME"));
    }

    fn repo_hook(on: &str, script: &str, timeout_ms: Option<u64>) -> RepoHook {
        RepoHook {
            script: script.into(),
            config: HookConfig {
                on: on.into(),
                timeout_ms,
                ..Default::default()
            },
        }
    }

    fn sample_listing(user: &[HookConfig]) -> HooksListing<'_> {
        HooksListing {
            user,
            repos: vec![
                RepoListing {
                    repo: "aperture".into(),
                    trusted: true,
                    loaded: LoadedRepoHooks {
                        branch: "main".into(),
                        commit: "1a2b3c4d5e6f".into(),
                        hooks: vec![repo_hook(
                            "worktree.removed",
                            ".conductor/hooks/p.sh",
                            Some(30000),
                        )],
                        ..Default::default()
                    },
                },
                RepoListing {
                    repo: "other".into(),
                    trusted: false,
                    loaded: LoadedRepoHooks {
                        branch: "main".into(),
                        commit: "9f8e7d6c5b4a".into(),
                        hooks: vec![repo_hook("worktree.created", "s.sh", None)],
                        rejected: vec!["[[notify.hooks]] #2: `run` isn't allowed".into()],
                        ..Default::default()
                    },
                },
            ],
        }
    }

    fn sample_user() -> Vec<HookConfig> {
        vec![HookConfig {
            on: "worktree.removed".into(),
            run: Some("~/x.sh".into()),
            ..Default::default()
        }]
    }

    #[test]
    fn hooks_text_marks_trust_and_lists_rejected() {
        let text = render_hooks(&sample_listing(&sample_user()), false).unwrap();
        assert!(text.contains("worktree.removed  run: ~/x.sh"), "{text}");
        assert!(
            text.contains("aperture (main@1a2b3c4) \u{2014} trusted"),
            "{text}"
        );
        assert!(
            text.contains("script: .conductor/hooks/p.sh  timeout 30000ms"),
            "{text}"
        );
        assert!(
            text.contains("declared but not trusted; set [repos.other] trust_hooks = true"),
            "{text}"
        );
        assert!(text.contains("rejected: [[notify.hooks]] #2"), "{text}");
    }

    #[test]
    fn hooks_json_has_source_trust_and_rejected() {
        let v: serde_json::Value =
            serde_json::from_str(&render_hooks(&sample_listing(&sample_user()), true).unwrap())
                .unwrap();
        let arr = v.as_array().unwrap();
        assert_eq!(arr.len(), 3);
        assert_eq!(arr[0]["source"], "user");
        assert_eq!(arr[1]["source"], "repo:aperture");
        assert_eq!(arr[1]["trusted"], true);
        assert_eq!(arr[2]["trusted"], false);
        assert_eq!(arr[2]["rejected"].as_array().unwrap().len(), 1);
        assert_eq!(arr[2]["hooks"][0]["script"], "s.sh");
    }

    #[test]
    fn events_text_lists_every_event() {
        let text = render_events(false).unwrap();
        for e in EVENTS {
            assert!(text.contains(e.name));
        }
    }

    #[test]
    fn synthetic_all_valid_event_names() {
        let names = EVENTS.iter().map(|e| e.name);
        for name in names {
            let result = build_synthetic_event(name, "2024-01-01T00:00:00Z");
            assert!(result.is_ok(), "expected Ok for '{name}'");
            assert_eq!(result.unwrap().kind, name);
        }
    }

    #[test]
    fn synthetic_unknown_event_name_returns_err() {
        let result = build_synthetic_event("bad.event", "t");
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("bad.event"));
    }
}
