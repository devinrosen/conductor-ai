//! Shared runtime helpers for spawning agent runs.
//!
//! - [`conductor_headless`]: owns the `conductor agent run` argv shape
//!   (`SpawnHeadlessParams`, `build_headless_agent_args`).
//!   Lives here (not in `runkon-runtimes`) because the argv shape is conductor-CLI-specific.
//! - [`conductor_argv_builder`]: factory that creates the [`runkon_anthropic::ArgvBuilder`]
//!   closure wired into `ClaudeRuntimeOptions::argv_builder` at every conductor call site.

pub mod conductor_headless;

/// Default stall-detection threshold for agent JSONL streams.
///
/// If no output is received for this duration, the drain loop returns
/// `DrainOutcome::StalledOut` and the run is marked failed with reason
/// `"stall_timeout"`. Conservative (5 min) to avoid false positives from
/// legitimate long-running tool calls or prompt-cache writes.
pub const DEFAULT_STALL_THRESHOLD: std::time::Duration = std::time::Duration::from_secs(300);

/// Default host-enforced turn cap for workflow-driven Claude steps.
///
/// Applied to all workflow-driven Claude steps. Covers complex coding steps
/// (30–55 turns typical upper bound) with a 2× safety margin. Per-step
/// `max_turns:` override in the `.wf` file can raise or lower this.
pub const DEFAULT_MAX_TURNS: u32 = 100;

// Re-export conductor-CLI-specific argv builder from the local submodule.
pub use conductor_headless::{build_headless_agent_args, SpawnHeadlessParams};
pub use runkon_runtimes::tracker::{RunEventSink, RunTracker, RuntimeEvent, RuntimeEventSink};

/// Resolve the path to the `conductor` binary.
///
/// Looks for a sibling `conductor` next to the current executable first,
/// then falls back to the bare name (relying on `$PATH`).
pub fn resolve_conductor_bin() -> String {
    let resolved = std::env::current_exe()
        .ok()
        .and_then(|p| {
            let sibling = p.parent()?.join("conductor");
            sibling
                .exists()
                .then(|| sibling.to_string_lossy().into_owned())
        })
        .unwrap_or_else(|| "conductor".to_string());
    tracing::debug!("[conductor] resolved binary: {resolved}");
    resolved
}

/// Create the [`runkon_google::ArgvBuilder`] closure for GeminiRuntime.
///
/// Delegates to [`runkon_google::default_argv_builder`], which produces the
/// standard Gemini CLI invocation (`--output-format stream-json --prompt …`).
/// Conductor does not customise the Gemini argv — env overlay and binary path
/// are handled via `GeminiRuntimeOptions` at construction time.
pub fn conductor_gemini_argv_builder() -> runkon_google::ArgvBuilder {
    runkon_google::default_argv_builder()
}

/// Create the [`runkon_anthropic::ArgvBuilder`] closure that
/// translates a [`runkon_anthropic::ClaudeArgvRequest`] into
/// `conductor agent run` argv via [`build_headless_agent_args`].
///
/// Wire this into `ClaudeRuntimeOptions::argv_builder` at every conductor call site.
pub fn conductor_argv_builder() -> runkon_anthropic::ArgvBuilder {
    std::sync::Arc::new(|req: &runkon_anthropic::ClaudeArgvRequest<'_>| {
        let params = conductor_headless::SpawnHeadlessParams {
            run_id: req.run_id,
            working_dir: req.working_dir,
            prompt: req.prompt,
            resume_session_id: req.resume_session_id,
            model: req.model,
            extra_cli_args: req.extra_cli_args,
            permission_mode: req.permission_mode,
            plugin_dirs: req.plugin_dirs,
        };
        let (args, pf) = conductor_headless::build_headless_agent_args(&params)?;
        Ok((args, Some(pf)))
    })
}
