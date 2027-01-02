use anyhow::Result;
use clap::Parser;

use conductor_core::Conductor;

#[cfg(unix)]
mod background;
#[cfg(test)]
mod cli_docs;
mod color;
mod commands;
mod handlers;
mod helpers;
mod mcp;
mod pool_run;
mod queue_host;
mod queue_launcher;
mod run_env;
mod setup;
#[cfg(test)]
mod test_support;

use commands::{
    AgentCommands, Cli, Commands, PipelineCommands, PoolCommands, QueueCommands, ServerCommands,
    SessionCommands, UsageCommands, WorkflowCommands,
};

/// Whether `command` is the queue runner (`queue run --foreground`) or a run's detached engine
/// (the child of `workflow run --background`, or `workflow launch-detached`), which drop
/// [`run_env::DROPPED_FOR_RUNS`]: `CLAUDECODE`, so that a runner started from an agent's shell
/// works as one started from any other (#3999), and cargo's target folder variables, so that each
/// run builds in its own worktree's `target/` (#4673).
fn drops_inherited_env(command: &Commands) -> bool {
    #[cfg(unix)]
    let detached_engine = background::notify_fd(command).is_some();
    #[cfg(not(unix))]
    let detached_engine = false;
    detached_engine
        || matches!(
            command,
            Commands::Queue {
                command: QueueCommands::Run { foreground: true }
            }
        )
}

