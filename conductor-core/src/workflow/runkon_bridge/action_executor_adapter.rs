use std::sync::{Arc, Mutex};

use runkon_flow::engine_error::EngineError;

use super::bridge_lock_err;
use super::turn_completion;
use runkon_runtimes::RuntimeResolver as _;

/// Wraps conductor-core's `ClaudeAgentExecutor` behind the runkon-flow
/// `ActionExecutor` trait.
///
/// The runkon-flow `ExecutionContext` does not carry `db_path`, so we store it
/// in the adapter and inject it when constructing the portable `ClaudeAgentContext`.
pub(crate) struct RkActionExecutorAdapter {
    config: crate::config::Config,
    conn: Arc<Mutex<rusqlite::Connection>>,
    db_path: std::path::PathBuf,
    /// Workflow-run-level runtime override. When `Some`, this is the runtime
    /// the host (e.g. the model picker) explicitly chose; the executor uses
    /// it instead of `agent_def.runtime`. When `None`, the adapter falls
    /// back to deriving a runtime from the step's model.
    runtime_override: Option<String>,
    /// For tests only: the binary the agent runtime runs instead of `conductor agent run`.
    /// `None` uses the sibling or installed `conductor`.
    agent_bin: Option<std::path::PathBuf>,
}

impl RkActionExecutorAdapter {
    pub(crate) fn new(
        config: crate::config::Config,
        conn: Arc<Mutex<rusqlite::Connection>>,
        db_path: std::path::PathBuf,
        runtime_override: Option<String>,
    ) -> Self {
        Self {
            config,
            conn,
            db_path,
            runtime_override,
            agent_bin: None,
        }
    }

    /// Run `agent_bin` as the agent instead of `conductor` (tests only).
    pub(crate) fn with_agent_bin(mut self, agent_bin: Option<std::path::PathBuf>) -> Self {
        self.agent_bin = agent_bin;
        self
    }
}

/// Walk `runtimes` for the first non-built-in entry whose `supported_models`
/// contains `model`. Used to route a model name to the runtime that owns it
/// when the host did not pass an explicit runtime selection (e.g. CLI workflow
/// runs that only specify `--model`). Returns `None` when no match is found
/// or `model` is `None`.
///
/// Iterates in `BTreeMap`-style sorted name order for determinism so that two
/// runtimes claiming the same model resolve consistently across invocations.
pub(super) fn derive_runtime_from_model(
    model: Option<&str>,
    runtimes: &std::collections::HashMap<String, runkon_runtimes::config::RuntimeConfig>,
) -> Option<String> {
    let m = model?;
    let mut names: Vec<&String> = runtimes.keys().filter(|n| n.as_str() != "claude").collect();
    names.sort();
    for name in names {
        if let Some(rt) = runtimes.get(name) {
            if rt.supported_models.iter().any(|s| s == m) {
                return Some(name.clone());
            }
        }
    }
    None
}

/// Whether agent step `agent` may push to GitHub (#4786). A `pipeline.toml` that can't be read
/// refuses, with a warning.
fn agent_push(agent: &str, repo_path: &str) -> crate::pipeline::AgentPush {
    crate::pipeline::resolve_agent_push(Some(agent), std::path::Path::new(repo_path))
        .unwrap_or_else(|e| {
            tracing::warn!("step '{agent}': {e}; refusing the agent's pushes to GitHub");
            crate::pipeline::AgentPush::Refused
        })
}

/// Log whether agent step `agent` may push, and the remotes of `working_dir` that the refusal
/// doesn't cover.
fn log_agent_push(agent: &str, push: crate::pipeline::AgentPush, working_dir: &std::path::Path) {
    tracing::info!("step '{agent}': push to GitHub: {}", push.describe());
    if push == crate::pipeline::AgentPush::Refused {
        let env = crate::pipeline::process_push_env(push);
        for remote in crate::pipeline::unrefused_remotes(working_dir, &env) {
            tracing::warn!(
                "step '{agent}': remote '{remote}' has a push address of its own that points to a \
                 server; a push to it isn't refused"
            );
        }
    }
}

impl RkActionExecutorAdapter {
    /// The model agent step `params.name` runs on (#3646): the run-level model
    /// (`params.model`), else the user's `[repos.<slug>.models]` entry (the slug found from the
    /// context's repo id), else the `[models]` entry of `.conductor/pipeline.toml` (worktree,
    /// else repo, read live). `None` leaves the brief's `model:` frontmatter to decide. An
    /// invalid `pipeline.toml` fails the step.
    pub(crate) fn step_model(
        &self,
        ctx: &dyn runkon_flow::traits::run_context::RunContext,
        params: &runkon_flow::traits::action_executor::ActionParams,
    ) -> Result<Option<String>, EngineError> {
        let agent = &params.name;
        if let Some(model) = params.model.as_deref() {
            return Ok(Some(model.to_string()));
        }
        // The user's per-repo tables are the only reason to look the slug up: with none
        // configured, don't touch the connection.
        let slug = if self.config.repos.is_empty() {
            None
        } else {
            self.repo_slug_from_ctx(ctx, agent, "model overrides")?
        };
        let user = crate::pipeline::user_model_overrides(&self.config, slug.as_deref());
        let repo_path = ctx
            .get(crate::workflow::engine_keys::REPO_PATH)
            .unwrap_or_default();
        let step = crate::pipeline::resolve_step_model(
            user,
            ctx.working_dir(),
            std::path::Path::new(&repo_path),
            agent,
        )
        .map_err(|e| {
            EngineError::Workflow(format!("step '{agent}': cannot read model overrides: {e}"))
        })?;
        if let (Some(model), Some(source)) = (step.model.as_deref(), step.source) {
            tracing::info!(
                "step '{agent}': model {model} from the [models] override in {}",
                source.as_str()
            );
        }
        Ok(step.model)
    }

