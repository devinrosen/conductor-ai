use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{atomic::AtomicBool, Arc};

use runkon_flow::dsl::ScriptExtensions;
use runkon_flow::lookup::FallbackRoots;
use runkon_flow::traits::run_context::RunContext;

use crate::workflow::engine_keys as keys;

/// Production `RunContext` implementation for conductor worktree runs.
///
/// Carries all conductor-domain fields (`repo_path`, `worktree_id`, `ticket_id`,
/// `repo_id`) via the `injected_variables()` map, keyed by the `keys` constants.
/// The internal map is built once at construction so `get()` is O(1) without
/// allocating a full HashMap per call.
pub(crate) struct WorktreeRunContext {
    working_dir: PathBuf,
    /// The repo layer pipeline lookups search (`RunContext::repo_path`); the worktree itself
    /// when it has its own `.conductor/`. The `REPO_PATH` variable stays the registered repo.
    lookup_repo: PathBuf,
    fallback: FallbackRoots,
    /// The script endings the run's steps are found by (#4162).
    script_extensions: ScriptExtensions,
    /// Follows the worktree's pin: its first pin (#3618) or a newer one (#3663).
    follower: Option<Arc<crate::pipeline::PinFollower>>,
    injected: HashMap<&'static str, String>,
    run_id: String,
    workflow_name: String,
    parent_run_id: Option<String>,
    shutdown: Option<Arc<AtomicBool>>,
}

impl WorktreeRunContext {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        working_dir: impl Into<PathBuf>,
        repo_path: impl Into<String>,
        worktree_id: Option<String>,
        ticket_id: Option<String>,
        repo_id: Option<String>,
        run_id: impl Into<String>,
        workflow_name: impl Into<String>,
        parent_run_id: Option<String>,
        shutdown: Option<Arc<AtomicBool>>,
    ) -> Self {
        let repo_path: String = repo_path.into();
        let working_dir: PathBuf = working_dir.into();
        let lookup_repo =
            crate::pipeline::lookup_repo_root(&working_dir, Path::new(&repo_path)).to_path_buf();
        let mut injected = HashMap::new();
        injected.insert(keys::REPO_PATH, repo_path.clone());
        if let Some(id) = worktree_id {
            injected.insert(keys::WORKTREE_ID, id);
        }
        if let Some(id) = ticket_id {
            injected.insert(keys::TICKET_ID, id);
        }
        if let Some(id) = repo_id {
            injected.insert(keys::REPO_ID, id);
        }
        Self {
            working_dir,
            lookup_repo,
            fallback: FallbackRoots::default(),
            script_extensions: ScriptExtensions::default(),
            follower: None,
            injected,
            run_id: run_id.into(),
            workflow_name: workflow_name.into(),
            parent_run_id,
            shutdown,
        }
    }

    /// The pinned pipeline base's roots for this run (empty without a pin): searched after
    /// the worktree and repo for agents, snippets, scripts and `call workflow` children.
    pub(crate) fn with_fallback_roots(mut self, fallback: FallbackRoots) -> Self {
        self.fallback = fallback;
        self
    }

    /// The run's script endings: the default list plus the repo's `[scripts] extensions`. The
    /// engine also gives the list to every script step as `RUNKON_SCRIPT_EXTENSIONS`.
    pub(crate) fn with_script_extensions(mut self, extensions: ScriptExtensions) -> Self {
        self.script_extensions = extensions;
        self
    }

    /// The first lookup after the run's worktree pins a base the run should follow (a first
    /// pin, #3618, or a newer one, #3663) moves the run to it and records it on the run.
    pub(crate) fn with_pin_follower(mut self, follower: Arc<crate::pipeline::PinFollower>) -> Self {
        self.follower = Some(follower);
        self
    }
}