fn main() -> Result<()> {
    // A script step's `"$RUNKON_EVENT" …` is this binary under the name `runkon-event` (#4616):
    // it only reports the event, before anything else here runs.
    if let Some(code) = conductor_core::workflow::event_command::run_if_called_as_event_command() {
        std::process::exit(code);
    }

    // First, while this is the only thread: it can change the environment.
    conductor_core::config::drop_redundant_db_path_env();
    conductor_core::build_info::init(conductor_core::git_build_info!());

    let cli = Cli::parse();

    // Still the only thread. The queue runner and a run's detached engine aren't an agent, also
    // when an agent's shell started them (#3999): what they run must not be limited as one. Nor
    // do their runs share a target folder (#4673).
    let set_target_dirs = run_env::set_target_dirs(std::env::var_os);
    if drops_inherited_env(&cli.command) {
        for name in run_env::DROPPED_FOR_RUNS {
            std::env::remove_var(name);
        }
    }
    // Both forms of `queue run` say so once, on stderr: the foreground form dropped them above,
    // and the other form starts the runner without them (`runner_command`).
    let queue_run = matches!(
        cli.command,
        Commands::Queue {
            command: QueueCommands::Run { .. }
        }
    );
    if let Some(note) = run_env::dropped_note(&set_target_dirs).filter(|_| queue_run) {
        eprintln!("{note}");
    }
    // The runner's log, of its launchd agent or of a detached runner, is moved aside when it is
    // full (#4597): first, while nothing has written to it and this is the only thread.
    if matches!(
        cli.command,
        Commands::Queue {
            command: QueueCommands::Run { foreground: true }
        }
    ) {
        let log = conductor_core::server_service::log::runner_path(
            conductor_core::config::conductor_dir(),
        );
        if let Err(e) = conductor_core::server_service::log::rotate_own_at(&log) {
            eprintln!("warning: can't move the full queue runner log aside: {e}");
        }
    }

    // `workflow validate --base-dir` exports CONDUCTOR_PIPELINE_BASE_DIR before any thread
    // starts, so every resolution in this process and its children uses that base (#3594).
    handlers::workflow::apply_base_dir_flag(&cli.command)?;

    // `session hook` runs on every Claude Code hook: dispatch before tracing
    // init (a stray warning must not reach stderr), config loading,
    // `Conductor::open()` and `check_prerequisites()`. It never returns.
    if matches!(
        cli.command,
        Commands::Session {
            command: SessionCommands::Hook
        }
    ) {
        handlers::session::run_hook_and_exit();
    }

    // `statusline` runs on every refresh of a status line and must print nothing on an error:
    // dispatch before the same steps. It opens the database read-only and never returns.
    if let Commands::Statusline {
        no_color,
        max_width,
    } = cli.command
    {
        handlers::statusline::run_and_exit(no_color, max_width);
    }

    // `mcp handoff-check` is how a running MCP server asks a newly installed build whether it can
    // take the connection over (#4699): it must not open, let alone migrate, the database.
    if matches!(
        cli.command,
        Commands::Mcp {
            command: commands::McpCommands::HandoffCheck
        }
    ) {
        mcp::print_handoff_format();
        return Ok(());
    }

    // A static `workflow validate` needs no database state: dispatch before
    // `Conductor::open()` so a branch build never migrates the real database
    // or runs workflow maintenance (#3470). It opens the database read-only.
    // `--dry-run` records a run, so it takes the normal path.
    if matches!(
        cli.command,
        Commands::Workflow {
            command: WorkflowCommands::Validate { dry_run: false, .. }
        }
    ) {
        init_tracing();
        let Commands::Workflow { command } = cli.command else {
            unreachable!()
        };
        return handlers::workflow::handle_static_validate(command);
    }

    // `workflow diagram` only reads: dispatch it like a static validate, so a branch build
    // never migrates the real database. It opens the database read-only.
    if matches!(
        cli.command,
        Commands::Workflow {
            command: WorkflowCommands::Diagram { .. }
        }
    ) {
        init_tracing();
        let Commands::Workflow { command } = cli.command else {
            unreachable!()
        };
        return handlers::workflow::handle_static_diagram(command);
    }

    // `pipeline drift` needs no database unless `--repo` names a slug, and `pipeline
    // verify-config`, `verify-plan`, `changed`, `review-state`, `posted-reviews`, `review-scope`,
    // `review-body`, `review-result`, `pr-ready-check`, `hook-context`, `commit-message` and
    // `pr-body` never do (the
    // pipeline scripts call them on every vc_load, every verify, review and hook call, every PR
    // body and squash merge). Nor does
    // `pipeline schema-versions`, which tells them whether this build may open it, or `pipeline
    // schema`, which prints a settings file's JSON Schema and reads no file. `pipeline review-acceptance`,
    // `pipeline accepted-tests` and `pipeline pr-facts` read it, opened read-only. Dispatch them all
    // before `Conductor::open()` so they run in CI and never migrate the real database.
    // `pipeline bump` and `pipeline smoke` create worktrees, so they take the normal path below.
    if matches!(
        &cli.command,
        Commands::Pipeline { command }
            if !matches!(command, PipelineCommands::Bump { .. } | PipelineCommands::Smoke { .. })
    ) {
        init_tracing();
        let Commands::Pipeline { command } = cli.command else {
            unreachable!()
        };
        let code = handlers::pipeline::handle_pipeline(command)?;
        if code != 0 {
            use std::io::Write;
            let _ = std::io::stdout().flush();
            std::process::exit(code);
        }
        return Ok(());
    }

    // What only reads another server, or the list of them, needs no database here.
    let about_remotes = handlers::remote::is_about_remotes(&cli.command);
    if handlers::remote::needs_no_database(&cli.command) {
        init_tracing_at("warn");
        return exit_with_core_code(handlers::remote::handle_read(cli.command));
    }

    // No `server` command but `run`, `key` and `remote` opens the database: the removed `token`
    // only says so and exits, and the others touch only the launchd agent. `run` installs its own
    // tracing subscriber and starts the async runtime. So dispatch them all before tracing and the
    // database. `key` works on the `server_keys` table, so it takes the normal path below, where
    // the database is opened and migrated and an agent's refused `create` or `revoke` exits 74.
    // So do `remote add` and `remote remove`, whose refusal is recorded there.
    if matches!(
        &cli.command,
        Commands::Server { command }
            if !matches!(command, ServerCommands::Key { .. } | ServerCommands::Remote { .. })
    ) {
        let Commands::Server { command } = cli.command else {
            unreachable!()
        };
        if matches!(command, ServerCommands::Run { .. }) {
            // The API server starts runs, whose script steps report through it.
            set_up_event_command();
        } else {
            init_tracing_at("warn");
        }
        return handlers::server::handle_server(command);
    }

    // `queue service` needs launchd, so on another system it fails (exit 34) before the database
    // opens. `status` reads only launchd and the process registry; `install` and `uninstall`
    // take the normal path below, since they stop the runner as `queue stop` does (#4597).
    if let Commands::Queue {
        command: QueueCommands::Service { command },
    } = &cli.command
    {
        if let Err(e) = handlers::queue_service::check_system(command) {
            return exit_with_core_code(Err(e));
        }
        if let commands::QueueServiceCommands::Status { json } = command {
            init_tracing_at("warn");
            return exit_with_core_code(handlers::queue_service::status(*json));
        }
    }

    // What was removed fails before it opens the database, naming what replaced it.
    handlers::server::refuse_old_names(&cli.command)?;

    // `queue pool run` prints on stderr only what its command does, unless something is wrong.
    if runs_in_a_pool(&cli.command) {
        init_tracing_at("warn");
    } else {
        init_tracing();
    }
    // Before any run starts: the command its script steps report through (#4616). The commands
    // dispatched above start no run, so they don't write the home for it.
    set_up_event_command();

    // `github check-text` keeps its own exit codes (1 refused, 2 error), so a failure to open the
    // database must not exit 1.
    if let Commands::Github { command } = cli.command {
        let code = handlers::github::handle_github(command);
        use std::io::Write;
        let _ = std::io::stdout().flush();
        std::process::exit(code);
    }

    // When this process is the child started by `workflow run --background`, a
    // failure before the run starts must reach the parent through the notify
    // pipe: this process's stdout and stderr go to /dev/null.
    #[cfg(unix)]
    let notify_fd = background::notify_fd(&cli.command);
    let result = run(cli);
    #[cfg(unix)]
    if let (Err(e), Some(fd)) = (&result, notify_fd) {
        background::report_startup_error(fd, e);
    }
    if about_remotes {
        return exit_with_core_code(result);
    }
    // An agent's call that a watch mode refused has its own exit code (#3999), and so do
    // `queue answer`'s refusal and its unfinished answer (#4519), and a repo in use (#4586).
    if let Some(code) = result.as_ref().err().and_then(refusal_exit_code) {
        eprintln!("Error: {:#}", result.unwrap_err());
        std::process::exit(code);
    }
    result
}