    /// The environment agent step `params.name` adds for its prompt-cache lifetime (#3730):
    /// `FORCE_PROMPT_CACHING_5M=1` when [`crate::pipeline::resolve_step_cache_ttl`] picks five
    /// minutes, nothing for one hour. Any error (an agent that can't be loaded, an unreadable
    /// brief, an invalid `pipeline.toml`) warns and keeps one hour, Claude Code's default: the
    /// cache price never fails a step.
    fn step_cache_env(
        &self,
        ctx: &dyn runkon_flow::traits::run_context::RunContext,
        params: &runkon_flow::traits::action_executor::ActionParams,
        agent_def: Option<&runkon_runtimes::agent_def::AgentDef>,
        repo_path: &str,
        config_dir: &runkon_flow_executors::ConfigDir,
    ) -> std::collections::HashMap<String, String> {
        let agent = &params.name;
        let Some(agent_def) = agent_def else {
            return std::collections::HashMap::new();
        };
        let working_dir = ctx.working_dir();
        let user_switch = self.user_short_agent_cache(ctx, agent);
        // `AgentDef` doesn't carry the brief's path, so the brief is found again here.
        let brief = match runkon_flow_executors::agent_loader::find_agent(
            &working_dir.to_string_lossy(),
            repo_path,
            agent,
            Some(ctx.workflow_name()),
            config_dir,
            ctx.fallback_roots(),
            &params.plugin_dirs,
        ) {
            Ok(Some(brief)) => brief,
            Ok(None) => {
                tracing::warn!("step '{agent}': no brief found for its cache_ttl, keeping 1h");
                return std::collections::HashMap::new();
            }
            Err(e) => {
                tracing::warn!(
                    "step '{agent}': cannot find the brief for its cache_ttl, keeping 1h: {e}"
                );
                return std::collections::HashMap::new();
            }
        };
        match crate::pipeline::resolve_step_cache_ttl(
            user_switch,
            working_dir,
            std::path::Path::new(repo_path),
            agent,
            Some(brief.as_path()),
            agent_def.role.clone(),
        ) {
            Ok(step) => {
                tracing::info!(
                    "step '{agent}': prompt cache {} ({})",
                    step.ttl.as_str(),
                    step.source.describe()
                );
                crate::pipeline::cache_ttl_env(step.ttl)
                    .into_iter()
                    .collect()
            }
            Err(e) => {
                tracing::warn!(
                    "step '{agent}': cannot resolve the prompt-cache lifetime, keeping 1h: {e}"
                );
                std::collections::HashMap::new()
            }
        }
    }

    /// The slug of the repo in the context's `REPO_ID`, for the user's per-repo settings.
    /// `Ok(None)` when there is no repo id or the lookup fails (warned, naming `what` it was
    /// for). A poisoned database lock is an `Err`: each caller decides whether it fails the step.
    fn repo_slug_from_ctx(
        &self,
        ctx: &dyn runkon_flow::traits::run_context::RunContext,
        agent: &str,
        what: &str,
    ) -> Result<Option<String>, EngineError> {
        let Some(id) = ctx
            .get(crate::workflow::engine_keys::REPO_ID)
            .filter(|id| !id.is_empty())
        else {
            return Ok(None);
        };
        let conn = self.conn.lock().map_err(bridge_lock_err)?;
        Ok(crate::pipeline::repo_slug_for_id(&conn, &self.config, &id)
            .map_err(|e| {
                tracing::warn!("step '{agent}': cannot look up repo {id} for {what}: {e}");
            })
            .ok())
    }

    /// The user's `[repos.<slug>] short_agent_cache` for the context's repo, when set. The slug
    /// is looked up only when some repo in `~/.conductor/config.toml` sets it.
    fn user_short_agent_cache(
        &self,
        ctx: &dyn runkon_flow::traits::run_context::RunContext,
        agent: &str,
    ) -> Option<bool> {
        if !self
            .config
            .repos
            .values()
            .any(|r| r.short_agent_cache.is_some())
        {
            return None;
        }
        let slug = self
            .repo_slug_from_ctx(ctx, agent, "the prompt-cache switch")
            .unwrap_or_else(|e| {
                tracing::warn!("step '{agent}': {e}; keeping the default prompt-cache lifetime");
                None
            })?;
        self.config.repos.get(&slug)?.short_agent_cache
    }
}

impl runkon_flow::traits::action_executor::ActionExecutor for RkActionExecutorAdapter {
    fn name(&self) -> &str {
        "__rk_claude_agent__"
    }

    fn execute(
        &self,
        ctx: &dyn runkon_flow::traits::run_context::RunContext,
        info: &runkon_flow::traits::action_executor::StepInfo,
        params: &runkon_flow::traits::action_executor::ActionParams,
    ) -> Result<runkon_flow::traits::action_executor::ActionOutput, EngineError> {
        // ClaudeAgentExecutor needs a pre-created agent_runs row ID as `run_id` so
        // it can track the subprocess. The step↔run link (child_run_id on the step
        // row) is written here — before execution starts — so the TUI can show live
        // agent output while the step is in flight. The engine also sets child_run_id
        // post-execution via ActionOutput, which is a no-op thanks to COALESCE.
        //
        // The step's model is decided once, before the row is created, so
        // `agent_runs.model` holds it from the start.
        let model = self.step_model(ctx, params)?;
        let child_run_id = {
            let conn = self.conn.lock().map_err(bridge_lock_err)?;
            let agent_mgr = crate::agent::AgentManager::new(&conn);
            let child_run = agent_mgr
                .create_child_run(
                    ctx.get(crate::workflow::engine_keys::WORKTREE_ID)
                        .as_deref(),
                    &format!("Workflow step: {}", params.name),
                    model.as_deref(),
                    ctx.parent_run_id().unwrap_or(""),
                    params.as_identity.as_deref(),
                )
                .map_err(|e| {
                    EngineError::Workflow(format!(
                        "step '{}': failed to create child agent run: {e}",
                        params.name
                    ))
                })?;

            if !info.step_id.is_empty() {
                // Best-effort pre-execution link so the TUI can show live agent output
                // while the step is running. The ActionOutput written by the executor
                // after execution completes is the authoritative source of child_run_id.
                if let Err(e) =
                    crate::workflow::update_step_child_run_id(&conn, &info.step_id, &child_run.id)
                {
                    tracing::warn!(
                        "step '{}' (step_id={}): failed to link child_run_id {}: {e}",
                        params.name,
                        info.step_id,
                        child_run.id,
                    );
                }
            }

            child_run.id
        };

        let result = self.run_attempt(ctx, info, params, model, child_run_id.clone());
        // A stop at the turn limit (#4089): record it with the worktree's state, and what changed
        // since the stop before it of the same step occurrence. Best-effort.
        if let Err(e) = &result {
            if let Some(runkon_flow::types::StepFailureCause::TurnLimit { turns, limit }) =
                e.failure_cause()
            {
                self.note_turn_limit_stop(ctx, info, params, *turns, *limit);
            }
        }

        // A Claude run stopped before its result (turn limit, usage limit, cancel) has no
        // cost from a result: take its part of the session's `cost-state` from the
        // transcript (#4541). Best-effort, waits a few seconds at most, and leaves `result`
        // alone, so how the step ends is unchanged.
        let claude_dir = crate::session::launch::claude_dir(&self.config);
        crate::session::stopped_cost::fill_stopped_run_cost(
            &self.conn,
            &child_run_id,
            &params.name,
            ctx.working_dir(),
            claude_dir.as_deref(),
            crate::session::stopped_cost::STOPPED_COST_WAIT,
        );

        // Add this attempt's usage onto the step row on every exit path: a failed or
        // stopped attempt still cost tokens. Runs after `persist_corrected_run_metrics`
        // (inside `run_attempt`) and the stopped-run fill above, so the agent run row
        // holds the correction totals or the transcript's.
        record_step_usage(&self.conn, &info.step_id, &params.name, &child_run_id);
        result
    }