impl RunContext for WorktreeRunContext {
    fn injected_variables(&self) -> HashMap<&'static str, String> {
        self.injected.clone()
    }

    fn working_dir(&self) -> &Path {
        &self.working_dir
    }

    fn get(&self, key: &str) -> Option<String> {
        self.injected.get(key).cloned()
    }

    fn run_id(&self) -> &str {
        &self.run_id
    }

    fn workflow_name(&self) -> &str {
        &self.workflow_name
    }

    fn parent_run_id(&self) -> Option<&str> {
        self.parent_run_id.as_deref()
    }

    fn shutdown(&self) -> Option<&Arc<AtomicBool>> {
        self.shutdown.as_ref()
    }

    fn repo_path(&self) -> &Path {
        &self.lookup_repo
    }

    fn script_extensions(&self) -> &ScriptExtensions {
        &self.script_extensions
    }

    /// Lazy by necessity: the engine looks agents, prompts and scripts up through this getter
    /// and its trait has no adopt step, so the run follows its worktree's pin here (#3618,
    /// #3663). The child runner does not depend on that: it follows explicitly through its
    /// own `PinFollower` handle before it resolves a child.
    fn fallback_roots(&self) -> &FallbackRoots {
        match &self.follower {
            Some(follower) => follower.follow_pin().unwrap_or(&self.fallback),
            None => &self.fallback,
        }
    }

    /// The `runkon-event` command of this build (#4616), when the binary set one up.
    fn event_command(&self) -> Option<PathBuf> {
        crate::workflow::event_command::event_command()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workflow::engine_keys as keys;

    fn make_ctx() -> WorktreeRunContext {
        WorktreeRunContext::new(
            "/work",
            "/repo/path",
            None,
            None,
            None,
            "run-1",
            "wf-1",
            None,
            None,
        )
    }

    #[test]
    fn always_inserts_repo_path() {
        let ctx = make_ctx();
        assert_eq!(ctx.get(keys::REPO_PATH).as_deref(), Some("/repo/path"));
    }

    #[test]
    fn none_optionals_are_absent() {
        let ctx =
            WorktreeRunContext::new("/work", "/repo", None, None, None, "r", "wf", None, None);
        assert!(ctx.get(keys::WORKTREE_ID).is_none());
        assert!(ctx.get(keys::TICKET_ID).is_none());
        assert!(ctx.get(keys::REPO_ID).is_none());
    }

    #[test]
    fn some_optionals_are_present() {
        let ctx = WorktreeRunContext::new(
            "/work",
            "/repo",
            Some("wt-01".into()),
            Some("tk-99".into()),
            Some("repo-42".into()),
            "r",
            "wf",
            None,
            None,
        );
        assert_eq!(ctx.get(keys::WORKTREE_ID).as_deref(), Some("wt-01"));
        assert_eq!(ctx.get(keys::TICKET_ID).as_deref(), Some("tk-99"));
        assert_eq!(ctx.get(keys::REPO_ID).as_deref(), Some("repo-42"));
    }

    #[test]
    fn partial_optionals() {
        let ctx = WorktreeRunContext::new(
            "/work",
            "/repo",
            Some("wt-01".into()),
            None,
            None,
            "r",
            "wf",
            None,
            None,
        );
        assert_eq!(ctx.get(keys::WORKTREE_ID).as_deref(), Some("wt-01"));
        assert!(ctx.get(keys::TICKET_ID).is_none());
        assert!(ctx.get(keys::REPO_ID).is_none());
    }

    #[test]
    fn working_dir_is_set() {
        let ctx = WorktreeRunContext::new(
            "/my/work/dir",
            "/repo",
            None,
            None,
            None,
            "r",
            "wf",
            None,
            None,
        );
        assert_eq!(ctx.working_dir(), std::path::Path::new("/my/work/dir"));
    }

    #[test]
    fn injected_variables_matches_get() {
        let ctx = WorktreeRunContext::new(
            "/work",
            "/repo",
            Some("wt-1".into()),
            Some("tk-1".into()),
            Some("r-1".into()),
            "run-1",
            "wf-1",
            None,
            None,
        );
        let map = ctx.injected_variables();
        assert_eq!(map.get(keys::REPO_PATH).map(String::as_str), Some("/repo"));
        assert_eq!(map.get(keys::WORKTREE_ID).map(String::as_str), Some("wt-1"));
        assert_eq!(map.get(keys::TICKET_ID).map(String::as_str), Some("tk-1"));
        assert_eq!(map.get(keys::REPO_ID).map(String::as_str), Some("r-1"));
    }

    #[test]
    fn run_id_and_workflow_name() {
        let ctx = WorktreeRunContext::new(
            "/work",
            "/repo",
            None,
            None,
            None,
            "run-xyz",
            "my-workflow",
            None,
            None,
        );
        assert_eq!(ctx.run_id(), "run-xyz");
        assert_eq!(ctx.workflow_name(), "my-workflow");
    }

    #[test]
    fn parent_run_id_none_by_default() {
        let ctx = make_ctx();
        assert!(ctx.parent_run_id().is_none());
    }

    #[test]
    fn parent_run_id_some() {
        let ctx = WorktreeRunContext::new(
            "/work",
            "/repo",
            None,
            None,
            None,
            "r",
            "wf",
            Some("parent-run-1".into()),
            None,
        );
        assert_eq!(ctx.parent_run_id(), Some("parent-run-1"));
    }

    #[test]
    fn shutdown_none_by_default() {
        let ctx = make_ctx();
        assert!(ctx.shutdown().is_none());
    }

    #[test]
    fn shutdown_some() {
        let flag = Arc::new(AtomicBool::new(false));
        let ctx = WorktreeRunContext::new(
            "/work",
            "/repo",
            None,
            None,
            None,
            "r",
            "wf",
            None,
            Some(Arc::clone(&flag)),
        );
        assert!(ctx.shutdown().is_some());
    }
}