/// Put the `runkon-event` link to this build under the conductor home, for the script steps of
/// the runs this process starts (#4616). Logged, and left out, when it can't be made.
fn set_up_event_command() {
    if let Ok(exe) = std::env::current_exe() {
        conductor_core::workflow::event_command::set_up_event_command(
            exe,
            conductor_core::config::conductor_dir().clone(),
        );
    }
}

/// The exit code of an error that has one of its own: an agent's refused queue action (74),
/// `queue answer` refused (75) or stopped after posting its comment (76), launchd failing
/// `queue service install` or `uninstall` (34), a repo in use that `repo unregister` refused
/// to remove (38), and a worktree delete that was refused (39).
fn refusal_exit_code(error: &anyhow::Error) -> Option<i32> {
    use conductor_core::error::ConductorError;
    match error.downcast_ref::<ConductorError>()? {
        e @ (ConductorError::QueueAgentRefused(_)
        | ConductorError::QueueAnswerRefused(_)
        | ConductorError::QueueAnswerUnfinished(_)
        | ConductorError::Service(_)
        | ConductorError::RepoInUse(_)
        | ConductorError::WorktreeDeleteRefused(_)) => Some(e.exit_code()),
        _ => None,
    }
}

/// Print a core error and exit with its code ([`ConductorError::exit_code`]): what the commands
/// about other servers do (#4809). Other commands exit 1 unless [`refusal_exit_code`] has a code.
///
/// [`ConductorError::exit_code`]: conductor_core::error::ConductorError::exit_code
fn exit_with_core_code(result: Result<()>) -> Result<()> {
    if let Err(error) = &result {
        if let Some(core) = error.downcast_ref::<conductor_core::error::ConductorError>() {
            eprintln!("Error: {error:#}");
            std::process::exit(core.exit_code());
        }
    }
    result
}