    fn definition_exists(
        &self,
        ctx: &dyn runkon_flow::traits::run_context::RunContext,
        name: &str,
        plugin_dirs: &[String],
    ) -> Result<bool, EngineError> {
        super::agent_definition_exists(ctx, name, plugin_dirs)
    }
}

impl RkActionExecutorAdapter {
    /// The name the step's rows have: read from its row, which for a path agent differs from
    /// `params.name`; `params.name` when the row can't be read.
    fn step_row_name(
        &self,
        info: &runkon_flow::traits::action_executor::StepInfo,
        params: &runkon_flow::traits::action_executor::ActionParams,
        conn: &rusqlite::Connection,
    ) -> String {
        if info.step_id.is_empty() {
            return params.name.clone();
        }
        match crate::workflow::get_step_by_id(conn, &info.step_id) {
            Ok(Some(step)) => step.step_name,
            Ok(None) => params.name.clone(),
            Err(e) => {
                tracing::warn!("step '{}': cannot read its row: {e}", params.name);
                params.name.clone()
            }
        }
    }

    /// The turn limit given to this step of this run with `--max-turns` (#4089), when it has one.
    /// A failed read is logged and gives none, so the usual limit applies.
    fn given_max_turns(
        &self,
        ctx: &dyn runkon_flow::traits::run_context::RunContext,
        info: &runkon_flow::traits::action_executor::StepInfo,
        params: &runkon_flow::traits::action_executor::ActionParams,
    ) -> Option<u32> {
        let given = with_conn_best_effort(
            &self.conn,
            &params.name,
            "read the turn limit given to the step",
            |conn| {
                let step = self.step_row_name(info, params, conn);
                crate::workflow::turn_limit::step_turn_limit(conn, ctx.run_id(), &step)
            },
        )
        .flatten();
        if let Some(n) = given {
            tracing::info!(
                "step '{}': a turn limit of {n} given with --max-turns",
                params.name
            );
        }
        given
    }

    /// Record that this attempt stopped at its turn limit (#4089), with the worktree's state.
    fn note_turn_limit_stop(
        &self,
        ctx: &dyn runkon_flow::traits::run_context::RunContext,
        info: &runkon_flow::traits::action_executor::StepInfo,
        params: &runkon_flow::traits::action_executor::ActionParams,
        turns: u32,
        limit: u32,
    ) {
        if info.step_id.is_empty() {
            return;
        }
        let working_dir = ctx.working_dir().to_path_buf();
        // Read before the lock: `git add` of a big worktree can take a while.
        let tree = crate::workflow::turn_limit::worktree_tree(&working_dir);
        with_conn_best_effort(
            &self.conn,
            &params.name,
            "record its stop at the turn limit",
            |conn| {
                crate::workflow::turn_limit::note_stop(
                    conn,
                    &info.step_id,
                    &working_dir,
                    tree,
                    turns,
                    limit,
                    chrono::Utc::now(),
                )
            },
        );
    }

    /// The watch for the stuck signs of this attempt (#4090), or `None` when none applies: a dry
    /// run, an agent not meant to change files (`can_commit` false) or one that isn't Claude's
    /// (only Claude's log is read), `[agents] stuck_no_change_turns = 0`, or a step row or log
    /// path that can't be had.
    fn stuck_watch(
        &self,
        ctx: &dyn runkon_flow::traits::run_context::RunContext,
        info: &runkon_flow::traits::action_executor::StepInfo,
        params: &runkon_flow::traits::action_executor::ActionParams,
        agent_def: Option<&runkon_runtimes::agent_def::AgentDef>,
        runtime_override: Option<&str>,
        child_run_id: &str,
    ) -> Option<crate::workflow::stuck_signs::StuckWatch> {
        let agent_def = agent_def?;
        let runtime = runtime_override.unwrap_or(agent_def.runtime.as_str());
        if params.dry_run || info.step_id.is_empty() || runtime != "claude" {
            return None;
        }
        // Checked before the step row is read: most steps have no watch.
        crate::workflow::stuck_signs::NoChangeWatch::for_step(
            agent_def.can_commit,
            &self.config.agents,
        )?;
        let step = with_conn_best_effort(
            &self.conn,
            &params.name,
            "read its row for the stuck signs",
            |conn| crate::workflow::get_step_by_id(conn, &info.step_id),
        )
        .flatten()?;
        let log_path = crate::config::agent_log_path(child_run_id).ok()?;
        crate::workflow::stuck_signs::StuckWatch::for_step(
            agent_def.can_commit,
            &self.config.agents,
            crate::workflow::stuck_signs::StepOccurrence {
                workflow_run_id: step.workflow_run_id,
                step_id: step.id,
                step_name: step.step_name,
                iteration: step.iteration,
            },
            child_run_id,
            log_path,
            ctx.working_dir().to_path_buf(),
        )
    }