#[cfg(test)]
mod worktree_layer_tests {
    use super::*;
    use runkon_flow::lookup::PipelineLayers;

    fn tree(script: Option<&str>) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".conductor/scripts")).unwrap();
        if let Some(s) = script {
            std::fs::write(dir.path().join(".conductor/scripts").join(s), "#!/bin/sh\n").unwrap();
        }
        dir
    }

    #[test]
    fn a_script_deleted_in_the_worktree_resolves_to_the_base_copy() {
        let checkout = tree(Some("x.sh"));
        let wt = tree(None);
        let base = tree(Some("x.sh"));
        let ctx = WorktreeRunContext::new(
            wt.path(),
            checkout.path().to_str().unwrap(),
            None,
            None,
            None,
            "r",
            "wf",
            None,
            None,
        )
        .with_fallback_roots(FallbackRoots::new([base.path()]).unwrap());
        // REPO_PATH stays the registered checkout.
        assert_eq!(
            ctx.get(keys::REPO_PATH).as_deref(),
            checkout.path().to_str()
        );
        assert_eq!(ctx.repo_path(), wt.path());
        let layers = PipelineLayers::new(ctx.working_dir(), ctx.repo_path(), ctx.fallback_roots());
        let roots: Vec<_> = layers.roots().into_iter().map(|(p, _)| p).collect();
        assert!(!roots.iter().any(|p| p == checkout.path()));
        assert!(roots
            .iter()
            .any(|p| p == &base.path().canonicalize().unwrap() || p == base.path()));
    }
}

#[cfg(test)]
mod pin_follower_tests {
    use super::*;
    use crate::pipeline::PinFollower;

    fn bare_ws(pin: Option<&str>) -> tempfile::TempDir {
        let ws = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(ws.path().join(".conductor")).unwrap();
        if let Some(v) = pin {
            std::fs::write(
                ws.path().join(".conductor/pipeline.toml"),
                format!("base = \"{v}\"\n"),
            )
            .unwrap();
        }
        ws
    }

    #[test]
    fn no_pin_means_no_roots_even_with_a_pin_follower() {
        let ws = bare_ws(None);
        let w = ws.path().to_str().unwrap();
        let ctx = WorktreeRunContext::new(w, w, None, None, None, "r", "wf", None, None)
            .with_pin_follower(Arc::new(PinFollower::new(
                ws.path(),
                ws.path(),
                "/no/db",
                "r",
                None,
            )));
        assert!(ctx.fallback_roots().is_empty());
    }

    #[test]
    fn a_pin_that_cannot_be_adopted_leaves_its_cause_for_the_miss_error() {
        let ws = bare_ws(Some("not a version!"));
        let w = ws.path().to_str().unwrap();
        let run_id = "r-pin-follower-error";
        let late = Arc::new(PinFollower::new(
            ws.path(),
            ws.path(),
            "/no/db",
            run_id,
            None,
        ));
        let ctx = WorktreeRunContext::new(w, w, None, None, None, run_id, "wf", None, None)
            .with_pin_follower(Arc::clone(&late));
        assert!(ctx.fallback_roots().is_empty());
        let cause = late.last_error().expect("a recorded cause");
        assert!(cause.contains("pin"), "{cause}");
        assert!(late
            .annotate_miss("not found")
            .ends_with(&format!("({cause})")));
        // The pin is removed: the stale cause no longer applies.
        std::fs::remove_file(crate::pipeline::pin_path(ws.path())).unwrap();
        assert!(ctx.fallback_roots().is_empty());
        assert_eq!(late.last_error(), None);
        assert_eq!(late.annotate_miss("not found"), "not found");
    }

    #[test]
    fn a_context_with_a_base_ignores_the_pin() {
        let ws = bare_ws(Some("7.1.6"));
        let base = tempfile::tempdir().unwrap();
        let w = ws.path().to_str().unwrap();
        let ctx = WorktreeRunContext::new(w, w, None, None, None, "r", "wf", None, None)
            .with_fallback_roots(FallbackRoots::new([base.path()]).unwrap());
        assert!(!ctx.fallback_roots().is_empty());
    }
}