/// Whether this process wraps a command (`queue pool run`), whose output is its own.
fn runs_in_a_pool(command: &Commands) -> bool {
    matches!(
        command,
        Commands::Queue {
            command: QueueCommands::Pool {
                command: PoolCommands::Run { .. }
            }
        }
    )
}

fn init_tracing() {
    init_tracing_at("info");
}

fn init_tracing_at(default_level: &str) {
    // Initialize tracing subscriber so workflow engine log events appear on
    // stderr for CLI users.  Respects RUST_LOG; else `default_level`.  The
    // explicit stderr writer matters: the tracing_subscriber default is
    // stdout, which `conductor mcp serve` reserves for JSON-RPC and which
    // callers parse for command output.
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(default_level)),
        )
        .with_writer(std::io::stderr)
        .with_target(false)
        .init();
}

fn run(cli: Cli) -> Result<()> {
    // Headless agent subprocesses use compat mode so they tolerate a DB schema
    // that is ahead of this binary (e.g. after an implement step applied a new
    // migration and rebuilt the binary, but the subprocess was spawned with the
    // old binary). All other interactive commands use strict open so users still
    // get the "please rebuild" prompt when running an outdated binary.
    let use_compat = matches!(
        &cli.command,
        Commands::Agent {
            command: AgentCommands::Run { .. }
        }
    );
    let conductor = if use_compat {
        Conductor::open_compat()?
    } else {
        Conductor::open()?
    };

    // A detached child (`workflow run --background`, `workflow launch-detached`)
    // has its stdout and stderr on /dev/null and replies on the notify pipe, so
    // the warning would reach nobody; the parent already ran the check.
    #[cfg(unix)]
    let detached_child = background::notify_fd(&cli.command).is_some();
    #[cfg(not(unix))]
    let detached_child = false;
    if !detached_child && !runs_in_a_pool(&cli.command) {
        helpers::check_prerequisites();
    }

    match cli.command {
        Commands::Repo { command } => {
            handlers::repo::handle_repo(command, &conductor.conn, &conductor.config)?
        }
        Commands::Worktree { command } => {
            handlers::worktree::handle_worktree(command, &conductor.conn, &conductor.config)?
        }
        Commands::Agent { command } => {
            handlers::agent::handle_agent(command, &conductor.conn, &conductor.config)?
        }
        Commands::Tickets { command } => {
            handlers::tickets::handle_tickets(command, &conductor.conn, &conductor.config)?
        }
        Commands::Queue { command } => {
            handlers::queue::handle_queue(command, &conductor.conn, &conductor.config)?
        }
        Commands::Workflow { command } => {
            handlers::workflow::handle_workflow(command, &conductor.conn, &conductor.config)?
        }
        Commands::Pipeline { command } => {
            let code =
                handlers::pipeline::handle_db_command(command, &conductor.conn, &conductor.config)?;
            if code != 0 {
                use std::io::Write;
                let _ = std::io::stdout().flush();
                std::process::exit(code);
            }
        }
        Commands::Setup { command } => handlers::setup::handle_setup(command)?,
        Commands::Mcp { command } => handlers::mcp::handle_mcp(command)?,
        Commands::Usage {
            command:
                Some(UsageCommands::Check {
                    workflow,
                    repo,
                    json,
                }),
            ..
        } => handlers::usage::handle_usage_check(
            &conductor.conn,
            &conductor.config,
            &workflow,
            repo.as_deref(),
            json,
        )?,
        Commands::Usage {
            command: None,
            json,
            refresh,
        } => handlers::usage::handle_usage(&conductor.conn, &conductor.config, json, refresh)?,
        Commands::NeedsYou { json, .. } => {
            handlers::needs_you::handle_needs_you(&conductor.conn, &conductor.config, json)?
        }
        Commands::Plan { repo, json } => {
            handlers::plan::handle_plan(&conductor.conn, &conductor.config, &repo, json)?
        }
        Commands::Statusline { .. } => unreachable!("statusline is dispatched in main()"),
        Commands::Dev { command } => handlers::dev::handle_dev(command)?,
        Commands::Notifications { command } => handlers::notifications::handle_notifications(
            command,
            &conductor.conn,
            &conductor.config,
        )?,
        Commands::Server {
            command: ServerCommands::Key { command },
        } => handlers::server::handle_key(command, &conductor.conn, &conductor.config)?,
        Commands::Server {
            command: ServerCommands::Remote { command },
        } => handlers::remote::handle_change(command, &conductor.conn, &conductor.config)?,
        Commands::Server { .. } => unreachable!("server is dispatched in main()"),
        Commands::Web { .. } => unreachable!("web is refused in main()"),
        Commands::Github { .. } => unreachable!("github is dispatched in main()"),
        Commands::Session { command } => match command {
            SessionCommands::Hook => unreachable!("session hook is dispatched in main()"),
            SessionCommands::Open {
                repo,
                worktree,
                new,
                prompt,
                prompt_file,
                window,
                no_focus,
                json,
            } => handlers::session::handle_open(
                &conductor.conn,
                &conductor.config,
                handlers::session::OpenArgs {
                    repo,
                    worktree,
                    new,
                    prompt,
                    prompt_file,
                    window,
                    no_focus,
                    json,
                },
            )?,
            SessionCommands::TakeOver {
                run_id,
                window,
                json,
            } => handlers::session::handle_take_over(
                &conductor.conn,
                &conductor.config,
                handlers::session::TakeOverArgs {
                    run_id,
                    window,
                    json,
                },
            )?,
        },
    }

    Ok(())
}