    /// Run one agent attempt against the pre-created `child_run_id` agent run. `model` is the
    /// step's model from [`RkActionExecutorAdapter::step_model`], used in place of `params.model`.
    fn run_attempt(
        &self,
        ctx: &dyn runkon_flow::traits::run_context::RunContext,
        info: &runkon_flow::traits::action_executor::StepInfo,
        params: &runkon_flow::traits::action_executor::ActionParams,
        model: Option<String>,
        child_run_id: String,
    ) -> Result<runkon_flow::traits::action_executor::ActionOutput, EngineError> {
        // For the unfinished-turn check (#3177): the agent definition (for
        // `can_commit` and the resume request) and whether the tree was clean
        // before the step, so a dirty tree inherited from earlier is not blamed
        // on the agent. A load error is left for `inner.execute` to report. The
        // definition's role also feeds the step's prompt-cache lifetime (#3730).
        let working_dir = ctx.working_dir().to_path_buf();
        let config_dir = super::conductor_config_dir();
        let repo_path = ctx
            .get(crate::workflow::engine_keys::REPO_PATH)
            .unwrap_or_default();
        let agent_def = runkon_flow_executors::agent_loader::load_agent(
            &working_dir.to_string_lossy(),
            &repo_path,
            &params.name,
            Some(ctx.workflow_name()),
            &config_dir,
            ctx.fallback_roots(),
            &params.plugin_dirs,
            self.config.general.default_runtime.as_deref(),
        )
        .map_err(|e| {
            tracing::warn!(
                "step '{}': cannot load agent for the unfinished-turn check, skipping it: {e}",
                params.name
            );
        })
        .ok();
        let cache_env =
            self.step_cache_env(ctx, params, agent_def.as_ref(), &repo_path, &config_dir);

        let push = agent_push(&params.name, &repo_path);

        // Build per-step RuntimeOptions — max_turns is step-level so the resolver is fresh per call.
        // `env` reaches the `conductor agent run` subprocess and through it every `claude` turn,
        // including resumes.
        let options = runkon_runtimes::RuntimeOptions {
            binary_path: self
                .agent_bin
                .clone()
                .unwrap_or_else(|| crate::agent_runtime::resolve_conductor_bin().into()),
            env: crate::workflow::step_env::agent_step_env(cache_env, ctx.run_id(), &params.name),
            log_path_for_run: std::sync::Arc::new(|run_id: &str| {
                crate::config::agent_log_path(run_id)
                    .unwrap_or_else(|_| std::env::temp_dir().join(format!("{run_id}.log")))
            }),
            workspace_root: self.config.general.workspace_root.clone(),
            stall_threshold: Some(self.config.agents.stall_threshold()),
            // A limit given to this step of this run with `--max-turns` (#4089) comes first, then
            // the step's `max_turns` in the `.wf` file, then the config.
            max_turns: crate::workflow::turn_limit::effective_max_turns(
                self.given_max_turns(ctx, info, params),
                params
                    .extensions
                    .get::<runkon_flow::extensions::ClaudeActionParams>()
                    .and_then(|p| p.max_turns),
                &self.config.agents,
            ),
        };
        let resolver = std::sync::Arc::new(crate::runtime::adapter::ConductorRuntimeResolver {
            permission_mode: self
                .config
                .general
                .agent_permission_mode
                .to_runtime_permission_mode(),
            runtimes: self.config.runtimes.clone(),
            options,
            push,
        });

        let host = crate::runtime::adapter::SqliteHostAdapter::new(self.db_path.clone())
            .map_err(|e| EngineError::Workflow(e.to_string()))?;

        // Resolve the runtime the executor should use:
        //   1. The workflow-run-level explicit override (set by the host when
        //      e.g. the model picker chose a non-default runtime).
        //   2. Derived from the requested model — first non-built-in runtime
        //      whose `supported_models` contains it.
        //   3. `None` → executor falls back to `agent_def.runtime` from the
        //      agent file's frontmatter (or the host's `default_runtime`).
        let runtime_override = self
            .runtime_override
            .clone()
            .or_else(|| derive_runtime_from_model(model.as_deref(), &self.config.runtimes));

        // `conductor agent run` logs this itself, in the agent's log.
        let runtime = runtime_override
            .as_deref()
            .or(agent_def.as_ref().map(|d| d.runtime.as_str()));
        if runtime.is_some_and(|r| r != "claude") {
            log_agent_push(&params.name, push, &working_dir);
        }

        // `create_child_run` hardcodes `runtime = "claude"` at row creation
        // (it has no way to know the eventual resolution). Patch the row now
        // that we've resolved it, so the DB reflects the runtime that will
        // actually launch the subprocess.
        if let Some(rt) = runtime_override.as_deref() {
            let conn = self.conn.lock().map_err(bridge_lock_err)?;
            let agent_mgr = crate::agent::AgentManager::new(&conn);
            if let Err(e) = agent_mgr.update_run_runtime(&child_run_id, rt) {
                tracing::warn!(
                    "step '{}': failed to update agent_runs.runtime to '{}': {e}",
                    params.name,
                    rt,
                );
            }
        }

        // The stuck signs of a step meant to change files (#4090): they only warn.
        let stuck_watch = self.stuck_watch(
            ctx,
            info,
            params,
            agent_def.as_ref(),
            runtime_override.as_deref(),
            &child_run_id,
        );
        let host_adapter = std::sync::Arc::new(match stuck_watch {
            Some(watch) => host.with_stuck_watch(
                watch,
                Some(crate::workflow::stuck_signs::StuckNotify {
                    config: self.config.clone(),
                    db_path: self.db_path.clone(),
                }),
            ),
            None => host,
        });

        let tree_clean_before = !params.dry_run
            && agent_def.as_ref().is_some_and(|d| d.can_commit)
            && turn_completion::tracked_changes(&working_dir).is_some_and(|f| f.is_empty());
        let resume_resolver = resolver.clone();
        let resume_host = host_adapter.clone();
        let resume_runtime = runtime_override.clone();

        let agent_ctx = runkon_anthropic::claude_agent::ClaudeAgentContext {
            run_id: child_run_id.clone(),
            working_dir: ctx.working_dir().to_path_buf(),
            repo_path: ctx
                .get(crate::workflow::engine_keys::REPO_PATH)
                .unwrap_or_default(),
            step_timeout: info.step_timeout,
            shutdown: ctx.shutdown().cloned(),
            model: model.clone(),
            bot_name: params.as_identity.clone(),
            plugin_dirs: params.plugin_dirs.clone(),
            workflow_name: ctx.workflow_name().to_string(),
            tracker: host_adapter.clone() as std::sync::Arc<dyn runkon_runtimes::RunTracker>,
            // Passes the agent's tool calls on to the engine, which may give the step's pool
            // place back while they run long (`[queue] give_back_slot_after`, #4152).
            event_sink: runkon_flow_executors::with_tool_call_reporter(
                host_adapter as std::sync::Arc<dyn runkon_runtimes::RunEventSink>,
                &params.extensions,
            ),
            runtimes: self.config.runtimes.clone(),
            default_runtime: self.config.general.default_runtime.clone(),
            runtime_override,
            config_dir: config_dir.clone(),
            fallback_roots: ctx.fallback_roots().clone(),
        };
        let schema_arc = params
            .extensions
            .get::<crate::schema_config::OutputSchema>();
        // A failed earlier attempt of this step occurrence (resume): runkon reuses
        // or corrects its output instead of re-running the agent.
        let prior_run_id = params
            .extensions
            .get::<runkon_flow::extensions::PriorStepAttempt>()
            .map(|p| p.child_run_id.clone());
        let agent_params = runkon_anthropic::claude_agent::ClaudeAgentParams {
            name: &params.name,
            inputs: &params.inputs,
            snippet_refs: &params.snippets,
            dry_run: params.dry_run,
            retry_error: params.retry_error.as_deref(),
            schema: schema_arc.as_deref(),
            prior_run_id: prior_run_id.as_deref(),
        };

        let inner = runkon_anthropic::claude_agent::ClaudeAgentExecutor::new(
            resolver,
            None, // Always use runtime resolver; API key path bypasses runtime selection
        );
        // `EngineError::from` keeps a stop at the turn limit as `StepFailed` with its cause, so
        // runkon stores the cause and retries the stop at most once in a row (#4089); every other
        // failure is `EngineError::Workflow` with its text, as before.
        let mut output = inner
            .execute(&agent_ctx, &agent_params)
            .map_err(EngineError::from)?;
        // Output reused from the earlier attempt with no correction: nothing ran on
        // `child_run_id`, and the earlier run already finished its turn (only its
        // output failed validation), so the unfinished-turn check is skipped.
        let recovered_from = recovered_without_correction(&output.metadata);
        let agent_def = agent_def.filter(|_| recovered_from.is_none());
        if let Some(agent_def) = agent_def {
            let log_path = crate::config::agent_log_path(&child_run_id)
                .unwrap_or_else(|_| std::env::temp_dir().join(format!("{child_run_id}.log")));
            let schema = schema_arc.as_deref();
            // The finish-turn resume reports its errors as text, so a stop at the turn limit
            // during it stays an ordinary failure, without the cause.
            turn_completion::finish_unfinished_turn(
                &params.name,
                &mut output,
                schema,
                || turn_completion::assess(&log_path, &working_dir, tree_clean_before),
                || {
                    // The session and the cost it last reported come from the same place:
                    // the log's last `result` (correction resumes append to it), else the
                    // row, which still holds the last attempt's metrics here.
                    let session = crate::agent::log_parsing::read_log_result(&log_path)
                        .and_then(|r| {
                            r.session_id.map(|id| turn_completion::ResumableSession {
                                id,
                                cost_usd: r.cost_usd,
                            })
                        })
                        .or_else(|| {
                            with_conn_best_effort(
                                &self.conn,
                                &params.name,
                                &format!("look up session for run {child_run_id}"),
                                |conn| {
                                    Ok(crate::agent::AgentManager::new(conn)
                                        .get_run(&child_run_id)?
                                        .and_then(|r| {
                                            r.session_id.map(|id| {
                                                turn_completion::ResumableSession {
                                                    id,
                                                    cost_usd: r.cost_usd,
                                                }
                                            })
                                        }))
                                },
                            )
                            .flatten()
                        })?;
                    // A session a human took over interactively (#3163) must not be
                    // resumed headless: `None` makes the step report its unfinished turn.
                    let id = headless_resumable_session(
                        &self.conn,
                        &params.name,
                        &child_run_id,
                        Some(session.id),
                    )?;
                    Some(turn_completion::ResumableSession {
                        id,
                        cost_usd: session.cost_usd,
                    })
                },
                |prompt, session_id| {
                    let effective_runtime = resume_runtime
                        .clone()
                        .unwrap_or_else(|| agent_def.runtime.clone());
                    let runtime = resume_resolver.resolve(&effective_runtime).map_err(|e| {
                        format!("failed to resolve runtime '{effective_runtime}': {e}")
                    })?;
                    let request = build_resume_request(ResumeRequestParts {
                        run_id: &child_run_id,
                        effective_runtime,
                        agent_def: &agent_def,
                        prompt,
                        working_dir: &working_dir,
                        model: model.as_deref(),
                        params,
                        session_id,
                        host: &resume_host,
                    });
                    runkon_flow_executors::correction::run_agent_with_output_correction(
                        &*runtime,
                        request,
                        ctx.shutdown(),
                        info.step_timeout,
                        schema,
                    )
                    .map_err(String::from)
                },
            )?;
        }
        if output
            .metadata
            .contains_key(runkon_flow::constants::metadata_keys::OUTPUT_CORRECTION_ATTEMPTS)
            || output
                .metadata
                .contains_key(turn_completion::FINISH_TURN_ATTEMPTS)
        {
            // Runkon merged the metrics across correction (and finish-turn) attempts: the
            // cost counts a session once, and turns, duration and tokens are summed per
            // attempt. The row only holds the final attempt's, so write them back
            // (best-effort).
            with_conn_best_effort(
                &self.conn,
                &params.name,
                &format!("persist corrected run metrics for run {child_run_id}"),
                |conn| persist_corrected_run_metrics(conn, &child_run_id, &output.metadata),
            );
        }
        output.child_run_id = Some(match recovered_from {
            Some(prior) => {
                // Close the pre-created row runkon never used (best-effort).
                with_conn_best_effort(
                    &self.conn,
                    &params.name,
                    &format!("close recovered run {child_run_id}"),
                    |conn| finalize_recovered_run(conn, &child_run_id, &prior),
                );
                prior
            }
            None => child_run_id,
        });
        Ok(output)
    }
}

