//! The hook set every `fire_*` function dispatches through: the user's `[[notify.hooks]]`
//! plus the hooks of the event's own repo, when the user trusts that repo.
//!
//! [`NotifyHooksExt::effective`] is the one place the two lists are merged. Every fire path
//! asks it (through [`NotifyHooksExt::runner_for`]) so a call site never merges them itself.

use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;

use runkon_notify::{Event, HookFilter, HookRunner};

pub use crate::config::NotifyHooks;

use super::catalog::opts_in;
use super::repo_hooks::trusted_repo_hooks;

/// Where an effective hook came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HookSource {
    /// The user's own config.
    User,
    /// A trusted repo's committed config, by slug.
    Repo(String),
}

impl fmt::Display for HookSource {
    /// `user` or `repo:<slug>`, the `source` logged for every firing.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::User => f.write_str("user"),
            Self::Repo(slug) => write!(f, "repo:{slug}"),
        }
    }
}

/// One hook that applies to an event, ready for dispatch.
#[derive(Debug, Clone)]
pub struct EffectiveHook {
    pub source: HookSource,
    pub on: String,
    /// The committed script path, for repo hooks.
    pub script: Option<String>,
    pub hook: runkon_notify::HookConfig,
}

/// What [`NotifyHooks`] gives for an event. A trait, because the type is in `conductor-base`,
/// which knows no repo hooks.
pub trait NotifyHooksExt {
    /// The hooks that apply to an event of repo `repo_slug`: the user's, then that repo's
    /// trusted hooks. An empty slug (an event with no repo) gets the user's hooks only, as
    /// does a repo that isn't trusted (no git is run for it).
    ///
    /// `event_kind` lets the repo lookup skip git when no repo hook listens to that event, and
    /// leaves out the hooks that didn't ask for an opt-in event ([`opts_in`]).
    fn effective(
        &self,
        conn: &rusqlite::Connection,
        repo_slug: &str,
        event_kind: &str,
    ) -> Vec<EffectiveHook>;

    /// One runner over [`Self::effective`] for `event`'s repo (its `repo_slug` field), so
    /// user and repo hooks share one dedup claim. Logs each repo hook that fires.
    fn runner_for(&self, conn: &rusqlite::Connection, event: &Event) -> HookRunner;
}

impl NotifyHooksExt for NotifyHooks<'_> {
    fn effective(
        &self,
        conn: &rusqlite::Connection,
        repo_slug: &str,
        event_kind: &str,
    ) -> Vec<EffectiveHook> {
        let mut out: Vec<EffectiveHook> = self
            .user
            .iter()
            .filter(|h| opts_in(&h.on, event_kind))
            .map(|h| EffectiveHook {
                source: HookSource::User,
                on: h.on.clone(),
                script: None,
                hook: h.to_runkon_hook_config(),
            })
            .collect();
        if repo_slug.is_empty() || !self.trusts(repo_slug) {
            return out;
        }
        if let Some(loaded) =
            trusted_repo_hooks(conn, repo_slug, self.global_default_branch, event_kind)
        {
            for rh in loaded
                .hooks
                .iter()
                .filter(|rh| opts_in(&rh.config.on, event_kind))
            {
                out.push(EffectiveHook {
                    source: HookSource::Repo(repo_slug.to_string()),
                    on: rh.config.on.clone(),
                    script: Some(rh.script.clone()),
                    hook: rh.config.to_runkon_hook_config(),
                });
            }
        }
        out
    }

    fn runner_for(&self, conn: &rusqlite::Connection, event: &Event) -> HookRunner {
        let slug = event
            .fields
            .get("repo_slug")
            .map(String::as_str)
            .unwrap_or("");
        runner_from(&self.effective(conn, slug, &event.kind))
    }
}

/// A runner over `hooks` that logs `source = "repo:<slug>"` whenever a repo hook fires.
pub(crate) fn runner_from(hooks: &[EffectiveHook]) -> HookRunner {
    let configs: Vec<runkon_notify::HookConfig> = hooks.iter().map(|h| h.hook.clone()).collect();
    let runner = HookRunner::new(&configs);
    let repo_runs: HashMap<String, (String, String)> = hooks
        .iter()
        .filter_map(|h| match (&h.source, &h.hook.run) {
            (HookSource::Repo(slug), Some(run)) => Some((
                run.clone(),
                (slug.clone(), h.script.clone().unwrap_or_default()),
            )),
            _ => None,
        })
        .collect();
    if repo_runs.is_empty() {
        runner
    } else {
        runner.with_filter(Arc::new(RepoHookLog { repo_runs }))
    }
}

/// A [`HookFilter`] that allows everything and logs the repo hooks that are about to fire.
/// The runner calls it only after the `on` and field checks pass.
struct RepoHookLog {
    /// A repo hook's `run` command → (repo slug, script path).
    repo_runs: HashMap<String, (String, String)>,
}

impl HookFilter for RepoHookLog {
    fn allow(&self, hook: &runkon_notify::HookConfig, event: &Event) -> bool {
        if let Some((slug, script)) = hook.run.as_ref().and_then(|r| self.repo_runs.get(r)) {
            tracing::info!(
                source = %HookSource::Repo(slug.clone()),
                event = %event.kind,
                script = %script,
                "firing repo hook"
            );
        }
        true
    }
}