#[cfg(test)]
conductor_core::isolate_test_home!();

#[cfg(test)]
mod agent_env_tests {
    use super::*;

    fn drops(args: &[&str]) -> bool {
        drops_inherited_env(&Cli::try_parse_from(args).unwrap().command)
    }

    #[test]
    fn an_agents_refusal_exits_74_and_other_errors_dont_have_a_code_of_their_own() {
        use conductor_core::error::ConductorError;
        use conductor_core::queue::watch::{AgentRefusal, RefusedBy};
        let refusal = ConductorError::QueueAgentRefused(Box::new(AgentRefusal {
            action: "queue retry".into(),
            key: "retry".into(),
            mode: "off".into(),
            by: RefusedBy::Mode,
            repo: None,
            message: "refused".into(),
        }));
        assert_eq!(refusal_exit_code(&anyhow::Error::from(refusal)), Some(74));
        let other = ConductorError::InvalidInput("bad".into());
        assert_eq!(refusal_exit_code(&anyhow::Error::from(other)), None);
        assert_eq!(refusal_exit_code(&anyhow::anyhow!("plain")), None);
    }

    #[test]
    fn the_runner_and_the_detached_engines_drop_the_inherited_env_and_nothing_else_does() {
        assert!(drops(&["conductor", "queue", "run", "--foreground"]));
        assert!(drops(&[
            "conductor",
            "workflow",
            "launch-detached",
            "--notify-fd",
            "3"
        ]));
        assert!(
            !drops(&["conductor", "queue", "run"]),
            "it only starts the runner"
        );
        assert!(!drops(&["conductor", "queue", "status"]));
        assert!(!drops(&["conductor", "queue", "retry", "alpha#1"]));
        assert!(!drops(&[
            "conductor",
            "workflow",
            "gate-approve",
            "r",
            "--step-id",
            "s"
        ]));
    }
}