struct ResumeRequestParts<'a> {
    run_id: &'a str,
    effective_runtime: String,
    agent_def: &'a runkon_runtimes::agent_def::AgentDef,
    prompt: &'a str,
    working_dir: &'a std::path::Path,
    /// The step's model (see [`RkActionExecutorAdapter::step_model`]), not `params.model`.
    model: Option<&'a str>,
    params: &'a runkon_flow::traits::action_executor::ActionParams,
    session_id: &'a str,
    host: &'a Arc<crate::runtime::adapter::SqliteHostAdapter>,
}

/// Build the `RuntimeRequest` for resuming a finished run's session. The
/// first-run request is built inside `ClaudeAgentExecutor` (runkon-anthropic),
/// so the conductor-side pieces — `--bot-name`, plugin dirs, tracker and event
/// sink — are kept together here; keep them in step with that executor.
fn build_resume_request(p: ResumeRequestParts<'_>) -> runkon_runtimes::RuntimeRequest {
    let extra_cli_args = match &p.params.as_identity {
        Some(name) => vec![(
            std::borrow::Cow::Borrowed("--bot-name"),
            std::borrow::Cow::Owned(name.clone()),
        )],
        None => vec![],
    };
    runkon_runtimes::RuntimeRequest {
        run_id: p.run_id.to_string(),
        effective_runtime: p.effective_runtime,
        agent_def: p.agent_def.clone(),
        prompt: p.prompt.to_string(),
        working_dir: p.working_dir.to_path_buf(),
        model: p.model.map(str::to_string),
        extra_cli_args,
        plugin_dirs: p.params.plugin_dirs.clone(),
        resume_session_id: Some(p.session_id.to_string()),
        tracker: p.host.clone() as Arc<dyn runkon_runtimes::RunTracker>,
        // The resume runs inside the same step, so its tool calls count too (#4152).
        event_sink: runkon_flow_executors::with_tool_call_reporter(
            p.host.clone() as Arc<dyn runkon_runtimes::RunEventSink>,
            &p.params.extensions,
        ),
    }
}

/// `session` when the finish-turn path may resume it headless: `None` when there is no session,
/// a human took it over interactively (#3163), or ownership can't be determined (a `None`
/// makes the step report its unfinished turn rather than resume blindly).
fn headless_resumable_session(
    conn: &std::sync::Mutex<rusqlite::Connection>,
    step: &str,
    child_run_id: &str,
    session: Option<String>,
) -> Option<String> {
    let sid = session?;
    let resumable = with_conn_best_effort(
        conn,
        step,
        &format!("check session ownership for run {child_run_id}"),
        |conn| crate::session::takeover::resumable_session_id(conn, Some(&sid)),
    )?;
    if resumable.is_none() {
        tracing::warn!(
            "step '{step}': session {sid} was taken over interactively; not resuming it to finish the turn"
        );
    }
    resumable
}

/// The prior run id when runkon reused its output as-is. With a correction the
/// session was resumed under the new run, so the new row holds the work.
fn recovered_without_correction(
    metadata: &std::collections::HashMap<String, String>,
) -> Option<String> {
    use runkon_flow::constants::metadata_keys as k;
    if metadata.contains_key(k::OUTPUT_CORRECTION_ATTEMPTS) {
        return None;
    }
    metadata.get(k::OUTPUT_RECOVERED_FROM_RUN).cloned()
}

/// Mark the never-used pre-created run completed, pointing at the run whose
/// log holds the output.
fn finalize_recovered_run(
    conn: &rusqlite::Connection,
    child_run_id: &str,
    prior_run_id: &str,
) -> crate::error::Result<()> {
    crate::agent::AgentManager::new(conn).update_run_completed_if_running(
        child_run_id,
        &format!("output recovered from run {prior_run_id}"),
    )
}

/// Write the metrics runkon merged across output-correction attempts onto the
/// step's `agent_runs` row: each session's cost once, the per-attempt metrics
/// summed. Missing or unparseable keys leave that column as is.
fn persist_corrected_run_metrics(
    conn: &rusqlite::Connection,
    run_id: &str,
    metadata: &std::collections::HashMap<String, String>,
) -> crate::error::Result<()> {
    use runkon_flow::constants::metadata_keys as k;
    fn get<T: std::str::FromStr>(
        m: &std::collections::HashMap<String, String>,
        key: &str,
    ) -> Option<T> {
        m.get(key).and_then(|v| v.parse().ok())
    }
    let metrics = crate::agent::RunMetrics {
        cost_usd: get(metadata, k::COST_USD),
        num_turns: get(metadata, k::NUM_TURNS),
        duration_ms: get(metadata, k::DURATION_MS),
        input_tokens: get(metadata, k::INPUT_TOKENS),
        output_tokens: get(metadata, k::OUTPUT_TOKENS),
        cache_read_input_tokens: get(metadata, k::CACHE_READ_INPUT_TOKENS),
        cache_creation_input_tokens: get(metadata, k::CACHE_CREATION_INPUT_TOKENS),
    };
    crate::agent::AgentManager::new(conn).set_run_metrics(run_id, &metrics)
}

/// Add an agent run's usage onto its step row. Best-effort: a DB error or poisoned
/// lock is logged, never propagated. Does nothing when `step_id` is empty.
fn record_step_usage(
    conn: &Mutex<rusqlite::Connection>,
    step_id: &str,
    step_name: &str,
    child_run_id: &str,
) {
    if step_id.is_empty() {
        return;
    }
    with_conn_best_effort(
        conn,
        step_name,
        &format!("add usage of run {child_run_id} to step {step_id}"),
        |conn| crate::workflow::add_step_metrics_from_agent_run(conn, step_id, child_run_id),
    );
}

/// Run a best-effort DB operation: a DB error or poisoned lock is logged with
/// the step name and `what`, never propagated. Returns the closure's value, or
/// `None` after the warning.
fn with_conn_best_effort<T>(
    conn: &Mutex<rusqlite::Connection>,
    step: &str,
    what: &str,
    f: impl FnOnce(&rusqlite::Connection) -> crate::error::Result<T>,
) -> Option<T> {
    match conn.lock() {
        Ok(conn) => match f(&conn) {
            Ok(v) => Some(v),
            Err(e) => {
                tracing::warn!("step '{step}': failed to {what}: {e}");
                None
            }
        },
        Err(e) => {
            tracing::warn!("step '{step}': db lock poisoned, cannot {what}: {e}");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        derive_runtime_from_model, headless_resumable_session, persist_corrected_run_metrics,
        record_step_usage,
    };
    use super::{finalize_recovered_run, recovered_without_correction};
    use runkon_runtimes::config::RuntimeConfig;
    use std::collections::HashMap;

    #[test]
    fn recovery_without_correction_is_detected() {
        let mut md = HashMap::new();
        assert_eq!(recovered_without_correction(&md), None);
        md.insert("output_recovered_from_run".into(), "prior".into());
        assert_eq!(recovered_without_correction(&md).as_deref(), Some("prior"));
        md.insert("output_correction_attempts".into(), "1".into());
        assert_eq!(recovered_without_correction(&md), None);
    }

    #[test]
    fn finalize_recovered_run_completes_the_unused_row() {
        let conn = crate::test_helpers::setup_db();
        let mgr = crate::agent::AgentManager::new(&conn);
        let run = mgr.create_run(Some("w1"), "task", None).unwrap();
        finalize_recovered_run(&conn, &run.id, "prior-run").unwrap();
        let row = mgr.get_run(&run.id).unwrap().unwrap();
        assert_eq!(row.status.to_string(), "completed");
        assert_eq!(
            row.result_text.as_deref(),
            Some("output recovered from run prior-run")
        );
    }

    fn rt(models: &[&str]) -> RuntimeConfig {
        RuntimeConfig {
            runtime_type: Some("claude".into()),
            supported_models: models.iter().map(|s| s.to_string()).collect(),
            ..Default::default()
        }
    }

    #[test]
    fn returns_none_when_model_is_none() {
        let mut runtimes = HashMap::new();
        runtimes.insert("qwen-local".to_string(), rt(&["qwen-72b"]));
        assert_eq!(derive_runtime_from_model(None, &runtimes), None);
    }

    #[test]
    fn returns_none_when_no_runtime_supports_model() {
        let mut runtimes = HashMap::new();
        runtimes.insert("qwen-local".to_string(), rt(&["qwen-72b"]));
        assert_eq!(
            derive_runtime_from_model(Some("not-anywhere"), &runtimes),
            None
        );
    }

    #[test]
    fn returns_runtime_owning_the_model() {
        let mut runtimes = HashMap::new();
        runtimes.insert(
            "qwen-local".to_string(),
            rt(&["QuantTrio/Qwen3.5-122B-A10B-AWQ"]),
        );
        runtimes.insert("other".to_string(), rt(&["whatever"]));
        assert_eq!(
            derive_runtime_from_model(Some("QuantTrio/Qwen3.5-122B-A10B-AWQ"), &runtimes),
            Some("qwen-local".to_string())
        );
    }

    #[test]
    fn skips_built_in_claude_runtime() {
        // Even if the user populated `runtimes.claude.supported_models` (the
        // built-in runtime's allowlist is additive, not strict), we never
        // *route* a model to it via derive — the built-in is already the
        // default fallback.
        let mut runtimes = HashMap::new();
        runtimes.insert("claude".to_string(), rt(&["shared-model"]));
        runtimes.insert("qwen-local".to_string(), rt(&["shared-model"]));
        assert_eq!(
            derive_runtime_from_model(Some("shared-model"), &runtimes),
            Some("qwen-local".to_string())
        );
    }

    #[test]
    fn deterministic_on_ambiguous_model() {
        // When two non-claude runtimes claim the same model, alphabetical
        // order on runtime name wins so subsequent calls are stable.
        let mut runtimes = HashMap::new();
        runtimes.insert("zeta".to_string(), rt(&["dup"]));
        runtimes.insert("alpha".to_string(), rt(&["dup"]));
        assert_eq!(
            derive_runtime_from_model(Some("dup"), &runtimes),
            Some("alpha".to_string())
        );
    }

    #[test]
    fn persist_corrected_run_metrics_writes_the_reported_totals() {
        let conn = crate::test_helpers::setup_db();
        let mgr = crate::agent::AgentManager::new(&conn);
        let run = mgr.create_run(Some("w1"), "task", None).unwrap();

        let mut md = HashMap::new();
        md.insert("cost_usd".to_string(), "0.75".to_string());
        md.insert("num_turns".to_string(), "9".to_string());
        md.insert("input_tokens".to_string(), "1200".to_string());
        md.insert("output_tokens".to_string(), "bogus".to_string());
        md.insert("output_correction_attempts".to_string(), "1".to_string());
        persist_corrected_run_metrics(&conn, &run.id, &md).unwrap();

        let row = mgr.get_run(&run.id).unwrap().unwrap();
        assert_eq!(row.cost_usd, Some(0.75));
        assert_eq!(row.num_turns, Some(9));
        assert_eq!(row.input_tokens, Some(1200));
        assert_eq!(row.output_tokens, None);
    }

    fn conn_with_headless_run(session: &str) -> std::sync::Mutex<rusqlite::Connection> {
        use crate::test_helpers::{
            create_test_conn, insert_test_agent_run_with, insert_test_repo, insert_test_worktree,
            TestAgentRun,
        };
        let conn = create_test_conn();
        insert_test_repo(&conn, "r1", "myrepo", "/nonexistent/myrepo");
        insert_test_worktree(&conn, "w1", "r1", "fix-1-thing", "/tmp/wt/fix-1-thing");
        insert_test_agent_run_with(
            &conn,
            &TestAgentRun {
                id: "h1",
                worktree_id: Some("w1"),
                session_id: Some(session),
                status: "completed",
                runtime: "claude",
                parent_run_id: None,
                started_at: "2024-01-01T00:00:00Z",
            },
        );
        std::sync::Mutex::new(conn)
    }

    #[test]
    fn finish_turn_resumes_session_nobody_took_over() {
        let conn = conn_with_headless_run("sess-1");
        assert_eq!(
            headless_resumable_session(&conn, "step", "h1", Some("sess-1".into())).as_deref(),
            Some("sess-1")
        );
        assert_eq!(headless_resumable_session(&conn, "step", "h1", None), None);
    }

    #[test]
    fn finish_turn_never_resumes_a_taken_over_session() {
        let conn = conn_with_headless_run("sess-1");
        crate::test_helpers::insert_test_agent_run_with(
            &conn.lock().unwrap(),
            &crate::test_helpers::TestAgentRun {
                id: "i1",
                worktree_id: Some("w1"),
                session_id: Some("sess-1"),
                status: "idle",
                runtime: "interactive",
                parent_run_id: Some("h1"),
                started_at: "2024-01-02T00:00:00Z",
            },
        );
        assert_eq!(
            headless_resumable_session(&conn, "step", "h1", Some("sess-1".into())),
            None
        );
    }

    #[test]
    fn finish_turn_does_not_resume_when_ownership_check_fails() {
        let conn = conn_with_headless_run("sess-1");
        conn.lock()
            .unwrap()
            .execute_batch("DROP TABLE agent_runs")
            .unwrap();
        assert_eq!(
            headless_resumable_session(&conn, "step", "h1", Some("sess-1".into())),
            None
        );
    }

    #[test]
    fn finish_turn_does_not_resume_when_lock_is_poisoned() {
        let conn = std::sync::Arc::new(conn_with_headless_run("sess-1"));
        let c2 = conn.clone();
        let _ = std::thread::spawn(move || {
            let _g = c2.lock().unwrap();
            panic!("poison");
        })
        .join();
        assert_eq!(
            headless_resumable_session(&conn, "step", "h1", Some("sess-1".into())),
            None
        );
    }

    fn usage_db() -> std::sync::Mutex<rusqlite::Connection> {
        let conn = crate::test_helpers::setup_db();
        conn.execute_batch("PRAGMA foreign_keys = OFF;").unwrap();
        conn.execute(
            "INSERT INTO workflow_run_steps (id, workflow_run_id, step_name, role, status, position) \
             VALUES ('st1', 'wr', 'impl', 'actor', 'failed', 0)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO agent_runs (id, prompt, status, started_at, cost_usd, num_turns, \
             input_tokens, output_tokens) VALUES ('ar1', 'p', 'failed', '2026-01-01T00:00:00Z', 0.5, 3, 10, 20)",
            [],
        )
        .unwrap();
        std::sync::Mutex::new(conn)
    }

    fn step_tokens(conn: &std::sync::Mutex<rusqlite::Connection>) -> (Option<i64>, Option<f64>) {
        conn.lock()
            .unwrap()
            .query_row(
                "SELECT input_tokens, cost_usd FROM workflow_run_steps WHERE id='st1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap()
    }

    #[test]
    fn record_step_usage_copies_usage_even_for_failed_agent_run() {
        let conn = usage_db();
        record_step_usage(&conn, "st1", "impl", "ar1");
        assert_eq!(step_tokens(&conn), (Some(10), Some(0.5)));
    }

    #[test]
    fn record_step_usage_empty_step_id_is_noop() {
        let conn = usage_db();
        record_step_usage(&conn, "", "impl", "ar1");
        assert_eq!(step_tokens(&conn), (None, None));
    }

    #[test]
    fn record_step_usage_db_error_does_not_panic() {
        let conn = usage_db();
        conn.lock()
            .unwrap()
            .execute_batch("DROP TABLE agent_runs")
            .unwrap();
        record_step_usage(&conn, "st1", "impl", "ar1");
        assert_eq!(step_tokens(&conn), (None, None));
    }

    #[test]
    fn record_step_usage_poisoned_lock_does_not_panic() {
        let conn = std::sync::Arc::new(usage_db());
        let c2 = conn.clone();
        let _ = std::thread::spawn(move || {
            let _g = c2.lock().unwrap();
            panic!("poison");
        })
        .join();
        record_step_usage(&conn, "st1", "impl", "ar1");
    }

    /// `user_short_agent_cache` for a context whose repo id is `ctx_repo_id`, with
    /// `[repos.conductor-ai] short_agent_cache = setting` in the user's config and one
    /// registered repo (`r1`, slug `conductor-ai`).
    fn user_cache_switch(setting: Option<bool>, ctx_repo_id: Option<&str>) -> Option<bool> {
        let conn = crate::test_helpers::create_test_conn();
        crate::test_helpers::insert_test_repo(&conn, "r1", "conductor-ai", "/tmp/repo");
        let mut config = crate::config::Config::default();
        config.repos.insert(
            "conductor-ai".into(),
            crate::config::RepoUserSettings {
                short_agent_cache: setting,
                ..Default::default()
            },
        );
        let adapter = super::RkActionExecutorAdapter::new(
            config,
            std::sync::Arc::new(std::sync::Mutex::new(conn)),
            std::path::PathBuf::new(),
            None,
        );
        let ctx = crate::workflow::run_context::WorktreeRunContext::new(
            "/tmp/wt",
            "/tmp/repo",
            None,
            None,
            ctx_repo_id.map(str::to_string),
            "run1",
            "wf",
            None,
            None,
        );
        adapter.user_short_agent_cache(&ctx, "reviewer")
    }

    #[test]
    fn user_short_agent_cache_reads_the_setting_of_the_contexts_repo() {
        assert_eq!(user_cache_switch(Some(false), Some("r1")), Some(false));
        assert_eq!(user_cache_switch(Some(true), Some("r1")), Some(true));
    }

    #[test]
    fn user_short_agent_cache_is_none_without_a_setting_or_a_known_repo() {
        assert_eq!(user_cache_switch(None, Some("r1")), None);
        assert_eq!(user_cache_switch(Some(false), None), None);
        assert_eq!(user_cache_switch(Some(false), Some("unknown")), None);
    }
}
