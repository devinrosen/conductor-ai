use clap::{Parser, Subcommand};

use crate::color::ColorWhen;

/// Help for the `ticket` of a gate answer, shared by the CLI's `--ticket` and the MCP tools.
pub const GATE_TICKET_HELP: &str = "Queued ticket whose gate to answer, instead of the run ID: `<repo>#<n>`, a bare number, a ticket ULID or a queue item id. The run that holds the gate is looked up";
/// Help for the run ID of a gate answer, shared by the CLI and the MCP tools.
pub const GATE_RUN_ID_HELP: &str = "Workflow run ID: the run that owns the gate. Not with ticket";

/// Help for `--actor`, on each command whose answer or change is recorded with who made it.
pub const ACTOR_HELP: &str = "Record the action as a person's or an agent's [default: agent when CLAUDECODE=1, which Claude Code sets in its shells, else person]";

/// `--actor`'s value: `person` or `agent`.
pub fn parse_actor(value: &str) -> Result<conductor_core::queue::Actor, String> {
    value
        .parse()
        .map_err(|e: conductor_core::error::ConductorError| e.to_string())
}

/// The `--actor` option, on each command whose answer or change is recorded with who made it.
#[derive(clap::Args, Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ActorArg {
    #[arg(long = "actor", value_name = "ACTOR", value_parser = parse_actor, help = ACTOR_HELP)]
    pub flag: Option<conductor_core::queue::Actor>,
}

impl ActorArg {
    /// Who calls: recorded as [`Actor::from_cli`](conductor_core::queue::Actor::from_cli) says, and
    /// limited under `CLAUDECODE=1`, even with `--actor person`, or with `--actor agent` (#3999).
    pub fn caller(self, config: &conductor_core::config::Config) -> conductor_core::queue::Caller {
        conductor_core::queue::Caller::from_cli(self.flag, config)
    }
}

/// The fields of `queue milestone-report --json`.
const MILESTONE_REPORT_JSON: &str = "JSON (--json), with every length in milliseconds and null for an absent value:\n  milestone, repo\n  wall_ms              first ticket queued to last merge, or to now while none is merged\n  running_ms           time with any run going; runs that overlap count once\n  waits_ms             waits by kind, which can overlap: gate (a person), pool, external (CI),\n                       usage (a usage limit), stopped (a failed run until its resume)\n  pool_waits_recorded  all, some or none; waits_ms.pool is null unless all\n  pool_waits           by pool, the longest waited_ms first: pool, waited_ms, longest_ms;\n                       each ticket's own waits added up, so more than waits_ms.pool when\n                       tickets wait side by side; [] when none waited; null unless all\n  active_ms            running_ms less the time in which the runs only waited\n  idle                 stretches with nothing running: from, to, label, item (the ticket)\n  tickets              ticket, queued_at, started_at, merged_at, working_ms, pool_waits\n                       (its own runs' waits by pool; null unless recorded for all of them)\n  chain                the tickets that set the end, first to last";

/// The fields of `queue recap --json`.
const RECAP_JSON: &str = "JSON (--json), with times in RFC 3339, costs in US dollars, lengths in milliseconds and null for an absent value:\n  since, until, repo   the window, and the repo with --repo (null for every repo)\n  merged               item_id, repo, ticket, title, pr_number, merged_at, ticket_run_cost_usd,\n                       prepare_run_cost_usd, merge_run_cost_usd, cost_usd (with child runs)\n  waiting              items that need a person now: item_id, repo, ticket, title, kind (gate,\n                       failed, sign_off, already_fixed, not_ready), reason, detail, since\n  agent_actions        at, kind (gate_approve, gate_reject, approve, retry, fixing, fixing_clear,\n                       recheck), actor, repo, ticket, item_id, run_id, step_name, detail, note\n  not_recorded         gate answers from before conductor recorded who answered, as agent_actions\n                       with actor not_recorded\n  events               at, kind (added, runner_started, usage_hold, failure_fixed), repo, ticket,\n                       detail\n  totals               cost_usd, run_ms, merged";

/// The options of `queue milestone-report`, which its old name `queue report` shares.
#[derive(clap::Args, Debug, Clone, PartialEq, Eq)]
pub struct MilestoneReportArgs {
    /// The milestone, such as 1.2.0: the tickets whose base is release/<milestone>
    #[arg(long, value_name = "X.Y.Z")]
    pub milestone: String,
    /// Repo slug [default: the repo of the current directory]
    #[arg(long, value_name = "SLUG")]
    pub repo: Option<String>,
    /// Print the report as JSON (its fields are below)
    #[arg(long)]
    pub json: bool,
}

/// Environment variable name used to pass the current agent run ID to subprocesses.
pub const CONDUCTOR_RUN_ID_ENV: &str = "CONDUCTOR_RUN_ID";

#[derive(Parser)]
#[command(name = "conductor", about = "Multi-repo orchestration tool", version = conductor_core::long_version!())]
pub struct Cli {
    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Subcommand)]
pub enum Commands {
    /// Manage repositories
    Repo {
        #[command(subcommand)]
        command: RepoCommands,
    },
    /// Manage worktrees
    Worktree {
        #[command(subcommand)]
        command: WorktreeCommands,
    },
    /// Manage tickets
    Tickets {
        #[command(subcommand)]
        command: TicketCommands,
    },
    /// The machine-wide milestone queue: what to work on, in what order
    Queue {
        #[command(subcommand)]
        command: QueueCommands,
    },
    /// Run Claude agent (used internally as a headless subprocess)
    Agent {
        #[command(subcommand)]
        command: AgentCommands,
    },
    /// Shared pipeline tooling: compare a repo's .conductor/ with conductor's own
    Pipeline {
        #[command(subcommand)]
        command: PipelineCommands,
    },
    /// Multi-step workflow engine
    Workflow {
        #[command(subcommand)]
        command: WorkflowCommands,
    },
    /// Set up Claude Code integration (registers the MCP server with `claude mcp add`)
    Setup {
        #[command(subcommand)]
        command: SetupCommands,
    },
    /// Model Context Protocol server (stdio transport for Claude Code integration)
    Mcp {
        #[command(subcommand)]
        command: McpCommands,
    },
    /// Show the latest Claude usage-window reading recorded from agent runs, with an estimate
    Usage {
        #[command(subcommand)]
        command: Option<UsageCommands>,
        /// Output JSON
        #[arg(long)]
        json: bool,
        /// Run a minimal Claude probe now and record its reading
        #[arg(long)]
        refresh: bool,
    },
    /// What a person is asked to answer: open gates, failed or held queue items, failed runs
    /// outside the queue and Claude sessions' permission requests, oldest first
    NeedsYou {
        /// Output JSON (the body of GET /api/needs-you)
        #[arg(long)]
        json: bool,
        /// Ask another conductor server instead: a name from `conductor server remote list`. The
        /// output has the same form; where it came from goes to stderr. Exits 36 when that server
        /// doesn't answer, 37 when it refuses the key, and 27 for an unknown name
        #[arg(long, value_name = "NAME")]
        server: Option<String>,
    },
    /// The open milestones of each GitHub repo in the owner's order, and what each waits for
    ///
    /// The order comes from `After: https://github.com/<owner>/<repo>/milestone/<number>` lines
    /// in the milestones' descriptions. Each milestone shows how many of its tickets are closed
    /// (umbrellas not counted) and its state, the first that fits: running (a ticket of it is in
    /// this machine's queue and not finished), done (it has tickets and all are closed), waits (a
    /// milestone it comes after is still open, or an open ticket of it has an open blocker outside
    /// it; it names them) or ready. Milestones with no order come last, under "no order given", by
    /// number.
    ///
    /// Reads only the stored milestone data and never asks GitHub. Each repo says how old its
    /// data is and why its last sync failed; for data older than 5 minutes, or never synced, it
    /// asks the API server for a sync. Lines that can't be followed (a circle, text that isn't a
    /// milestone's address, a repo not registered here) are warnings, on stderr.
    ///
    /// Exit status: 0, also with warnings, a failed sync or old data; an error for an unknown
    /// repo.
    Plan {
        /// Only this repo; repeat for more repos. An unknown repo is an error [default: every
        /// GitHub repo]
        #[arg(long = "repo", value_name = "SLUG")]
        repo: Vec<String>,
        /// Output JSON, warnings included (the answer of the conductor_plan MCP tool)
        #[arg(long)]
        json: bool,
    },
    /// One short line for Claude Code's status line: what needs you, what runs and the queue
    ///
    /// Prints, across all repos, the open requests for a person by group (decide, answer, fix),
    /// the running top-level workflow runs, and the queue's unfinished items with the runner's
    /// state (stopped, paused, held by the usage limit, or running) and the parked items. A part
    /// that is zero is left out, so the line is empty when there is nothing to show.
    ///
    /// Reads conductor's database only, and reuses what it read for 10 seconds. On any error it
    /// prints nothing and exits 0.
    Statusline {
        /// Print no colors (also when NO_COLOR is set)
        #[arg(long)]
        no_color: bool,
        /// Drop the queue, then the running runs, when the line is wider than N columns
        /// [default: the COLUMNS environment variable, when set]
        #[arg(long, value_name = "N")]
        max_width: Option<usize>,
    },
    /// Development utilities
    Dev {
        #[command(subcommand)]
        command: DevCommands,
    },
    /// Manage notification hooks (alias: notify)
    #[command(visible_alias = "notify")]
    Notifications {
        #[command(subcommand)]
        command: NotificationsCommands,
    },
    /// Interactive Claude Code sessions: open, resume or focus one in tmux
    Session {
        #[command(subcommand)]
        command: SessionCommands,
    },
    /// The API server behind the iPhone app: run it, install it as a service, and manage its keys
    Server {
        #[command(subcommand)]
        command: ServerCommands,
    },
    /// Removed: now `conductor server`. Takes anything, so every old use gets that answer.
    #[command(hide = true, disable_help_flag = true)]
    Web {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// GitHub helpers: check text before it is posted
    Github {
        #[command(subcommand)]
        command: GithubCommands,
    },
}

#[derive(Subcommand)]
pub enum GithubCommands {
    /// Refuse text that names a private registered repo before it is posted to a public repo
    ///
    /// Reads the text (an issue, PR body, comment or review) from stdin or --file and searches
    /// it for the names of every registered repo that is private, or whose visibility gh can't
    /// read: its slug, owner/name, github.com links to it, an owner whose registered repos are
    /// all private, and PREFIX-<n> for its [repos.<slug>] ticket_prefixes. A private target is
    /// never checked. See docs/private-names.md.
    ///
    /// Exit codes: 0 when the text may be posted (or the target is private); 1 when it names a
    /// private repo, with one `match:` line per name on stdout and the reason on stderr; 2 when
    /// the target or the text can't be read.
    CheckText {
        /// The repo the text is posted to: a registered repo slug or owner/name. Default: the
        /// registered repo containing the current directory, else its origin remote
        #[arg(long)]
        repo: Option<String>,
        /// Read the text from this file instead of stdin
        #[arg(long, value_name = "PATH")]
        file: Option<std::path::PathBuf>,
    },
}

#[derive(Subcommand)]
pub enum ServerCommands {
    /// Serve the API in the foreground, on 127.0.0.1:3000 by default
    ///
    /// The server answers only under host names it knows. At the start it adds this machine's
    /// Tailscale names, from `tailscale status --json`. When a request over Tailscale gets a 403
    /// with the code foreign_host, look for "No Tailscale host names" in the log of the start, or
    /// list the name in `[server] hosts` in config.toml.
    ///
    /// Every 30 seconds the server looks whether its database file is still the one it opened.
    /// When the file is deleted, or another file replaced it, at two looks in a row, it logs why
    /// and exits at once with code 77: open requests and event streams are cut off. Start it again
    /// with `conductor server run`; launchd starts an installed server again by itself.
    Run {
        /// IP address to bind. Wins over CONDUCTOR_HOST [default: 127.0.0.1]
        #[arg(long, value_name = "IP")]
        host: Option<std::net::IpAddr>,
        /// Port to listen on. Wins over CONDUCTOR_PORT [default: 3000]
        #[arg(long)]
        port: Option<u16>,
        /// Start with a server token or key on a non-loopback address without a TLS terminator
        #[arg(long)]
        allow_plain_http: bool,
    },
    /// Run the server as a launchd user agent: now, at every login, and again when it exits
    /// (macOS)
    ///
    /// Writes ~/Library/LaunchAgents/com.devinrosen.conductor-server.plist, starts the agent and
    /// waits until it answers /health. It replaces an agent with that name, also one set up by
    /// hand, and refuses while another conductor server runs.
    ///
    /// The agent stores the options, a PATH, and CONDUCTOR_HOME when it is set, but no other
    /// variable. When it replaces an agent that has others, it names them and says how to set one
    /// again. Installing again without the address options goes back to their defaults. The
    /// server's keys stay in the database.
    ///
    /// The PATH is that of the replaced agent, or a list of standard folders for a new one. A
    /// folder of your own PATH is added only when gh, git, claude or tmux is found nowhere else.
    ///
    /// The agent runs only while you are logged in on the Mac.
    Install {
        /// IP address to bind [default: 127.0.0.1]
        #[arg(long, value_name = "IP")]
        host: Option<std::net::IpAddr>,
        /// Port to listen on [default: 3000]
        #[arg(long, value_parser = clap::value_parser!(u16).range(1..))]
        port: Option<u16>,
        /// Start with a server token or key on a non-loopback address without a TLS terminator
        #[arg(long)]
        allow_plain_http: bool,
        /// Store exactly this PATH, instead of the replaced agent's or the standard folders
        #[arg(long, value_name = "PATH", value_parser = clap::builder::NonEmptyStringValueParser::new())]
        path: Option<String>,
    },
    /// Stop the launchd agent and remove it. The log and the server's keys stay
    Uninstall,
    /// Show whether the launchd agent is installed and running, its address, build and log
    Status {
        /// Print the status as JSON
        #[arg(long)]
        json: bool,
    },
    /// Restart the launchd agent, and wait up to 30 seconds until the new server answers
    /// /health. When it doesn't, this fails with the end of its log
    Restart,
    /// Removed: make a key for each device with `conductor server key create <name>`. Kept, hidden,
    /// so that every old use gets that answer, with or without `--rotate`.
    #[command(hide = true)]
    Token {
        /// Removed with the command
        #[arg(long)]
        rotate: bool,
    },
    /// Make, list and revoke the server's named keys: one for each device or machine
    ///
    /// A `person` key may do everything, a `machine` key only read. Only a key's SHA-256 digest
    /// is stored. A server that never had a key takes no changes, and answers reads only from its
    /// own machine. Once it has had a key, every route but /health needs one in use; the server
    /// stores its token as the key `server-token` when it starts.
    Key {
        #[command(subcommand)]
        command: ServerKeyCommands,
    },
    /// Connect to other conductor servers, to read their queues from this machine
    ///
    /// `queue status` and `needs-you` with `--server <name>` then ask that server, and so do the
    /// MCP tools `conductor_queue_status` and `conductor_needs_you`. Nothing can be changed there.
    ///
    /// The servers and their keys are kept in ~/.conductor/server-remotes.json, mode 0600.
    Remote {
        #[command(subcommand)]
        command: ServerRemoteCommands,
    },
}

#[derive(Subcommand)]
pub enum ServerRemoteCommands {
    /// Connect to another conductor server with a machine key of it, which may only read
    ///
    /// Make the key on the other machine with `conductor server key create <name> --role machine`.
    /// This command asks for it without showing it, or reads one line from stdin when that isn't
    /// a terminal. There is no option for it, so it doesn't end up in the shell's history.
    ///
    /// It asks the server whose key it is before it stores anything, and refuses a person key.
    /// The key is sent only to this address; a redirect isn't followed.
    ///
    /// Exits 27 for a name, address or key it doesn't accept, 36 when the server doesn't answer,
    /// 37 when it refuses the key, and 74 in an agent's shell (CLAUDECODE=1). It then stores
    /// nothing.
    Add {
        /// The name to give it here: letters, digits, `-`, `_` and `.`
        name: String,
        /// Its address, such as https://studio.example.ts.net. Plain http only for this machine
        /// itself (localhost, 127.0.0.1)
        url: String,
        /// Overwrite the server of this name. The key is asked for again
        #[arg(long)]
        replace: bool,
    },
    /// List the connected servers with their addresses and the names of their keys, never the
    /// keys. It asks none of them
    List {
        /// Output JSON: `remotes`, each with `name`, `url` and `key_name`
        #[arg(long)]
        json: bool,
    },
    /// Forget a server and its key
    ///
    /// The key still works until it is revoked on that server. Exits 27 for an unknown name, and
    /// 74 in an agent's shell (CLAUDECODE=1).
    Remove {
        /// The server's name
        name: String,
    },
}

#[derive(Subcommand)]
pub enum ServerKeyCommands {
    /// Make a key and print it once
    ///
    /// The key alone goes to stdout, so `conductor server key create iPhone | pbcopy` keeps it
    /// off the screen; the words go to stderr. It isn't shown again. A name is unique among the
    /// keys in use, and the first key in use must be a person key. Refused in an agent's shell
    /// (CLAUDECODE=1), with exit 74.
    ///
    /// The first key closes the server to every caller without one, reads from this machine
    /// too, so it asks first, on stderr, unless a server token is set up already. Without a
    /// terminal it makes no key and exits 1 unless `--yes` is given.
    ///
    /// A person key sends `server_key.created` to the notification hooks, a machine key none.
    /// The command waits for those hooks after printing the key; a failing one doesn't fail it.
    Create {
        /// The key's name, for the device or machine it is for
        name: String,
        /// What the key may do: person (everything) or machine (only read)
        #[arg(long, default_value = "person", value_parser = parse_key_role)]
        role: conductor_core::server_keys::KeyRole,
        /// Make the first key without asking
        #[arg(long)]
        yes: bool,
    },
    /// List every key, the revoked ones too, with its id, name, role and times
    ///
    /// Never shows a key or a digest. Two keys that had the same name are told apart by their
    /// id. A last use is written at most once an hour, so it can be an hour old.
    List {
        /// Print `{ "keys": [...] }`; `last_used_at` is null for a key never used, `revoked_at`
        /// null for a key in use
        #[arg(long)]
        json: bool,
    },
    /// Revoke the key in use with this name
    ///
    /// The row stays, with the time it was revoked, and its name can be used for a new key.
    /// Revoking `server-token`, the key the server made of the old server token, deletes the
    /// token file too. Refused in an agent's shell (CLAUDECODE=1), with exit 74.
    Revoke {
        /// The name of the key in use
        name: String,
    },
}

/// `--role`'s value: `person` or `machine`.
fn parse_key_role(value: &str) -> Result<conductor_core::server_keys::KeyRole, String> {
    value
        .parse()
        .map_err(|e: conductor_core::error::ConductorError| e.to_string())
}

#[derive(Subcommand)]
pub enum SessionCommands {
    /// Record an interactive Claude Code session's state from a hook payload on stdin
    /// (called by Claude Code hooks, not by humans)
    #[command(hide = true)]
    Hook,
    /// Focus the live session of a worktree (or the repo's main checkout), resume its newest
    /// one, or start a fresh one in tmux
    Open {
        /// Repo slug
        repo: String,
        /// Worktree slug or branch; omit to open the repo's main checkout
        worktree: Option<String>,
        /// Start a fresh session even when a past session exists. Claude's session lists show a
        /// fresh session under the worktree slug, or the repo slug for the main checkout
        #[arg(long)]
        new: bool,
        /// Start prompt (overrides any generated opener)
        #[arg(long, conflicts_with = "prompt_file")]
        prompt: Option<String>,
        /// Read the start prompt from a file, or `-` for stdin
        #[arg(long, value_name = "PATH")]
        prompt_file: Option<String>,
        /// tmux window name (default: ticket key, or the worktree slug; the repo slug for the
        /// main checkout)
        #[arg(long)]
        window: Option<String>,
        /// Never switch the tmux client, even inside tmux; only report the attach command
        #[arg(long)]
        no_focus: bool,
        /// Print the outcome as JSON
        #[arg(long)]
        json: bool,
    },
    /// Take over a finished headless agent run's Claude session in tmux
    #[command(name = "take-over")]
    TakeOver {
        /// Agent run ID (must be completed, failed or cancelled)
        run_id: String,
        /// tmux window name (default: ticket key, or the worktree slug)
        #[arg(long)]
        window: Option<String>,
        /// Print the outcome as JSON
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
pub enum NotificationsCommands {
    /// Fire a synthetic notification event through the hooks in ~/.conductor/config.toml (for
    /// testing). A synthetic event belongs to no repo, so repo-declared hooks never see it.
    Test {
        /// Event name to fire; `conductor notify events` lists the valid names
        #[arg(default_value = "workflow_run.completed")]
        event: String,
    },
    /// List the events a `[[notify.hooks]]` entry can match, with the fields each sets
    /// (`conductor notify hooks` lists the hooks themselves)
    Events {
        /// Print JSON instead of text
        #[arg(long)]
        json: bool,
    },
    /// List the configured hooks: yours, and those each registered repo declares on its
    /// default branch, with whether you trust them (`[repos.<slug>] trust_hooks`)
    Hooks {
        /// Print JSON instead of text
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
pub enum DevCommands {
    /// Populate the current database with realistic test fixtures
    Seed {
        /// Wipe and re-create the database before seeding
        #[arg(long)]
        reset: bool,
    },
    /// Rebuild and install the CLI (with the MCP and API servers) from this checkout, uninstall an old TUI, then list conductor processes that need a restart
    Reinstall {
        /// Only report: installed build vs. checkout HEAD / origin/main, and stale processes. Build nothing.
        #[arg(long)]
        check: bool,
        /// Reinstall even when workflow runs are active
        #[arg(long)]
        force: bool,
        /// Removed: the CLI install covers the server
        #[arg(long, hide = true)]
        web: bool,
        /// Path to the conductor-ai checkout (default: git toplevel of the cwd)
        #[arg(long)]
        path: Option<std::path::PathBuf>,
    },
    /// List registered conductor processes (MCP servers, TUI, API server, foreground workflows) and flag stale ones (--json for a machine-readable list)
    Processes {
        /// Print a JSON array instead of the table (`[]` when none are registered)
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
pub enum McpCommands {
    /// Start the conductor MCP server on stdio
    Serve,
    /// Internal: print the handoff format this build resumes an MCP server from.
    /// A running `mcp serve` asks this of a newly installed build before it switches to it;
    /// the name and output are a contract between builds.
    #[command(name = "handoff-check", hide = true)]
    HandoffCheck,
}

#[derive(Subcommand)]
pub enum SetupCommands {
    /// Register the conductor MCP server with Claude Code at user scope (runs `claude mcp add
    /// --scope user`)
    ///
    /// Runs `claude mcp add --scope user conductor -- <this binary> mcp serve` and checks it with
    /// `claude mcp get conductor`. A registration with the same command is left alone; one with
    /// another command is replaced. The `claude` commands run with `CLAUDE_CONFIG_DIR` set to
    /// `claude_config_dir` when that is set in conductor's config. Also removes the entry older
    /// versions wrote to Claude Code's settings, and prints the commands that install the
    /// session-tracking plugin. Needs `claude` on PATH; when it is missing or a command fails,
    /// it exits 1 and prints the command to run by hand.
    Install,
    /// Unregister the conductor MCP server from Claude Code (runs `claude mcp remove --scope
    /// user`)
    ///
    /// Succeeds when nothing is registered at user scope. Also removes the entry older versions
    /// wrote to Claude Code's settings.
    Uninstall,
}

#[derive(Subcommand)]
pub enum QueueCommands {
    /// Queue a milestone's open tickets, or the tickets given, or with --release the release
    /// itself. Tickets go behind what is already queued, or with --before or --after as one
    /// block next to a queued ticket, or with --first ahead of every ticket not yet started.
    /// Give at most one of --before, --after, --first and --last.
    /// Tickets already queued, or with a merged PR into the base, are skipped, and so are
    /// umbrella issues (ones other issues name in a `Part k/M of #U` header); naming an umbrella
    /// explicitly is refused unless `--force`. Order matters only for items not yet started
    #[command(group = clap::ArgGroup::new("place")
        .multiple(false)
        .args(["before", "after", "first", "last"]))]
    Add {
        /// Repo slug
        repo: String,
        /// Tickets to queue (source id, `#n` or ULID), in order. A ticket conductor doesn't know
        /// yet syncs the repo's tickets first, once for all of them; one still unknown after the
        /// sync is refused, adding nothing
        #[arg(
            required_unless_present_any = ["milestone", "release"],
            conflicts_with = "milestone"
        )]
        tickets: Vec<String>,
        /// Queue this GitHub milestone's open issues, in issue order
        #[arg(long)]
        milestone: Option<String>,
        /// Branch the PRs target [default: with --milestone, the milestone's release branch
        /// (release/<milestone>), refused when it doesn't exist unless --after-release is given;
        /// otherwise the repo's default branch]. A branch other than the default one that origin
        /// doesn't have is refused, adding nothing, unless --after-release is given
        #[arg(long)]
        base: Option<String>,
        /// Workflow to run for each item [default: ticket-to-pr]
        #[arg(long)]
        workflow: Option<String>,
        /// Queue an explicitly named umbrella issue (one other issues name in a
        /// `Part k/M of #U` header)
        #[arg(long)]
        force: bool,
        /// With --milestone, allow --base <the repo's default branch> when the milestone's
        /// release branch exists
        #[arg(long)]
        force_base: bool,
        /// Don't check that the tickets are ready before they start. By default the runner checks
        /// each new ticket with qualify-ticket-comment first and holds one that isn't ready;
        /// `[repos.<slug>] queue_check = false` turns it off for a repo
        #[arg(long)]
        no_check: bool,
        /// Put the new tickets, in order, directly before this queued ticket instead of at the
        /// end; refused, adding nothing, when it isn't queued, or, with --after-release, when it
        /// isn't of the same repo and base as the new tickets
        #[arg(long, value_name = "TICKET", conflicts_with = "after")]
        before: Option<String>,
        /// Put the new tickets, in order, directly after this queued ticket instead of at the
        /// end; refused, adding nothing, when it isn't queued, or, with --after-release, when it
        /// isn't of the same repo and base as the new tickets
        #[arg(long, value_name = "TICKET")]
        after: Option<String>,
        /// Put the new tickets, in order, ahead of every ticket not yet started (pending or
        /// ready); started items keep their places. They still get their ready check and still
        /// wait on their blockers
        #[arg(long)]
        first: bool,
        /// Put the new tickets behind every item (the default; makes it explicit)
        #[arg(long)]
        last: bool,
        /// Wait for release VERSION to ship before the tickets start: its PR into the default
        /// branch has merged and tag v<VERSION> is on that branch. The base (release/<milestone>
        /// with --milestone, or --base release/<version>) may not exist yet: the runner creates
        /// it from the default branch once the release ships, and the tickets start from it.
        /// Until then they are pending, and `queue status` names the release. With --before or
        /// --after, the tickets go at that place; that ticket must be of the same repo and base
        #[arg(long, value_name = "VERSION")]
        after_release: Option<String>,
        /// Queue release VERSION itself instead of tickets: once its milestone has no open issue
        /// and every queued item for release/<VERSION> merged or was closed, the runner starts
        /// the `release` workflow in the worktree chore-release-<VERSION>, cut from the release
        /// branch, as a run outside the queue. An existing worktree is used when it is clean and
        /// has no commits of its own (fast-forwarded when behind); otherwise the release fails
        /// and nothing in it is touched. Its gate is a person's. `queue status` shows it on its
        /// `Release` line. Takes no tickets and none of --milestone, --base, --after-release,
        /// --workflow, --before, --after, --first, --last, --force, --force-base or --no-check.
        /// Refused, adding nothing (exit 27): a version without a branch on origin and without a
        /// queued item, one that shipped, one queued already, and a repo without a `release`
        /// workflow
        #[arg(
            long,
            value_name = "VERSION",
            conflicts_with_all = [
                "tickets", "milestone", "base", "after_release", "workflow", "before", "after",
                "first", "last", "force", "force_base", "no_check",
            ]
        )]
        release: Option<String>,
    },
    /// Show the queue items: state, run, PR, the dependencies a waiting item waits on, and the
    /// gate where a run or merge waits for a person. Finished (merged, closed and cancelled) items are
    /// hidden without `--all`. `--repo` and `--base` show only some items, and `--brief` one
    /// line per unfinished item. The device suites list only the current base branches, those
    /// with an unfinished item, a run of their suites going on or starting again later, or their
    /// merges held, unless `--all` or the plain `--json` asks for every base on record
    Status {
        /// Output JSON, never with color: every item, unless `--repo`, `--base`, `--open` or
        /// `--brief` leaves some out. An item with a request has `agent_handling`: whether an
        /// agent is handling it, why, and until when; and one whose request is a gate, a
        /// sign-off, a held check or a failure has `agent_may`: whether an agent may answer it
        /// now, and why not. The `runner` object and `watch_mode` are in every form.
        /// `branch_suites` has every base on record, and only the current ones with `--open` or
        /// `--brief` (left out when there is none)
        #[arg(long)]
        json: bool,
        /// Show finished (merged, closed and cancelled) items too, and every base on record in
        /// the device suites; `--json` has them unless `--open` or `--brief` is given
        #[arg(long)]
        all: bool,
        /// Only the items of this repo; repeat for more repos. `in_flight` and the branch suites
        /// follow it. An unknown repo is an error [default: every repo]
        #[arg(long = "repo", value_name = "SLUG")]
        repo: Vec<String>,
        /// Only the items with this base branch, such as `release/1.2.0`. A base with no items
        /// gives an empty list
        #[arg(long, value_name = "BRANCH")]
        base: Option<String>,
        /// With `--json`, leave out the finished (merged, closed, handed_off and cancelled)
        /// items, and the bases that aren't current; the text form already does
        #[arg(long, conflicts_with = "all")]
        open: bool,
        /// One line per unfinished item: place, ticket, state, the current step and its time,
        /// and the reason or question cut to 120 characters. With `--json`, the runner,
        /// `watch_mode`, `in_flight` and per item `ticket`, `state`, `base_branch`, `pr`,
        /// `run_id`, `step`, `step_secs`, `needs_person`, `reason` and `cost_usd`. Only the
        /// current bases in the device suites
        #[arg(long, conflicts_with = "all")]
        brief: bool,
        /// When to color the state. `auto` colors only a terminal and honors `NO_COLOR`;
        /// `always` and `never` override both
        #[arg(long, value_enum, value_name = "WHEN", default_value = "auto")]
        color: ColorWhen,
        /// Ask another conductor server instead: a name from `conductor server remote list`. The
        /// output has the same form, without the device suites and what agents may do; where it
        /// came from goes to stderr. `--repo` is matched by name and needn't be registered here.
        /// That server sends only unfinished items, so `--all` is refused. Exits 36 when it
        /// doesn't answer, 37 when it refuses the key, and 27 for an unknown name
        #[arg(long, value_name = "NAME")]
        server: Option<String>,
    },
    /// Show everything about one queue item, in this order and leaving out what doesn't apply:
    /// its state with the base branch, PR and cost; what it waits for (the ready check's
    /// questions in full, the gate's prompt, run ID and step ID and whether an agent may answer
    /// it, or the blockers); why it failed (each run from the item's run down to the failed step,
    /// and that step's error); the step at work in each run from the item's run down; its newest
    /// review's verdict, commit and blocking findings; and the commands that can come next.
    /// Read only: it reads the local database, doesn't ask GitHub (blockers are as the runner
    /// last stored them) and records nothing. The text cuts the error at 4,000 characters
    Show {
        /// The ticket: `<repo>#<n>`, a bare number, a ticket ULID or a queue item id
        ticket: String,
        /// Output JSON, with nothing cut: `shown_state`, `item` (the item as `queue status
        /// --json` has it), `waits`, `failure`, `running`, `review` and `next`. The same as the
        /// MCP tool `conductor_queue_show`
        #[arg(long)]
        json: bool,
    },
    /// Block until a queue item needs a person (a gate, a failure or a sign-off), an item costs
    /// more than --cost-cap, a step takes longer than usual (slow) or stopped making progress
    /// (stalled), an agent step shows a sign of being stuck, the runner holds new starts for the
    /// usage limit, nothing is left to run, the runner is gone, a release is ready to ship, or the
    /// wait times out. Reads the database, and writes only which slow and stalled steps, which
    /// stuck signs, which usage hold and which ready releases it has reported, and the wait
    /// itself: who started it, what it covers and ignores, and when it returned
    #[command(
        after_help = "Exit codes:\n  0  nothing left to run\n  2  timeout\n  3  stalled: a step is past its usual time and makes no progress (an agent, or a script whose reported progress stands still)\n  4  an item's run or merge waits at a gate for a person\n  5  an item failed or needs a sign-off (items that only wait behind it don't count)\n  6  items are left to run, but the queue runner is not running\n  7  slow: a step takes longer than usual for its repo\n  8  over_cost: with --cost-cap, a running, gated, preparing or merging item has cost more than the cap\n  9  usage_hold: the runner holds new starts until the usage window resets; nothing needs doing\n  10 disk_hold: the runner starts nothing new until there is free disk space (`[queue] min_free_disk_gb`); runs in flight go on, and nothing needs doing if space frees itself\n  11 branch_suites_failed: the device suites of `[queue.branch_suites]` failed twice on a base branch, so the queue merges nothing more into it; `conductor queue branch-suites <repo> --base <branch>` runs them again (`--run`) or accepts the failure (`--accept`)\n  12 stuck: an agent step shows a sign of being stuck, such as no change to its worktree in `[agents] stuck_no_change_turns` turns; it only warns, and the agent goes on\n  13 release_ready: every issue of a release the queue watches is closed and the release hasn't shipped, by the runner's record of it (`releases` in the JSON, with the tickets that wait for it); a person starts the release\n  14 script_waiting: a running script step waits for a person, such as for a dialog on the machine; the output gives its message. The step keeps running and nothing in conductor answers it: tell the owner\n\nA gate goes before a failed item when there are both, and both go before a script that waits for a person; the output lists them all. They go before an item over the cost cap, which goes before a stalled or slow step, which goes before a stuck sign, which goes before a usage hold, which goes before a held base branch, which goes before a disk space hold. A release ready to ship goes after everything else, nothing left to run too: with nothing left to run the wait still returns 0, and every result lists the ready releases of its repos in `releases`. A ready release is reported once per release and set of issues, whoever waits: an issue added and closed later reports it again. A held base branch makes every wait return, as a failed item does, until a person lifts the hold. So does a script that waits for a person, until it clears the wait or its step ends; a new message is a new wait. An item over the cap is only reported, never stopped, and it makes the next wait return at once too, as a failed item does, until it is retried, removed or the cap is raised. A usage hold is reported once per reset time, whoever waits: a later hold with the same reset time doesn't end the wait. A disk space hold is reported once per hold, whoever waits. Each slow step is reported once, and a stalled one again every `[queue] stall_repeat_minutes` (default 30) or after it made progress, whoever waits; the runs go on. Each stuck sign is reported once, whoever waits. An item left failed or unsigned makes the next wait return at once: retry, approve or remove it first, or pass `--ignore`. In the JSON both are `parked`. An item marked with `queue fixing` doesn't end the wait while its mark lasts (it counts as left to run, so the wait doesn't return 0 either); once the mark runs out it ends the wait as parked (5). A ticket edited while its ready check ran (`settling` in `queue status`) doesn't end the wait either: the runner checks it again once its edits settle, and only a re-check that holds it as not ready ends the wait (5). `--exit-on` leaves out the events no one needs to act on, e.g. `--exit-on gate,parked,stalled,done` waits through a slow step. `--ignore <ticket>` is for an item that waits for its owner while others go on: its present gate, failure or hold doesn't end the wait and doesn't count as left to run, but another gate, or a failure after it ran again, does end it, and so does a slow or stalled step. Every outcome lists the ignored items that still wait (`ignored` in the JSON), and names the ones that needed nobody when the wait started (`nothing_to_ignore`), such as a known ticket with no queue item any more (removed, or merged outside the queue). Every result has a `cursor` in the JSON: `--since <cursor>` on the next wait doesn't end it for what that result reported while it stays the same (the same gate, failure, ready-check hold, item over the cap or held base branch), but anything that changed since does, at once. Those items are listed after the new ones (`seen` in the JSON) and don't count as left to run, and unlike `--ignore` they stay in the waiting agent's hands. A wait an agent started (the MCP tool, or the CLI under `CLAUDECODE=1`) watches the queue for the notices: a request it covers that the watch mode and the repo's `[queue.agent]` let an agent act on is in an agent's hands while the wait runs and for `[queue] agent_minutes` (default 15) after it returned, but no longer than that from when the request began to wait unless a `queue fixing` mark lasts. Then its owner is told (`needs_you.waiting`), and at once for a ticket given to `--ignore`. A wait a person started never counts. Any other exit code is an error, such as an unknown repo, or a ticket to ignore that conductor doesn't know, a bare number that matches no queue item or a ticket outside `--repo`, or a cursor that can't be read.\n\nExample:\n  conductor queue wait --repo my-repo --timeout 3600 --json"
    )]
    Wait {
        /// Count only this repo's items (repeat for more repos) [default: every repo]
        #[arg(long, value_name = "SLUG")]
        repo: Vec<String>,
        /// Give up after this many seconds [default: no limit]
        #[arg(long, value_name = "SECS")]
        timeout: Option<u64>,
        /// End the wait only on these events, comma-separated: gate, parked, stalled, slow,
        /// done, runner-gone, over-cost, usage-hold, disk-hold, branch-suites-failed, stuck,
        /// release-ready, script-wait [default: all of them]. A timeout always ends the wait.
        /// Leaving out slow, stalled, stuck, usage-hold, disk-hold or release-ready doesn't use up
        /// that report; leaving out done with no --timeout can wait forever once the queue is
        /// empty
        #[arg(long, value_name = "EVENTS", value_delimiter = ',')]
        exit_on: Vec<conductor_core::queue::QueueWaitEvent>,
        /// Return over_cost (8) when a running, gated, preparing or merging item's runs, with
        /// their child runs, have recorded more than this many US dollars: the sum `workflow
        /// run-stats` reports. It only reports [default: no cap]
        #[arg(long, value_name = "USD", value_parser = conductor_core::queue::parse_cost_cap)]
        cost_cap: Option<f64>,
        /// Don't end the wait for what this ticket needs a person for now: its open gate, its
        /// failure or sign-off, its ready-check hold, or the wait of a script of its run (repeat
        /// for more tickets). `<repo>#<n>`, a bare number, a ticket ULID or a queue item id.
        /// Anything else it needs a person for later ends the wait
        #[arg(long, value_name = "TICKET")]
        ignore: Vec<String>,
        /// Don't end the wait for what an earlier result reported while it stays the same: pass
        /// that result's `cursor` from the JSON. A cursor that can't be read is an error: start
        /// without --since
        #[arg(long, value_name = "CURSOR")]
        since: Option<String>,
        /// Print the result as JSON
        #[arg(long)]
        json: bool,
    },
    /// Show how long a milestone took and where the time went: how long its runs were going,
    /// working and waiting, the stretches with nothing running and why, each ticket's times, and
    /// the chain of tickets that set the end. Reads only the database
    #[command(name = "milestone-report", after_help = MILESTONE_REPORT_JSON)]
    MilestoneReport(MilestoneReportArgs),
    /// The old name of `queue milestone-report`: the same output, and a line on stderr with the
    /// new name
    #[command(hide = true, after_help = MILESTONE_REPORT_JSON)]
    Report(MilestoneReportArgs),
    /// Show what happened since a time: the items that merged and what their runs cost, the items
    /// that need a person now, what agents did (gate answers, approvals, retries, fixing marks and
    /// rechecks, with their notes), the other events the database keeps, and the cost and run
    /// time of the window. Reads only the database
    #[command(after_help = RECAP_JSON)]
    Recap {
        /// The start of the window: a duration back in m, h or d (8h), or an RFC 3339 time
        /// [default: 12h]
        #[arg(long, value_name = "DURATION|TIME")]
        since: Option<String>,
        /// Only this repo's items and actions [default: every repo]
        #[arg(long, value_name = "SLUG")]
        repo: Option<String>,
        /// Print the recap as JSON (its fields are below)
        #[arg(long)]
        json: bool,
    },
    /// Remove tickets from the queue (refused while a run, gate, merge or ticket check is in
    /// flight), or with --release a queued release
    Remove {
        /// Tickets: `<repo>#<n>`, a bare number, a ticket ULID or a queue item id. With
        /// --release, the repo's slug alone
        #[arg(required = true)]
        tickets: Vec<String>,
        /// Unqueue the queued release VERSION of the repo given (`conductor queue remove <repo>
        /// --release <VERSION>`). A run it started goes on. With tickets it is refused (exit 2);
        /// a release that isn't queued is refused with exit 27
        #[arg(long, value_name = "VERSION")]
        release: Option<String>,
    },
    /// Remove every pending, ready, failed or waiting item (or only one repo's). Items whose
    /// run, gate, merge or ticket check is in flight are kept and listed; finished items are
    /// kept. Without --yes, shows what would be removed and removes nothing
    Clear {
        /// Clear only this repo's items [default: every repo]
        #[arg(long, value_name = "SLUG")]
        repo: Option<String>,
        /// Remove the items (without it, only show what would be removed)
        #[arg(long)]
        yes: bool,
        /// Print the report as JSON
        #[arg(long)]
        json: bool,
    },
    /// Move one or several tickets, as a block in the order given, before or after another in the
    /// queue, first (ahead of every ticket not yet started) or last. Give exactly one of
    /// --before, --after, --first and --last. Order matters only for items not yet started:
    /// moving a running, gated, preparing or merging item changes nothing until it is retried,
    /// and the runner's ready check still runs before any start
    #[command(group = clap::ArgGroup::new("place")
        .required(true)
        .multiple(false)
        .args(["before", "after", "first", "last"]))]
    Move {
        /// The tickets to move, as a block in the order given
        #[arg(required = true)]
        tickets: Vec<String>,
        /// Place them directly before this ticket
        #[arg(long, conflicts_with = "after")]
        before: Option<String>,
        /// Place them directly after this ticket
        #[arg(long)]
        after: Option<String>,
        /// Place them ahead of every ticket not yet started (pending or ready); running, gated,
        /// approved, preparing, prepared and merging items keep their places
        #[arg(long)]
        first: bool,
        /// Place them behind every item
        #[arg(long)]
        last: bool,
    },
    /// Sign off on an item that `queue status` shows as `sign-off`: its PR's review was posted as a
    /// COMMENT, and the repo's verify-and-merge is too old to ask at its gate (pipeline base before
    /// 0.31.0). The queue runner then reruns it with the sign-off and merges the PR.
    /// A newer one asks at the `human_review` gate: answer that with `conductor workflow gate-approve`.
    /// On an item shown as `not-ready` (its check found the ticket not ready), it starts the item
    /// anyway, without checking it again. On a `pending` item that waits only for blockers that
    /// aren't synced tickets (their repo isn't registered, or they were never synced), it starts
    /// the item without them and prints them; a blocker added later holds it again
    Approve {
        /// The ticket: `<repo>#<n>`, a bare number, a ticket ULID or a queue item id
        ticket: String,
        #[command(flatten)]
        actor: ActorArg,
    },
    /// Retry a failed item: a failed ticket run resumes from the step `queue status` recommends,
    /// keeping its finished steps, or from --from-step; --start-over starts it over with a new
    /// run instead. A run that can't be resumed is refused with the reason, and nothing changes:
    /// start it over with --start-over. An item that failed in its merge (prepare-merge, merge-prepared or
    /// verify-and-merge) prepares and merges again. An item
    /// whose run found it already fixed is closed with --close-as-fixed, or started over. The
    /// items waiting behind it return to pending and become ready once it merges (at once when
    /// it is closed as fixed). `queue status` shows the recommended command for each item.
    /// With --after, the item waits for another queued ticket to merge first, and the runner
    /// then does the retry; a ticket run gets the new base in its worktree before it runs. On an
    /// item shown as `not-ready`, it checks the ticket again, as `queue recheck` does (`queue
    /// approve` starts it anyway).
    /// An item whose merge stopped at a human_review gate a person rejected with a note is fixed
    /// from that note with --fix-from-note.
    /// An item parked in its ticket run whose own run completed after the park, with its PR open,
    /// is taken on from that run's result (--use-finished-run, the default then): with an
    /// approved or accepted review it goes on to preparing the merge, and no new run starts
    Retry {
        /// The ticket: `<repo>#<n>`, a bare number, a ticket ULID or a queue item id
        ticket: String,
        /// Resume the failed run from this step instead of the recommended one (not for an item
        /// that failed in its merge)
        #[arg(
            long,
            value_name = "STEP",
            conflicts_with_all = [
                "close_as_fixed",
                "start_over",
                "fix_from_note",
                "use_finished_run"
            ]
        )]
        from_step: Option<String>,
        /// For an item whose run found it already fixed: close its GitHub issue as completed,
        /// with a link to the evidence, and finish the item
        #[arg(long, conflicts_with_all = ["start_over", "use_finished_run"])]
        close_as_fixed: bool,
        /// Start the ticket over with a new run, instead of resuming its run (a retry without
        /// options starts over only an item whose run found it already fixed)
        #[arg(long, conflicts_with = "use_finished_run")]
        start_over: bool,
        /// For an item whose merge stopped at the human_review gate a person rejected with a
        /// note: have an agent make the change the note asks for (one fix round: build, test,
        /// push and review), then run the merge again and ask at the gate again if needed
        #[arg(
            long,
            conflicts_with_all = ["close_as_fixed", "start_over", "after", "use_finished_run"]
        )]
        fix_from_note: bool,
        /// For an item parked in its ticket run whose own run completed after the park, with its
        /// PR open: take it on from that run's result. With an approved or accepted review it
        /// goes on to preparing the merge; with any other it is parked again. Starts no new run.
        /// The default for such an item
        #[arg(
            long,
            conflicts_with_all = [
                "close_as_fixed",
                "start_over",
                "fix_from_note",
                "from_step",
                "after"
            ]
        )]
        use_finished_run: bool,
        /// Wait for this queued ticket to merge (or be closed as fixed) first: the item is
        /// pending until then, and needs a person again if that ticket fails or leaves the queue.
        /// Refused when that ticket already merged: retry without it
        #[arg(long, value_name = "TICKET", conflicts_with = "close_as_fixed")]
        after: Option<String>,
        /// Give the agent step --from-step names a limit of N turns, for each of its attempts in
        /// the resumed run, instead of its `max_turns` in the .wf file and `[agents] max_turns`.
        /// Later steps keep their own limit, and a retry without it has the usual limits again.
        /// For an item whose run stopped at an agent's turn limit twice in a row; its reason in
        /// `queue status` gives the command. An agent may make such a retry once for an item,
        /// when the worktree changed between the two stops and the item is under its cost cap
        #[arg(
            long,
            value_name = "N",
            requires = "from_step",
            conflicts_with_all = [
                "close_as_fixed",
                "start_over",
                "fix_from_note",
                "use_finished_run"
            ]
        )]
        max_turns: Option<u32>,
        #[command(flatten)]
        actor: ActorArg,
    },
    /// Check a ticket that hasn't started again, whatever its ready check said: passed, not ready,
    /// failed to run or overridden. The check is due at once and the ticket doesn't start before
    /// it ends; it keeps its place in the queue and its blockers. If the check finds it not ready,
    /// it is held. Use it after editing a ticket that passed: an edit alone only checks a ticket
    /// shown as `not-ready` again. Refused for a ticket that started or finished, that was added
    /// with --no-check or whose check was skipped, and in a repo with `queue_check = false`.
    /// Changes nothing, and says so, when the check is already due or running
    Recheck {
        /// The ticket: `<repo>#<n>`, a bare number, a ticket ULID or a queue item id
        ticket: String,
        #[command(flatten)]
        actor: ActorArg,
    },
    /// Answer a ticket its ready check held as not ready, in one command: post the text as a
    /// comment on its GitHub issue with the `gh` account in use, sync the issue (its comments are
    /// read live, its "blocked by" links and the state of each blocker are stored, and each blocker
    /// that is a synced ticket is read again), then check it again as `queue recheck` does.
    /// Refused, posting nothing, for a ticket that isn't held as not ready, one that isn't a GitHub
    /// issue, an empty text, a text that names a private registered repo (as `github check-text`
    /// finds it) and whatever `queue recheck` refuses; an agent needs `answer_holds`. If the sync or
    /// the check fails after the post, the comment stays: the error says it was posted and which
    /// command to run next, so don't post it again
    #[command(group = clap::ArgGroup::new("text")
        .required(true)
        .args(["body", "body_file"]))]
    Answer {
        /// The ticket: `<repo>#<n>`, a bare number, a ticket ULID or a queue item id
        ticket: String,
        /// The answer to post
        #[arg(long)]
        body: Option<String>,
        /// Read the answer from this file (`-` reads stdin)
        #[arg(long, value_name = "PATH")]
        body_file: Option<std::path::PathBuf>,
        #[command(flatten)]
        actor: ActorArg,
    },
    /// The device suites on a base branch (`[queue.branch_suites]` in the repo's
    /// `.conductor/pipeline.toml`): the setting, the merges counted since the last good commit,
    /// the run going on, the last run and its result, and the hold of the queue's merges after
    /// two failures. With --run, run the suites again on the base's newest commit: a pass lifts
    /// the hold. With --accept, lift the hold without a pass, for example to let the fix's PR
    /// merge; the suites run again at the next run: after the next merge, or at the release with
    /// `runs_only_at_release = true`. --accept is a person's decision: an agent is refused in
    /// every watch mode
    BranchSuites {
        /// The repo's slug
        repo: String,
        /// The base branch, such as `release/2.9`
        #[arg(long, value_name = "BRANCH")]
        base: String,
        /// Run the suites again on the base's newest commit; refused while a run goes on
        #[arg(long, conflicts_with = "accept")]
        run: bool,
        /// Lift the hold without a pass: the newest commit becomes the last good one
        #[arg(long)]
        accept: bool,
        /// Print the state as JSON
        #[arg(long)]
        json: bool,
        #[command(flatten)]
        actor: ActorArg,
    },
    /// Mark a failed item as being fixed, with a note, so it stops needing a person: it shows as
    /// waiting, the runner doesn't start it and the items behind it keep waiting. A retry,
    /// --clear or the time limit ends the mark; after the time limit the item needs a person
    /// again. Running it again replaces the note and restarts the clock
    Fixing {
        /// The ticket: `<repo>#<n>`, a bare number, a ticket ULID or a queue item id
        ticket: String,
        /// What is being done about it (at most 200 characters)
        #[arg(long, required_unless_present = "clear", conflicts_with = "clear")]
        note: Option<String>,
        /// How many hours the mark lasts, 1 to 24 [default: 4]
        #[arg(long = "for", value_name = "HOURS", conflicts_with = "clear")]
        hours: Option<u32>,
        /// Remove the mark: the item is failed again and needs a person
        #[arg(long)]
        clear: bool,
        #[command(flatten)]
        actor: ActorArg,
    },
    /// Show or set the watch mode: what an agent may do with queue items on this machine (#3999).
    /// Without a mode it shows the one in force, until when, what it allows and the modes there
    /// are. With one it sets it, for --for when given, else until it is changed; when the time is
    /// up the mode is `off` again. `off` (the default) lets an agent do nothing, `day` lets it
    /// answer holds (`queue recheck`) and retry, and `night` also lets it answer plan,
    /// review_stop, pipeline and removed_tests gates and set one `queue fixing` mark of an hour;
    /// `day` and `night` cap an item's cost at $20. `[queue.watch_modes.<name>]` in config.toml
    /// changes them or adds others. A repo's `[queue.agent]` in .conductor/pipeline.toml sets the
    /// most any mode allows there; without it an agent may do nothing in that repo. Only a person
    /// sets the mode: the call is refused (exit 74) in an agent's shell (CLAUDECODE=1), also with
    /// --actor person
    #[command(name = "watch-mode")]
    WatchMode {
        /// The mode to set: off, day, night or one of config.toml's
        mode: Option<String>,
        /// How long it lasts: 10h, 90m, 2d. Without it, until it is changed
        #[arg(long = "for", value_name = "DURATION", requires = "mode")]
        duration: Option<String>,
        /// Print the mode in force as JSON: mode, until, limits
        #[arg(long)]
        json: bool,
        #[command(flatten)]
        actor: ActorArg,
    },
    /// Hold an item's merge until another queued ticket merges (or is closed as fixed). The
    /// item keeps its state, its ticket run goes on and its PR is still prepared; only its merge
    /// waits, and the prepared items behind it may merge first. If the other ticket fails, needs
    /// a person or leaves the queue, the hold ends and the item is parked as a failed merge with
    /// the reason once it is approved or prepared (`queue retry` then runs the merge again). For
    /// a pending, ready, running, gated, approved, preparing or prepared item; to have a failed
    /// item wait, use `queue retry --after`.
    /// Running it again replaces the hold
    Hold {
        /// The ticket: `<repo>#<n>`, a bare number, a ticket ULID or a queue item id
        ticket: String,
        /// The queued ticket whose merge the item's merge waits for
        #[arg(
            long,
            value_name = "TICKET",
            required_unless_present = "clear",
            conflicts_with = "clear"
        )]
        after: Option<String>,
        /// End the hold: the item merges at its turn
        #[arg(long)]
        clear: bool,
    },
    /// Start the queue runner: one process per machine that starts ready items (up to `[queue]
    /// max_concurrent` at a time), watches their runs, prepares approved PRs side by side with
    /// prepare-merge, merges prepared PRs one at a time per repo and base with merge-prepared
    /// (verify-and-merge in a repo without it) and moves each item along. It also resumes
    /// workflow runs whose process died, queued or not. Reports the runner already running,
    /// cancels its pending stop and clears a usage hold, so the next launch is checked again
    ///
    /// With the runner's launchd agent installed (`conductor queue service install`, macOS), the
    /// agent starts it, on the installed conductor. Without it, the runner is a detached process.
    ///
    /// Before each poll the runner looks whether its database file is still the one it opened.
    /// When the file is deleted, or another file replaced it, at two looks in a row, it polls no
    /// more, logs why and exits with code 77. Start it again with `conductor queue run`.
    Run {
        /// Run the loop in this process instead of starting a detached one
        #[arg(long)]
        foreground: bool,
    },
    /// Ask the queue runner to stop starting items and exit. Runs already started keep going,
    /// but a stopped runner records none of them ending and merges nothing. The runner exits
    /// with 0 and stays down until `queue run` or, with its launchd agent installed, the next
    /// login. To hold the queue and keep the runner up, or to hold it across a reboot, use
    /// `queue pause`
    Stop,
    /// Pause the queue: the runner keeps running, records the runs that end, resumes runs after
    /// a usage limit or a dead engine and keeps its claim, but starts no ticket run and no
    /// ticket check. Runs in flight keep going, unless --in-flight pauses them too. Stored, so it
    /// outlasts `queue stop` + `queue run` and a reboot, and holds with no runner running: the
    /// way to keep the queue held across a reboot. Pausing a paused queue replaces the pause
    #[command(
        after_help = "--in-flight pauses the run of each item under way (ticket runs, preparations and merges) at its next step: the step that runs finishes first. A run someone had paused before is left as it is. `conductor queue resume` resumes the runs this pause paused, before anything new starts, and no others.\n\n--except leaves the named tickets out: they start, go on and merge as usual, and go first in a pool's line. Runs of other items already under way go on unless --in-flight is given.\n\nExamples:\n  conductor queue pause --in-flight --reason \"installing 1.2.0\"\n  conductor queue pause --except 4351 --in-flight\n  conductor queue pause --except alpha#12 alpha#13 --let-merges-finish"
    )]
    Pause {
        /// Why the queue is paused (at most 200 characters), shown by `queue status`
        #[arg(long)]
        reason: Option<String>,
        /// End the pause by itself after this long: 30m, 2h, 1d (at most 30 days). Without
        /// it the pause lasts until `queue resume`
        #[arg(long = "for", value_name = "DURATION")]
        for_: Option<String>,
        /// Still merge approved items while paused, so the queue drains. Without it they wait
        /// too
        #[arg(long)]
        let_merges_finish: bool,
        /// Also pause the runs of the items under way at their next step. `queue resume`
        /// resumes the runs this paused, and no others
        #[arg(long)]
        in_flight: bool,
        /// Leave these tickets out (`N` or `repo#N`): they start, go on and merge as usual
        #[arg(long, value_name = "TICKET", num_args = 1..)]
        except: Vec<String>,
    },
    /// End the queue pause: first resume the runs `queue pause --in-flight` paused, then the
    /// runner's next poll starts the next item
    Resume,
    /// See the queue's pools, with who holds and who waits for a place, and change how many
    /// places one has, and which workflows use it, while the runner goes on
    Pool {
        #[command(subcommand)]
        command: PoolCommands,
    },
    /// Give the runs started outside the queue their pool places while no queue runner is
    /// running, until none waits (internal: conductor starts it itself)
    ///
    /// Before each poll it looks whether its database file is still the one it opened. When the
    /// file is deleted, or another file replaced it, at two looks in a row, it logs why and exits
    /// with code 77. Conductor starts it again when it is needed.
    #[command(hide = true)]
    ServeOutside,
    /// Run the queue runner as a launchd user agent, which starts it at every login (macOS)
    Service {
        #[command(subcommand)]
        command: QueueServiceCommands,
    },
}

/// `conductor queue service`: the queue runner's launchd agent, com.devinrosen.conductor-queue.
#[derive(Subcommand)]
pub enum QueueServiceCommands {
    /// Run the queue runner as a launchd user agent: now, at every login, and again after it
    /// exits with an error (macOS)
    ///
    /// Writes ~/Library/LaunchAgents/com.devinrosen.conductor-queue.plist and starts the agent,
    /// which runs `conductor queue run --foreground` with the installed conductor's full path.
    /// Run again, it replaces the installed agent.
    ///
    /// A runner that is running, started without the agent or by it, is asked to stop first, as
    /// `queue stop` does, and waited for up to 120 seconds; runs under way go on. When it doesn't
    /// exit, nothing is installed.
    ///
    /// The agent stores a PATH, and CONDUCTOR_HOME when it is set, but no other variable. After
    /// `queue stop` the runner stays down until `queue run` or the next login; `queue run` then
    /// starts the agent. The runs it started go on when it stops. Its log is
    /// ~/.conductor/logs/queue-runner.log.
    ///
    /// The agent runs only while you are logged in on the Mac. Run `queue service uninstall`
    /// before you delete a conductor home: launchd starts the runner again after an error.
    Install,
    /// Stop the queue runner as `queue stop` does, wait for it to exit, and remove the launchd
    /// agent. A runner started without the agent is left alone
    Uninstall,
    /// Show whether the queue runner's launchd agent is installed and running, its pid, build,
    /// whether that build is older than the installed conductor, and its log. Exits 0 in every
    /// state: read `--json`
    Status {
        /// Print the status as JSON
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
pub enum PoolCommands {
    /// Show every pool: its size and where that comes from, and who has or waits for a place,
    /// each with its ticket or workflow, and which workflows use it: set live, by the config or
    /// built in. Needs no running queue runner
    List {
        /// Output JSON: `pools` and `unpooled`, as in `GET /api/pools`, `assignments`, as in
        /// `GET /api/pool-assignments`, and `waiter_ranks`, where each waiter stands in line
        #[arg(long)]
        json: bool,
    },
    /// Give a pool another number of places, from the runner's next poll on. The size outlasts
    /// `queue stop` + `queue run` and wins over the config until `queue pool reset` or the end
    /// of `--for`. Lowering it stops nothing: whoever has a place keeps it until it is done.
    /// More `agent` places use up the Claude usage window faster, so that one also prints the
    /// latest usage reading
    Set {
        /// The pool, as `queue pool list` shows it: `agent`, `merge:<repo>/<base>`, or a
        /// pattern such as `merge:*` (quote it), whose size each pool it sizes gets. `external`
        /// has no limit, so its size can't be set
        pool: String,
        /// The number of places. 0 holds the pool: nobody gets a new place. (Only in the config
        /// does 0 count as 1)
        capacity: u32,
        /// Go back to the config's size by itself after this long: 30m, 2h, 1d (at most 30
        /// days). Without it the size lasts until `queue pool reset`
        #[arg(long = "for", value_name = "DURATION")]
        for_: Option<String>,
    },
    /// Give a pool its size from the config back, as the queue runner last recorded it when it
    /// started
    Reset {
        /// The pool or pattern whose size was set live
        pool: String,
    },
    /// Choose the pool in which a workflow's runs take their places, for the runs that start
    /// from now on. It outlasts `queue stop` + `queue run` and wins over the config until `queue
    /// pool unassign` or the end of `--for`. A run keeps the pool it started with. Of several
    /// assignments the most specific wins: a workflow in one repo, a workflow, `*` in one repo,
    /// `*`. Prints those that still win over the new one, with the command that changes them
    Assign {
        /// The workflow, such as `review-pr`, or `*` (quote it) for every workflow without an
        /// assignment of its own
        workflow: String,
        /// The pool, or `none`: those runs take no place. Runs that the queue starts always have
        /// a pool
        pool: String,
        /// Only for runs in this repo
        #[arg(long, value_name = "REPO")]
        repo: Option<String>,
        /// Which runs: those the queue starts, those started outside it, or all. A run started
        /// outside the queue takes one place per agent step, ahead of the queue's own
        #[arg(long, value_enum, default_value_t = conductor_core::queue::assignments::RunsChoice::ASSIGN_DEFAULT.into())]
        runs: RunsArg,
        /// Give the pool this many places. Needed for a pool that doesn't exist yet; on another
        /// it is `queue pool set`, with the same `--for`
        #[arg(long, value_name = "N")]
        capacity: Option<u32>,
        /// Go back to the config's or the built-in assignment by itself after this long: 30m,
        /// 2h, 1d (at most 30 days). Without it the assignment lasts until `queue pool unassign`
        #[arg(long = "for", value_name = "DURATION")]
        for_: Option<String>,
    },
    /// Remove a live assignment, so that the one of the config or the built-in one counts again
    /// for the runs that start from now on. Without `--repo` the assignments for single repos
    /// stay, and are printed
    Unassign {
        /// The workflow, or `*` (quote it)
        workflow: String,
        /// Remove the assignment for this repo
        #[arg(long, value_name = "REPO")]
        repo: Option<String>,
        /// For which runs to remove it
        #[arg(long, value_enum, default_value_t = conductor_core::queue::assignments::RunsChoice::UNASSIGN_DEFAULT.into())]
        runs: RunsArg,
    },
    /// Run a command with a place in a pool, so that it takes turns with the steps and the other
    /// commands that use the pool, whoever starts it: an agent, a merge or a person. It waits in
    /// line and says on stderr who has the place, runs the command and gives the place back. In a
    /// run whose tree or queue item has the pool's place already, the command starts at once.
    /// Exits with the command's exit code (128 + the signal when one ended it, 127 when there is
    /// no such command), or 75 when `--max-wait` runs out
    Run {
        /// The pool, as `[step_pools]` names one, such as `simulator`. One without a size has one
        /// place. Not `agent`, `check` or `merge`, which are the queue's own
        pool: String,
        /// Give up after waiting this long: 30s, 10m, 2h, 1d (at most 30 days). The command then
        /// doesn't run, and the exit code is 75. Without it, it waits as long as it takes
        #[arg(long, value_name = "DURATION")]
        max_wait: Option<String>,
        /// What the command is for, such as "Test the parser". The pool list and `queue status`
        /// show it in front of the program's name, cut to 80 characters. Everyone who can see the
        /// pool list sees it, so it must not hold a secret. Without it, a command started outside
        /// a run in a registered worktree shows that worktree
        #[arg(long, value_name = "TEXT")]
        label: Option<String>,
        /// The command and its arguments, after `--`. The pool list shows the program's name and
        /// none of the arguments
        #[arg(last = true, required = true, value_name = "COMMAND")]
        command: Vec<String>,
    },
}

/// `--runs` of the pool assignments.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum RunsArg {
    /// The runs the queue starts
    Queue,
    /// The runs started in any other way
    Outside,
    /// Both
    All,
}

impl From<conductor_core::queue::assignments::RunsChoice> for RunsArg {
    fn from(runs: conductor_core::queue::assignments::RunsChoice) -> Self {
        use conductor_core::queue::assignments::RunsChoice;
        match runs {
            RunsChoice::Queue => Self::Queue,
            RunsChoice::Outside => Self::Outside,
            RunsChoice::All => Self::All,
        }
    }
}

impl From<RunsArg> for conductor_core::queue::assignments::RunsChoice {
    fn from(runs: RunsArg) -> Self {
        match runs {
            RunsArg::Queue => Self::Queue,
            RunsArg::Outside => Self::Outside,
            RunsArg::All => Self::All,
        }
    }
}

#[derive(Subcommand)]
pub enum UsageCommands {
    /// Would a run of a workflow be admitted? Makes the decision `workflow run` makes
    /// (exit 0 either way; read `admitted`)
    Check {
        /// Workflow name
        workflow: String,
        /// Repo slug: sizes the run from this repo's history and finds the workflow's definition there
        #[arg(long)]
        repo: Option<String>,
        /// Output JSON
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
pub enum AgentCommands {
    /// Run a Claude agent for a worktree (spawned as a headless subprocess)
    Run {
        /// Agent run ID (from agent_runs table)
        #[arg(long)]
        run_id: String,
        /// Path to the worktree directory
        #[arg(long)]
        worktree_path: String,
        /// Prompt for Claude (use --prompt-file for large prompts)
        #[arg(long)]
        prompt: Option<String>,
        /// Read prompt from a file (avoids OS arg length limits for large diffs)
        #[arg(long)]
        prompt_file: Option<String>,
        /// Resume a previous Claude session
        #[arg(long)]
        resume: Option<String>,
        /// Model to use (e.g. "sonnet", "claude-opus-5-5"). Overrides per-worktree and global defaults.
        #[arg(long)]
        model: Option<String>,
        /// Named GitHub App bot identity to use (matches [github.apps.<name>] in config).
        #[arg(long)]
        bot_name: Option<String>,
        /// Override the permission mode for this run. Valid values: "plan", "repo-safe" (read-only repo agents using --allowedTools restriction).
        #[arg(long)]
        permission_mode: Option<String>,
        /// Additional plugin directories to pass to the Claude CLI
        #[arg(long = "plugin-dir")]
        plugin_dirs: Vec<String>,
    },
    /// Create a new GitHub issue (called by agents during a run)
    CreateIssue {
        /// Issue title
        #[arg(long)]
        title: String,
        /// Issue body
        #[arg(long)]
        body: String,
        /// Milestone title to file the issue in (must be an open milestone)
        #[arg(long)]
        milestone: Option<String>,
        /// Agent run ID (defaults to $CONDUCTOR_RUN_ID env var)
        #[arg(long)]
        run_id: Option<String>,
    },
}

#[derive(Subcommand)]
pub enum WorkflowCommands {
    /// List active workflow runs across all repos
    Active {
        /// Print JSON: the active `runs`, each with what it waits on in `wait`, and the runs in
        /// `pending_usage_resumes`, which go on after a usage reset
        #[arg(long)]
        json: bool,
    },
    /// List workflow run history for a repository
    Runs {
        /// Repository slug
        repo: String,
        /// Filter by worktree slug, branch or path
        worktree: Option<String>,
        /// Leave out runs dismissed with `conductor workflow dismiss`
        #[arg(long)]
        exclude_dismissed: bool,
    },
    /// List available workflow definitions for a repo/worktree
    List {
        /// Repo slug (required unless --path is given)
        #[arg(required_unless_present = "path")]
        repo: Option<String>,
        /// Worktree slug, branch or path (required unless --path is given)
        #[arg(required_unless_present = "path")]
        worktree: Option<String>,
        /// Path to a repo root directory; skips DB lookup
        #[arg(long, conflicts_with_all = &["repo", "worktree"])]
        path: Option<String>,
    },
    /// Run a workflow
    #[command(
        after_help = "Examples:\n  conductor workflow run ticket-to-pr my-repo my-worktree\n  conductor workflow run ticket-to-pr   (from inside a conductor worktree: runs on that worktree)\n  conductor workflow run ticket-to-pr my-repo my-worktree --input key=value\n  conductor workflow run draft-release-notes --pr https://github.com/org/repo/pull/42\n  conductor workflow run publish-docs --pr org/repo#42 --input force=true\n  conductor workflow run draft-release-notes --repo my-repo\n  conductor workflow run workflow-postmortem --workflow-run 01ABC123\n  conductor workflow run ticket-to-pr --ticket 01KKFYDVE7F0X5KPR9Q7CX6SJ3\n  conductor workflow run ticket-to-pr --ticket '#42' --repo my-repo\n  conductor workflow run ticket-to-pr --ticket my-repo#42\n  conductor workflow run review-pr my-repo --pr 42 --background\n  conductor workflow run ticket-to-pr my-repo my-worktree --wait --json\n\n--wait prints the run ID on its first line (`run_id: <id>`, or `{\"run_id\":\"<id>\"}` with\n--json), then waits like `conductor workflow wait <id>` and exits with its code: 0 completed,\n1 failed or cancelled, 2 timeout, 3 stalled, 4 waiting at a gate. A usage admission refusal\nexits 71 before any run exists; any other failure before the run ID line exits 1.\nInterrupting --wait leaves the run going."
    )]
    Run {
        /// Workflow name (must match a .conductor/workflows/<name>.wf file)
        name: String,
        /// Repo slug. With <WORKTREE> also left out and no --pr, --repo, --workflow-run or
        /// --ticket, defaults to the repo of the worktree holding the current directory
        repo: Option<String>,
        /// Worktree slug, branch or path. With <REPO> also left out and no --pr, --repo,
        /// --workflow-run or --ticket, defaults to the worktree holding the current directory
        worktree: Option<String>,
        /// Run the workflow against a GitHub PR URL or `owner/repo#N` (e.g.
        /// https://github.com/owner/repo/pull/123); with a registered repo given first, also a
        /// bare number, which runs on the PR's linked worktree
        #[arg(long, conflicts_with_all = &["worktree", "repo_flag", "workflow_run", "ticket"])]
        pr: Option<String>,
        /// Run a repo-targeted workflow without a worktree (conflicts with positional repo/worktree
        /// and --pr). With --ticket, names the ticket's repo instead
        #[arg(long = "repo", conflicts_with_all = &["repo", "worktree", "pr", "workflow_run"])]
        repo_flag: Option<String>,
        /// Run the workflow targeting a prior workflow run (e.g. for postmortem workflows)
        #[arg(long, conflicts_with_all = &["repo", "worktree", "pr", "repo_flag", "ticket"])]
        workflow_run: Option<String>,
        /// Run the workflow against a ticket, with no worktree: a ULID, `#N`, `N` or
        /// `<repo>#N`. A bare number uses --repo or the current directory's repo. To run on a
        /// worktree with its ticket, link them (`conductor tickets link <ticket> <repo>
        /// <worktree>`) and pass the worktree instead
        #[arg(long, conflicts_with_all = &["repo", "worktree", "pr", "workflow_run"])]
        ticket: Option<String>,
        /// Model to use for agent steps
        #[arg(long)]
        model: Option<String>,
        /// Dry-run mode: show what would be committed without doing it
        #[arg(long)]
        dry_run: bool,
        /// Continue past step failures
        #[arg(long)]
        no_fail_fast: bool,
        /// Step timeout in seconds (default: 43200 = 12 hours)
        #[arg(long, default_value = "43200")]
        step_timeout_secs: u64,
        /// Input variables (key=value pairs)
        #[arg(long = "input", value_name = "KEY=VALUE")]
        inputs: Vec<String>,
        /// Run the workflow in the background: print the run ID and exit immediately
        #[arg(long)]
        background: bool,
        /// Start the run in the background, print its ID, then wait on it like
        /// `conductor workflow wait` (same output and exit codes; 71 when usage admission refuses)
        #[arg(long, conflicts_with = "background")]
        wait: bool,
        /// With --wait: give up after this many seconds (default: wait until finished or stalled)
        #[arg(long, requires = "wait")]
        timeout: Option<u64>,
        /// With --wait: report a stall when a non-terminal run shows no lease or step activity
        /// for this many seconds (default: 2x the engine lease TTL)
        #[arg(long, requires = "wait")]
        stall_after: Option<u64>,
        /// With --wait: keep waiting while a gate waits for a person, instead of returning with
        /// exit code 4
        #[arg(long, requires = "wait")]
        through_gates: bool,
        /// With --wait: print the run ID line and the summary as JSON
        #[arg(long, requires = "wait")]
        json: bool,
        /// Internal: set on the process `--background` starts; the fd to write the run ID to
        #[arg(long, hide = true, conflicts_with = "background")]
        background_notify_fd: Option<i32>,
        /// Additional plugin directories to pass to agent sessions (appended to repo-level plugin_dirs)
        #[arg(long = "plugin-dir")]
        plugin_dirs: Vec<String>,
        /// Start even if the usage admission check refuses (recorded on the run)
        #[arg(long)]
        force: bool,
        /// Internal: the admission decision (JSON) a `--background` parent already made
        #[arg(long, hide = true)]
        usage_admission: Option<String>,
    },
    /// Internal: start the run or resume a JSON spec on stdin describes, detached.
    /// Used by `conductor mcp serve`; the name and spec are a contract between builds.
    #[command(name = "launch-detached", hide = true)]
    LaunchDetached {
        /// The fd to report the run ID (or an `ERROR:` line) on
        #[arg(long)]
        notify_fd: i32,
    },
    /// Show details of a workflow run
    #[command(name = "run-show", alias = "show")]
    RunShow {
        /// Workflow run ID
        id: String,
        /// Print the run as JSON, with its `steps`; each running or waiting one has its `pool`
        #[arg(long)]
        json: bool,
    },
    /// Show the agent log of a workflow step: its final result, the last messages, or everything
    #[command(
        name = "step-log",
        after_help = "Example:\n  conductor workflow step-log <run-id> plan\n  conductor workflow step-log <run-id> plan --mode tail --lines 50\n  conductor workflow step-log <run-id> plan --mode prompt\n  conductor workflow step-log <run-id> plan --mode timeline"
    )]
    StepLog {
        /// Workflow run ID
        run_id: String,
        /// Step name (as shown by run-show)
        step_name: String,
        /// What to show: result (final message), tail (last messages), full (whole log), prompt (the prompt the agent was given) or timeline (its text updates and commands with their durations)
        #[arg(long, default_value = "result")]
        mode: String,
        /// Number of messages for --mode tail (default 20, max 200)
        #[arg(long)]
        lines: Option<usize>,
    },
    /// Block until a workflow run (and its child runs) finishes, stalls, waits at a gate, or times out
    #[command(
        after_help = "Exit codes:\n  0  run completed\n  1  run failed or was cancelled\n  2  timeout (the run is still going)\n  3  stalled (no lease or step activity for --stall-after seconds; the run has not necessarily ended)\n  4  waiting at a gate (in the run or a child run)\n\nExits 2, 3 and 4 do not mean the run ended. Wait again, or check `conductor workflow active` before resuming or starting work that conflicts with the run. With --json, a stall carries stall_reason, last_signal_age_secs, lease_age_secs and step_activity_age_secs.\n\nA finished review-pr run, or the newest review-pr run below the run once it has finished, adds a `review:` line, e.g. `review: changes requested, 2 blocking findings`, and with --json a `review` object: run_id, pr_number, commit, approved, event (APPROVE, COMMENT or REQUEST_CHANGES; null when nothing was posted) and blocking (file, line, reviewer, text). A review that asks for changes still exits 0.\n\nExample:\n  conductor workflow wait <run-id> --timeout 3600 --json"
    )]
    Wait {
        /// Workflow run ID
        id: String,
        /// Give up after this many seconds (default: wait until finished or stalled)
        #[arg(long)]
        timeout: Option<u64>,
        /// Report a stall when a non-terminal run shows no lease or step activity for this many
        /// seconds (default: 2x the engine lease TTL)
        #[arg(long)]
        stall_after: Option<u64>,
        /// Keep waiting while a gate waits for a person, instead of returning with exit code 4
        #[arg(long)]
        through_gates: bool,
        /// Print the summary as JSON
        #[arg(long)]
        json: bool,
    },
    /// Time, review cycles, tokens and cost per step for a workflow run and its child runs
    #[command(
        name = "run-stats",
        after_help = "Examples:\n  conductor workflow run-stats <run-id>\n  conductor workflow run-stats <ticket-to-pr-id> <iterate-pr-id>\n  conductor workflow run-stats <run-id> --compare <other-run-id> --json"
    )]
    RunStats {
        /// Workflow run ID(s); several are combined into one report (e.g. a ticket-to-pr run
        /// and its follow-up iterate-pr run)
        #[arg(required = true, num_args = 1..)]
        run_ids: Vec<String>,
        /// Run ID(s) to compare against, side by side (several are combined)
        #[arg(long, num_args = 1..)]
        compare: Vec<String>,
        /// Print JSON instead of text
        #[arg(long)]
        json: bool,
    },
    /// Show a review-pr run's findings, scope, reviewers and posted review
    #[command(
        name = "review-show",
        after_help = "Examples:\n  conductor workflow review-show <review-run-id>\n  conductor workflow review-show <ticket-to-pr-or-iterate-pr-id>   # its latest review\n  conductor workflow review-show --repo my-repo --pr 123 --json"
    )]
    ReviewShow {
        /// review-pr run ID, or a parent ticket-to-pr / iterate-pr run ID (its latest review)
        run_id: Option<String>,
        /// Repo slug; with --pr, shows the latest review-pr run for that PR
        #[arg(long, requires = "pr", conflicts_with = "run_id")]
        repo: Option<String>,
        /// PR number (requires --repo)
        #[arg(long, requires = "repo", conflicts_with = "run_id")]
        pr: Option<u64>,
        /// Print JSON instead of text
        #[arg(long)]
        json: bool,
    },
    /// Draw a workflow as a Mermaid flowchart (or its graph as JSON)
    ///
    /// Resolves <NAME> as `workflow validate` and `workflow run` do: the worktree, the repo's
    /// .conductor/workflows/, then the pinned pipeline base. It validates the workflow first
    /// and marks the steps with errors. It exits 0 when it drew a diagram, errors included,
    /// and non-zero when the workflow doesn't resolve or parse, or --focus names no step.
    #[command(
        after_help = "Examples:\n  conductor workflow diagram review-pr conductor-ai\n  conductor workflow diagram ticket-to-pr --depth 1\n  conductor workflow diagram review-pr --focus review-aggregator --format json\n  conductor workflow diagram --file .conductor/workflows/verify.wf\n  conductor workflow diagram --template-file conductor-core/templates/ticket-to-pr.wft"
    )]
    Diagram {
        /// Workflow name (required unless --file or --template-file is set)
        #[arg(required_unless_present_any = ["file", "template_file"], conflicts_with_all = ["file", "template_file"])]
        name: Option<String>,
        /// Repo slug (optional; auto-detected from CWD when omitted). Alone, it means the repo's main checkout
        repo: Option<String>,
        /// Worktree slug, branch or path (optional; auto-detected from CWD when omitted)
        worktree: Option<String>,
        /// Levels of `call workflow` to draw as the child's own graph; 0 draws each as one node
        #[arg(long, default_value_t = 0)]
        depth: u32,
        /// Draw each plain `do { … }` block as one node
        #[arg(long)]
        collapse_do: bool,
        /// Draw only this step and what it contains: a step name, or a block's id as the diagram shows it
        #[arg(long, value_name = "STEP")]
        focus: Option<String>,
        /// Output format
        #[arg(long, value_enum, default_value_t = DiagramFormatArg::Mermaid)]
        format: DiagramFormatArg,
        /// Draw this .wf file instead of a workflow by name
        #[arg(long, value_name = "PATH", conflicts_with = "template_file")]
        file: Option<std::path::PathBuf>,
        /// Draw the body of this .wft workflow template
        #[arg(long, value_name = "PATH")]
        template_file: Option<std::path::PathBuf>,
        /// Don't validate first, so no step is marked with errors
        #[arg(long)]
        no_validate: bool,
    },
    /// Validate a workflow definition (agents, schemas, scripts, gate types, variables)
    Validate {
        /// Workflow name (required unless --all is set)
        name: Option<String>,
        /// Validate all workflows in .conductor/workflows/
        #[arg(long, conflicts_with = "name")]
        all: bool,
        /// Repo slug (optional; auto-detected from CWD when omitted: the worktree, or a registered repo's main checkout)
        repo: Option<String>,
        /// Worktree slug, branch or path (optional; auto-detected from CWD when omitted)
        worktree: Option<String>,
        /// Directory to validate against: inside a registered worktree or repo checkout it
        /// resolves to that target; any other directory, or any directory when no database is available, is used as-is
        #[arg(long, conflicts_with_all = &["repo", "worktree"])]
        path: Option<String>,
        /// Also validate the embedded workflow templates (.wft)
        #[arg(long)]
        templates: bool,
        /// Also smoke-start each workflow that passes validation: a recorded engine
        /// dry run (no script step executes, gates auto-approve) that stops at the
        /// first agent step and cancels. No model calls and no side effects.
        #[arg(long)]
        dry_run: bool,
        /// Input variables for the smoke run (key=value pairs)
        #[arg(long = "input", value_name = "KEY=VALUE", requires = "dry_run")]
        inputs: Vec<String>,
        /// Print one JSON object per smoke (one per line) instead of the human output
        #[arg(long, requires = "dry_run", conflicts_with = "templates")]
        json: bool,
        /// Use an unpacked pipeline base (a scripts/release/package-base.sh tarball extracted
        /// there) instead of the release the repo pins, whatever its version: no download
        /// and no release checksum. Same as setting CONDUCTOR_PIPELINE_BASE_DIR. A repo that
        /// pins no base is unaffected
        #[arg(long, value_name = "DIR")]
        base_dir: Option<std::path::PathBuf>,
    },
    /// Resume a failed or stalled workflow run
    #[command(
        after_help = "A child run is resumed through the root run of its tree, and --from-step then names a step of the root. A queue item's current run is resumed by the queue runner, only while the item is failed and offers a resume, and takes no --model, --max-turns, --restart or --force; see conductor queue status and conductor queue retry.\n\nA run that failed because an agent step stopped at its turn limit twice in a row goes on with more turns for that step with --from-step <step> --max-turns N.\n\nExamples:\n  conductor workflow resume 01ABC123 --restart\n  conductor workflow resume 01ABC123 --from-step run-tests\n  conductor workflow resume 01ABC123 --from-step implement --max-turns 500\n  # Find run IDs: conductor workflow runs my-repo"
    )]
    Resume {
        /// Workflow run ID
        id: String,
        /// Resume from a specific step name (re-runs from that step onward)
        #[arg(long)]
        from_step: Option<String>,
        /// Model override for agent steps
        #[arg(long)]
        model: Option<String>,
        /// Restart a failed or stopped run from the beginning (reuse same run record; a completed run can't be restarted)
        #[arg(long)]
        restart: bool,
        /// Resume even if the usage admission check refuses (recorded on the run)
        #[arg(long)]
        force: bool,
        /// Give the agent step --from-step names a limit of N turns, for each of its attempts in
        /// this run, instead of its `max_turns` in the .wf file and `[agents] max_turns`. Later
        /// steps keep their own limit. A resume without it has the usual limits again
        #[arg(
            long,
            value_name = "N",
            requires = "from_step",
            conflicts_with_all = ["restart", "after"]
        )]
        max_turns: Option<u32>,
        /// Wait until this time (RFC 3339 or epoch seconds, plus a little jitter), then
        /// resume the run from its failed step. This is the usage-limit waiter that
        /// `[usage] auto_resume` starts; it exits without resuming if the run was
        /// resumed, cancelled or deleted first
        #[arg(long, value_name = "TS", conflicts_with_all = ["from_step", "restart", "force"])]
        after: Option<String>,
    },
    /// Cancel a running or waiting workflow
    Cancel {
        /// Workflow run ID
        id: String,
    },
    /// Pause a workflow run at its next step: the step that runs finishes first, then the run
    /// waits, paused, and its process ends. `workflow resume` goes on from the next step
    #[command(
        after_help = "A run that waits at a gate, for a pool place or for its engine pauses at once. A gate it waits at can still be answered, and the answer counts after the resume. The pause is of the run's whole tree: a child run pauses its root. A paused run isn't a failure and asks nobody: `workflow wait` keeps waiting through it.\n\n`conductor workflow resume <RUN_ID>` takes the pause back before it took effect, or goes on from the step the run paused before, on the conductor installed then. A queue item's paused run is resumed by the queue runner.\n\nExamples:\n  conductor workflow pause 01ABC123 --reason \"upgrading conductor\"\n  conductor workflow resume 01ABC123"
    )]
    Pause {
        /// Workflow run ID
        #[arg(value_name = "RUN_ID")]
        id: String,
        /// Why, shown with the pause
        #[arg(long)]
        reason: Option<String>,
    },
    /// Dismiss an ended workflow run so lists that leave out dismissed runs drop it (`--undo` to
    /// clear)
    #[command(
        after_help = "Only an ended run (completed, failed, stopped, needs_resume or cancelled) can be dismissed.\nThe run keeps its status and history. A dismissed run can't be resumed until the dismissal is undone with --undo.\nTo delete a run instead, use: conductor workflow purge --run <RUN_ID>"
    )]
    Dismiss {
        /// Workflow run ID
        #[arg(value_name = "RUN_ID")]
        id: String,
        /// Clear the dismissal
        #[arg(long)]
        undo: bool,
    },
    /// Approve a pending human gate
    #[command(
        after_help = "A gate pauses the workflow at a checkpoint waiting for human approval.\nFind the RUN_ID with: conductor workflow runs <repo>\nFind the step ID with: conductor workflow run-show <RUN_ID>\nFor a queued ticket, give --ticket instead of RUN_ID; the step ID is `step_id` of `waiting_gate` in: conductor queue status --json\nThe answer is refused if that gate was already answered, even when a later gate is waiting."
    )]
    GateApprove {
        /// Workflow run ID — find it with: conductor workflow runs <repo>
        #[arg(
            value_name = "RUN_ID",
            required_unless_present = "ticket",
            conflicts_with = "ticket"
        )]
        run_id: Option<String>,
        #[arg(long, value_name = "TICKET", help = GATE_TICKET_HELP)]
        ticket: Option<String>,
        /// Step ID of the gate to approve (required)
        #[arg(long, value_name = "STEP_ID")]
        step_id: Option<String>,
        #[command(flatten)]
        actor: ActorArg,
    },
    /// Reject a pending human gate (fails the workflow, unless the gate has `on_reject = continue`)
    #[command(
        after_help = "A gate pauses the workflow at a checkpoint waiting for human approval.\nA rejection fails the run, unless the gate has `on_reject = continue`: then the run goes on, and the feedback reaches its next steps (iterate-pr's review stop runs another round with it).\nFind the RUN_ID with: conductor workflow runs <repo>\nFind the step ID with: conductor workflow run-show <RUN_ID>\nFor a queued ticket, give --ticket instead of RUN_ID; the step ID is `step_id` of `waiting_gate` in: conductor queue status --json\nThe answer is refused if that gate was already answered, even when a later gate is waiting."
    )]
    GateReject {
        /// Workflow run ID — find it with: conductor workflow runs <repo>
        #[arg(
            value_name = "RUN_ID",
            required_unless_present = "ticket",
            conflicts_with = "ticket"
        )]
        run_id: Option<String>,
        #[arg(long, value_name = "TICKET", help = GATE_TICKET_HELP)]
        ticket: Option<String>,
        /// Step ID of the gate to reject (required)
        #[arg(long, value_name = "STEP_ID")]
        step_id: Option<String>,
        /// Feedback to record with the rejection
        #[arg(long)]
        feedback: Option<String>,
        #[command(flatten)]
        actor: ActorArg,
    },
    /// Provide feedback and approve a pending human gate
    #[command(
        after_help = "A gate pauses the workflow at a checkpoint waiting for human approval.\nFind the RUN_ID with: conductor workflow runs <repo>\nFind the step ID with: conductor workflow run-show <RUN_ID>\nThe answer is refused if that gate was already answered, even when a later gate is waiting."
    )]
    GateFeedback {
        /// Workflow run ID — find it with: conductor workflow runs <repo>
        #[arg(value_name = "RUN_ID")]
        run_id: String,
        /// Step ID of the gate to approve (required)
        #[arg(long, value_name = "STEP_ID")]
        step_id: Option<String>,
        /// Feedback text
        feedback: String,
        #[command(flatten)]
        actor: ActorArg,
    },
    /// Delete completed, failed, stopped and cancelled workflow runs, or only the runs named with
    /// `--run`
    Purge {
        /// Only purge runs for this repo slug
        #[arg(long)]
        repo: Option<String>,
        /// Filter by status: completed, failed, cancelled, stopped, all (default: all terminal)
        #[arg(long)]
        status: Option<String>,
        /// Delete only this ended run (completed, failed, stopped, needs_resume or cancelled) and
        /// its child runs. Repeat to name more runs. A live run is refused
        #[arg(long = "run", value_name = "RUN_ID", conflicts_with_all = ["repo", "status"])]
        run: Vec<String>,
        /// Print what would be deleted without deleting
        #[arg(long)]
        dry_run: bool,
    },
    /// List available workflow templates (built-in scaffolding)
    #[command(name = "template-list")]
    TemplateList,
    /// Show details of a workflow template
    #[command(name = "template-show")]
    TemplateShow {
        /// Template name
        name: String,
    },
    /// Scaffold a new workflow from a built-in template (agent-assisted)
    #[command(
        name = "from-template",
        after_help = "Examples:\n  conductor workflow from-template create-issue my-repo\n  conductor workflow from-template create-issue my-repo my-worktree"
    )]
    FromTemplate {
        /// Template name (see `workflow template-list`)
        template: String,
        /// Repo slug
        repo: String,
        /// Worktree slug (optional; uses repo root if omitted)
        worktree: Option<String>,
    },
    /// Upgrade a workflow to match a newer template version (agent-assisted)
    #[command(
        name = "upgrade-from-template",
        after_help = "Examples:\n  conductor workflow upgrade-from-template create-issue my-repo"
    )]
    UpgradeFromTemplate {
        /// Template name
        template: String,
        /// Repo slug
        repo: String,
        /// Worktree slug (optional)
        worktree: Option<String>,
    },
}

#[derive(Subcommand)]
pub enum RepoCommands {
    /// Register a repository
    Register {
        /// Git remote URL, or the path to an existing local checkout (its `origin` remote is used)
        remote_url: String,
        /// Short slug for the repo
        #[arg(long)]
        slug: Option<String>,
        /// Local path to an existing checkout. Without it, conductor clones the repo to
        /// <workspace_root>/<slug>/main
        #[arg(long)]
        local_path: Option<String>,
        /// Workspace directory for worktrees
        #[arg(long)]
        workspace: Option<String>,
    },
    /// List all repositories
    List,
    /// Discover repos from your GitHub account or an org (requires gh CLI).
    /// Omit <owner> to list orgs; pass an org name to list its repos.
    Discover {
        /// GitHub org login, or omit to list available orgs
        owner: Option<String>,
    },
    /// Unregister a repository, with its tickets, worktree records and runs. The folders on
    /// disk stay.
    ///
    /// Refused (exit 38) while the repo has a queue item that isn't finished, or a workflow or
    /// agent run that hasn't ended, one at a gate or paused included: let them finish or cancel
    /// them first. Finished queue items go with the repo.
    Unregister {
        /// Repo slug
        slug: String,
    },
    /// Change a registered repo's slug, paths or remote URL in place, keeping its id, tickets,
    /// worktrees, runs and queue items
    #[command(
        group = clap::ArgGroup::new("changes")
            .required(true)
            .multiple(true)
            .args(["new_slug", "remote_url", "local_path", "workspace"]),
        after_help = "Each flag works on its own. Conductor moves no folders: move the checkout and workspace\nfirst, then pass their new paths. The new --local-path must be the same repo (its top level,\nwith an origin naming the same owner/repo). Worktree paths are rewritten and\n`git worktree repair` relinks them; a worktree whose folder isn't at its new path is reported.\nWhen only --workspace is given and the main checkout sits inside the old workspace, its path\nmoves with it.\n\n--remote-url also repoints a GitHub issue source that named the old remote, and is allowed at\nany time. --slug, --local-path and --workspace are refused while a workflow run (pending,\nrunning or waiting) or a queue item (running, gated, approved, preparing, prepared or merging)\nof the repo is active. After --slug, the keys in ~/.conductor/config.toml that still name the old slug are\nlisted for you to rename; the workspace directory keeps its path unless --workspace is given.\n\nExample:\n  conductor repo update old-name \\\n    --remote-url https://github.com/acme/new-name \\\n    --slug new-name \\\n    --local-path ~/src/new-name \\\n    --workspace ~/.conductor/workspaces/new-name"
    )]
    Update {
        /// Slug of the repo to change
        slug: String,
        /// New slug; refused when another repo has it
        #[arg(long = "slug", value_name = "NEW_SLUG")]
        new_slug: Option<String>,
        /// New remote URL; refused when another registered repo has the same GitHub owner/repo
        #[arg(long)]
        remote_url: Option<String>,
        /// New path of the main checkout, already moved there; it must be the same repo
        #[arg(long)]
        local_path: Option<String>,
        /// New workspace directory for worktrees, already moved there
        #[arg(long)]
        workspace: Option<String>,
    },
    /// Set (or clear) the per-repo default model for agent runs
    SetModel {
        /// Repo slug
        slug: String,
        /// Model alias or ID (e.g. "sonnet", "claude-opus-5-5"). Omit to clear.
        model: Option<String>,
    },
    /// Manage issue sources for a repository
    Sources {
        #[command(subcommand)]
        command: SourceCommands,
    },
    /// Allow or disallow agents to create issues for a repository
    ///
    /// Off by default. It applies to both ways an agent of a run creates an issue: the command
    /// `conductor agent create-issue` and the MCP tool `conductor_create_gh_issue`. The MCP tool
    /// in a person's own session isn't affected.
    ///
    /// This isn't a security boundary: an agent can still run `gh issue create`. The setting tells
    /// a cooperating agent what the owner wants.
    AllowAgentIssues {
        /// Repo slug
        slug: String,
        /// Set to true to allow, false to disallow
        #[arg(long, default_value = "true")]
        allow: bool,
    },
}

#[derive(Subcommand)]
pub enum SourceCommands {
    /// Add an issue source
    Add {
        /// Repo slug
        slug: String,
        /// Source type (github or jira)
        #[arg(long = "type")]
        source_type: String,
        /// JSON config (auto-inferred for github from remote URL if omitted)
        #[arg(long)]
        config: Option<String>,
    },
    /// List issue sources for a repo
    List {
        /// Repo slug
        slug: String,
    },
    /// Remove an issue source
    Remove {
        /// Repo slug
        slug: String,
        /// Source type to remove (github or jira)
        #[arg(long = "type")]
        source_type: String,
    },
}

#[derive(Subcommand)]
pub enum WorktreeCommands {
    /// Create a new worktree
    #[command(
        after_help = "Examples:\n  conductor worktree create my-repo fix-42-crash --ticket 42\n  conductor worktree create my-repo smart-playlists --from main\n  conductor worktree create my-repo feat-proj-42-export --ticket PROJ-42\n  conductor worktree create my-repo pr-42-fix --from-pr 42"
    )]
    Create {
        /// Repo slug
        repo: String,
        /// Worktree name, without `/` (e.g., smart-playlists, fix-scan-crash)
        name: String,
        /// Base branch
        #[arg(long, short, conflicts_with_all = &["from_pr"])]
        from: Option<String>,
        /// Checkout an existing PR branch by PR number
        #[arg(long, conflicts_with_all = &["from"])]
        from_pr: Option<u32>,
        /// Link a ticket: issue number (42 or #42), Jira key or ticket ULID.
        /// Resolved before any git change; run `conductor tickets sync` first for a new issue
        #[arg(long)]
        ticket: Option<String>,
        /// Proceed even if the base branch has uncommitted changes
        #[arg(long)]
        force: bool,
    },
    /// List worktrees
    List {
        /// Filter by repo slug
        repo: Option<String>,
    },
    /// Delete a worktree's folder and local branch, and mark it merged or abandoned
    ///
    /// Refused, with exit 39 and nothing deleted, when the worktree is in use (a workflow or agent
    /// run in it hasn't ended, or a queue item that isn't finished has it), when it is merged or
    /// abandoned already, and when it has uncommitted files or commits that are on no remote and
    /// in no merged PR of its branch (or git couldn't say). In a terminal it lists that work and
    /// asks, and only `y` deletes it; without one it is refused unless --discard-work is given.
    /// The branch on GitHub stays.
    Delete {
        /// Repo slug
        repo: String,
        /// Worktree slug
        name: String,
        /// Delete it also when its uncommitted files and unpushed commits are lost with it,
        /// without asking
        #[arg(long)]
        discard_work: bool,
    },
    /// Permanently remove completed worktree records
    Purge {
        /// Repo slug
        repo: String,
        /// Specific worktree slug (purges all completed if omitted)
        name: Option<String>,
    },
    /// Push worktree branch to origin
    Push {
        /// Repo slug
        repo: String,
        /// Worktree slug
        name: String,
    },
    /// Create a pull request for the worktree branch
    Pr {
        /// Repo slug
        repo: String,
        /// Worktree slug
        name: String,
        /// Create as draft PR
        #[arg(long)]
        draft: bool,
    },
    /// Set (or clear) the per-worktree default model for agent runs
    SetModel {
        /// Repo slug
        repo: String,
        /// Worktree slug
        name: String,
        /// Model alias or full ID (e.g. "sonnet", "claude-opus-5-5"). Omit to clear.
        model: Option<String>,
    },
    /// Detect merged PRs and clean up their worktrees (branch + directory)
    ///
    /// A worktree is cleaned up when its own branch is the head of a merged PR. A release worktree
    /// (cut from `release/X.Y.Z`, its commit pushed to that branch) is cleaned up too: its base
    /// branch, when it isn't the repo's default branch, counts when it is the head of a PR merged
    /// after the worktree was created, whose head commit is the worktree's HEAD and was made after
    /// the worktree was created. Only the worktree's own branch is deleted, never the base branch.
    ///
    /// A worktree with a live run, uncommitted changes or commits not on the merged PR's head is
    /// kept.
    Cleanup {
        /// Repo slug (cleans all repos if omitted)
        repo: Option<String>,
    },
    /// List the worktrees that look finished but aren't removed, and remove nothing
    ///
    /// An active worktree is listed, with the first of these reasons that fits:
    ///
    /// - its PR merged, but it has uncommitted changes or commits that aren't in the PR
    ///
    /// - its PR was closed without a merge
    ///
    /// - its ticket is closed and it has no merged PR
    ///
    /// - it has no ticket and no PR, and nothing changed in it for 14 days
    ///
    /// One with a live run is in use and isn't listed. Each entry shows the size on disk, the
    /// number of uncommitted files, and the commits that are on no remote. Those commits come from
    /// the remote branches this machine knows, without a fetch: a squash-merged branch that was
    /// deleted on the remote can show its commits here.
    ///
    /// GitHub is asked once per repo. When that fails, none of the repo's worktrees are listed, and
    /// a warning says so (`errors` in the JSON).
    #[command(
        after_help = "Examples:\n  conductor worktree leftovers\n  conductor worktree leftovers my-repo --json"
    )]
    Leftovers {
        /// Repo slug (lists all repos if omitted)
        repo: Option<String>,
        /// Output as JSON, with every commit
        #[arg(long)]
        json: bool,
    },
    /// Set (or clear) the recorded base branch for a worktree
    SetBaseBranch {
        /// Repo slug
        repo: String,
        /// Worktree slug
        name: String,
        /// New base branch (omit to reset to repo default branch)
        base_branch: Option<String>,
        /// Rebase the worktree branch onto the new base (default: reject if not ancestor)
        #[arg(long)]
        rebase: bool,
    },
    /// Register an existing git worktree in conductor without recreating it
    #[command(
        after_help = "Examples:\n  conductor worktree adopt my-repo /path/to/existing/worktree\n  conductor worktree adopt my-repo /path/to/wt --base-branch release/1.0 --ticket 42"
    )]
    Adopt {
        /// Repo slug
        repo: String,
        /// Absolute (or relative) path to the existing worktree directory
        path: String,
        /// Branch name (auto-detected from on-disk state if omitted)
        #[arg(long)]
        branch: Option<String>,
        /// Base branch to record (defaults to repo default branch)
        #[arg(long)]
        base_branch: Option<String>,
        /// Link a ticket: issue number (42 or #42), Jira key or ticket ULID
        #[arg(long)]
        ticket: Option<String>,
    },
    /// Create a stack of worktrees from a ticket dependency graph
    #[command(
        after_help = "Examples:\n  conductor worktree create-stack my-repo --root-branch main --tickets 101,102,103\n  conductor worktree create-stack my-repo --root-branch release/0.6.0 --tickets PROJ-1,PROJ-2"
    )]
    CreateStack {
        /// Repo slug
        repo: String,
        /// Base branch for tickets with no in-set blockers
        #[arg(long)]
        root_branch: String,
        /// Comma-separated issue numbers, Jira keys or ticket ULIDs
        #[arg(long, value_delimiter = ',')]
        tickets: Vec<String>,
    },
}

#[derive(Subcommand)]
#[allow(clippy::large_enum_variant)]
pub enum TicketCommands {
    /// Sync tickets from configured sources, and ask the API server to sync the milestones of each GitHub repo synced
    ///
    /// The API server, when one runs, fetches the milestones within seconds; otherwise the next
    /// one to start does.
    Sync {
        /// Repo slug (syncs all if omitted)
        repo: Option<String>,
    },
    /// List cached tickets
    List {
        /// Filter by repo slug
        repo: Option<String>,
    },
    /// Get a single ticket by ID (ULID or issue number)
    ///
    /// Issue numbers repeat across repos. Without a repo, the current directory's repo
    /// wins, then a single match in any repo; a number that still matches several tickets
    /// is an error listing them.
    Get {
        /// Ticket ID: an internal ULID, an issue number or other source ID, or `<repo>#<id>`
        id: String,
        /// Look only in this repo (same as `<repo>#<id>`)
        #[arg(long)]
        repo: Option<String>,
        /// Output as JSON
        #[arg(long)]
        json: bool,
        /// Output format: "text" (default) or "json"
        #[arg(long, default_value = "text")]
        format: String,
    },
    /// Link a ticket to a worktree
    Link {
        /// Ticket source ID (e.g., GitHub issue number)
        ticket: String,
        /// Repo slug
        repo: String,
        /// Worktree slug
        worktree: String,
    },
    /// Show aggregate agent cost/turns/time per ticket
    Stats {
        /// Filter by repo slug
        repo: Option<String>,
    },
    /// Delete a ticket by its source key
    Delete {
        /// Repo slug
        repo: String,
        /// Source type (e.g. "github", "jira", "linear")
        #[arg(long)]
        source_type: String,
        /// Source ID (e.g. issue number or key)
        #[arg(long)]
        source_id: String,
    },
    /// Create or update a ticket from an external source
    Upsert {
        /// Repo slug
        repo: String,
        /// Source type (e.g. "github", "jira", "linear")
        #[arg(long)]
        source_type: String,
        /// Source ID (e.g. issue number or key)
        #[arg(long)]
        source_id: String,
        /// Ticket title
        #[arg(long)]
        title: String,
        /// Ticket state: open, in_progress, or closed
        #[arg(long)]
        state: String,
        /// Ticket body/description
        #[arg(long, default_value = "")]
        body: String,
        /// URL to the ticket
        #[arg(long, default_value = "")]
        url: String,
        /// Comma-separated labels
        #[arg(long)]
        labels: Option<String>,
        /// Assignee
        #[arg(long)]
        assignee: Option<String>,
        /// Priority
        #[arg(long)]
        priority: Option<String>,
        /// Workflow name override (bypasses routing heuristics)
        #[arg(long)]
        workflow: Option<String>,
        /// Agent map JSON (pre-resolved agent assignments)
        #[arg(long)]
        agent_map: Option<String>,
        /// Source ID of the parent ticket within the same source_type (replaces any existing parent)
        #[arg(long)]
        parent: Option<String>,
    },
    /// Update a ticket's state, workflow, or agent_map
    Update {
        /// Ticket ID (ULID from `conductor tickets list`)
        id: String,
        /// Set state: open, in_progress, or closed
        #[arg(long)]
        state: Option<String>,
        /// Set workflow name (empty string clears)
        #[arg(long)]
        workflow: Option<String>,
        /// Set agent map JSON (empty string clears)
        #[arg(long)]
        agent_map: Option<String>,
    },
}

#[derive(Subcommand)]
pub enum PipelineCommands {
    /// Compare a repo's .conductor/ (workflows, scripts, agents, prompts, schemas, tests)
    /// with conductor-ai's pipeline base, listing unchanged copies, overrides, missing
    /// and repo-only files.
    ///
    /// The reference is the git ref given with --base, else the base pinned in the repo's
    /// .conductor/pipeline.toml (fetched on first use), else the installed version's tag.
    ///
    /// Exit status: 0 with no drift, 2 when there are overrides or missing files,
    /// 1 on an error. Without --repo it compares the git repo of the current directory
    /// and needs no database.
    Drift {
        /// Registered repo slug (default: the git repo of the current directory)
        #[arg(long)]
        repo: Option<String>,
        /// conductor-ai git ref to compare with (default: the repo's pinned base, else the
        /// installed version's tag, vX.Y.Z)
        #[arg(long)]
        base: Option<String>,
        /// Released base version X.Y.Z to compare the base's own copies with: overrides
        /// whose base copy changed since then are marked and listed first, with the base's
        /// diff (fetched like a pin)
        #[arg(long)]
        since: Option<String>,
        /// Print JSON instead of text
        #[arg(long)]
        json: bool,
    },
    /// Download a released pipeline base into ~/.conductor/pipeline-base/<version>/,
    /// verifying its SHA-256. A version already cached is used without the network.
    ///
    /// The version defaults to the base pinned in .conductor/pipeline.toml of --repo or of
    /// the git repo of the current directory. Needs no database unless --repo is given.
    Fetch {
        /// Base version, X.Y.Z (default: the repo's pin)
        version: Option<String>,
        /// Registered repo slug whose pin to use (default: the git repo of the current directory)
        #[arg(long)]
        repo: Option<String>,
        /// Download again even when the version is cached
        #[arg(long)]
        force: bool,
        /// Print JSON instead of text
        #[arg(long)]
        json: bool,
    },
    /// Move a registered repo to a newer pipeline base and open the PR.
    ///
    /// In a conductor worktree (chore-pipeline-base-X-Y-Z, from --from or the repo's default
    /// branch) it rewrites the pin in .conductor/pipeline.toml, fetches the base and deletes
    /// every repo file identical to it, and every unchanged copy of the old base (listed
    /// separately; --keep-stale keeps those as overrides marked stale). A deleted path
    /// named under .github/ is reported as a warning. Overrides that remain are listed with
    /// their line counts and never deleted; those whose base copy changed between the old
    /// pin and the new one are marked "base changed since your pin" and listed first, with
    /// the base's diff. It then
    /// runs `workflow validate --all` and the dry-run smokes of ticket-to-pr, iterate-pr,
    /// review-pr, quick-fix-pr and verify-and-merge. Any failure stops before the commit,
    /// push and PR, leaving the changes in the worktree. Otherwise it commits .conductor/,
    /// pushes and opens a PR listing the deleted files, the overrides kept, the checks
    /// and `## Smokes`, and the release notes of every version skipped.
    ///
    /// Without --ticket, the smokes of ticket-to-pr and quick-fix-pr use the repo's most
    /// recent known ticket (open first), without linking or closing it; a repo with no
    /// known tickets skips them. A smoke whose required input has no value is skipped, not
    /// failed. --dry-run only prints what would be deleted and kept, without a worktree or
    /// any check.
    ///
    /// Exit status: 0 when the PR was opened (or --dry-run), 1 on an error or a failed check.
    Bump {
        /// Base version to move to, X.Y.Z (must be newer than the repo's pin)
        version: String,
        /// Registered repo slug (default: the registered repo of the current directory)
        #[arg(long)]
        repo: Option<String>,
        /// Conductor ticket ID: links the worktree, so the smokes find their ticket, and
        /// adds its number to the PR title and a Closes line (GitHub issues of the repo).
        /// Without it the smokes use the repo's most recent known ticket
        #[arg(long)]
        ticket: Option<String>,
        /// Branch the worktree starts from and the PR targets (default: the repo's default)
        #[arg(long)]
        from: Option<String>,
        /// Print what would be deleted and kept; no worktree, checks or PR
        #[arg(long)]
        dry_run: bool,
        /// Keep repo files identical to the old base (but not the new one) as overrides
        /// instead of deleting them
        #[arg(long)]
        keep_stale: bool,
        /// Print JSON instead of text
        #[arg(long)]
        json: bool,
    },
    /// Validate and smoke every registered repo that pins a pipeline base against an
    /// unreleased base, before releasing it (#3594).
    ///
    /// --base-dir is an unpacked scripts/release/package-base.sh output
    /// (scripts/release/smoke-downstream.sh builds one from a branch and calls this). For
    /// each registered repo whose default branch pins a base (conductor-ai itself excluded),
    /// it creates a throwaway conductor worktree (chore-base-smoke-<commit>) from the default
    /// branch and runs `workflow validate --all` and the dry-run smokes of ticket-to-pr,
    /// iterate-pr, review-pr, quick-fix-pr and verify-and-merge there with
    /// CONDUCTOR_PIPELINE_BASE_DIR set, so the base layer is the unreleased one whatever
    /// version the repo pins. The worktree is deleted afterwards and never pushed.
    ///
    /// Without --ticket, the ticket smokes use each repo's most recent known ticket; a repo
    /// with none skips them. A repo without a pin is skipped.
    ///
    /// Exit status: 0 when every check passed or was skipped, 1 when any failed.
    Smoke {
        /// Unpacked pipeline base to test (holds .conductor/pipeline-base.toml)
        #[arg(long, value_name = "DIR")]
        base_dir: std::path::PathBuf,
        /// Registered repo slug to smoke (repeatable; default: every repo that pins a base)
        #[arg(long = "repo", value_name = "SLUG")]
        repos: Vec<String>,
        /// Conductor ticket ID for the ticket smokes (needs exactly one --repo)
        #[arg(long)]
        ticket: Option<String>,
        /// Keep each throwaway worktree instead of deleting it
        #[arg(long)]
        keep_worktrees: bool,
        /// Print JSON instead of text
        #[arg(long)]
        json: bool,
    },
    /// Parse and validate a repo's .conductor/verify.toml, the settings of the pipeline's
    /// verify, lint, smoke and detect scripts, and print them (#3705).
    ///
    /// `--format sh` prints the `VC_*` shell assignments that `vc_load` in
    /// lib-verify-config.sh evals; `--format json` prints the same settings as JSON. A
    /// missing file prints the defaults. Reads no database and no conductor config.
    ///
    /// Exit status: 0, or 1 on a config error, printed on stderr as `<file>:<line>: <message>`
    /// (`<file>: <message>` for a rule about the whole file).
    VerifyConfig {
        /// Directory whose .conductor/verify.toml to read (default: the current directory)
        #[arg(long, value_name = "DIR")]
        repo: Option<std::path::PathBuf>,
        /// The config file to read instead, named as given in the output and errors
        #[arg(long, value_name = "PATH", conflicts_with = "repo")]
        file: Option<std::path::PathBuf>,
        /// Output format
        #[arg(long, value_enum, default_value_t = VerifyConfigFormat::Sh)]
        format: VerifyConfigFormat,
    },
    /// Decide which checks the pipeline's verify.sh runs for the current change and print
    /// the plan as JSON (#3706).
    ///
    /// The changed files are the diff against the merge base with the base branch plus the
    /// untracked files (or `--paths`). The plan names the crates to test and lint, whether
    /// `cargo build`, `workflow validate`, the dry-run smokes (with the workflows and their
    /// callers), the pipeline script tests and the `[commands]` run, or the message when
    /// nothing needs checking. A failed diff is not an error: the plan has
    /// `"unknown_diff": true` and checks everything. Warnings go to stderr. Reads no
    /// database and no conductor config.
    ///
    /// Exit status: 0, or 1 on a verify.toml error or when the crates can't be resolved,
    /// printed on stderr.
    VerifyPlan {
        /// The repo or worktree root (default: the current directory)
        #[arg(long, value_name = "DIR")]
        repo: Option<std::path::PathBuf>,
        /// The verify.toml to read instead of <repo>/.conductor/verify.toml, named as given
        #[arg(long, value_name = "PATH")]
        file: Option<std::path::PathBuf>,
        /// The base branch (default: $FEATURE_BASE_BRANCH, else main)
        #[arg(long, value_name = "REF")]
        base: Option<String>,
        /// Read the changed paths, one per line, from FILE (`-`: stdin) instead of git
        #[arg(long, value_name = "FILE")]
        paths: Option<std::path::PathBuf>,
        /// Print only the smoke targets ({smokes, smoke_skips}); resolves no crates
        #[arg(long)]
        smokes_only: bool,
        /// Output format
        #[arg(long, value_enum, default_value_t = VerifyPlanFormat::Json)]
        format: VerifyPlanFormat,
    },
    /// Run the checks that gate a PR, in stages, and print the result as a FLOW_OUTPUT block
    /// (#4114).
    ///
    /// The pipeline's verify.sh calls it. The checks are the ones `pipeline verify-plan` picks for the change, grouped into four
    /// stages: lint (cargo fmt and clippy, or the `lint` commands), build (cargo build, the
    /// test targets' compile, pending insta snapshots and workflow validate, or the `build`
    /// command), test (nextest per crate, the flaky-test rerun, `[[test_when]]` suites, the
    /// workflow smokes and the pipeline script tests, or the `test` commands) and device (the
    /// `device` commands and `[[test_when]]` entries with `stage = "device"`).
    ///
    /// `--stage` runs one stage. Without it every stage runs in verify.toml's `[stages] order`
    /// and the run stops at the first that fails. Each stage's result is kept in the worktree's
    /// git directory for the commit, and `--summary` merges the kept results (or the
    /// `verify-<stage>` steps' results in $PRIOR_CONTEXTS, or the file $PRIOR_CONTEXTS_FILE names)
    /// into one, as a run without `--stage` gives it. Commands run with the engine's CONDUCTOR_* and FLOW_* variables removed (except
    /// those that `queue pool run` finds its run's places with), stdin closed, in their own
    /// process group, with `[stages] timeout` or their own time limit.
    /// SIGTERM, SIGINT and SIGHUP end the running command's process group and exit 143.
    ///
    /// Reads verify.toml and git; never opens the conductor database except read-only, for the
    /// schema tripwire around each stage.
    ///
    /// `--defer` (with `--stage device`) leaves the device stage for the end of a review: when a
    /// file it covers changed since it last passed, nothing runs and the stage is reported as
    /// `deferred`, a pass, with the `device_pending` marker. iterate-pr and quick-fix-pr defer it
    /// after review fixes; it runs once when the review approves (#4117).
    ///
    /// `--early` (with `--stage device`) runs the early device check: a matched `[[test_when]]`
    /// entry with `run_early` runs that in place of `run`, as `test_when (early): <command>`.
    /// The stage is then not a pass of the stage: it keeps no record, and when it passes it is
    /// reported as `deferred` with the `device_pending` marker, so the full `run` still runs at
    /// approval. ticket-to-pr's first verify asks for it (#4470).
    ///
    /// `--passed-suites` names the `[[test_when]]` suites an earlier step of the same workflow
    /// run passed: merge-prepared's merged-base-suites passes its `suites_passed_record`
    /// (#4410). A matched suite named there is reported as passed, "passed in <step> on
    /// <commit>", without running again, but only when the record's head is the commit under
    /// test, the tree is clean and its run is $CONDUCTOR_WORKFLOW_RUN_ID. Otherwise every suite
    /// runs, with a warning. Nothing else is skipped.
    ///
    /// `--device-on-base` (without `--stage`, or with `--stage device`) leaves the device stage
    /// to the base branch when the queue runs it there: when `pipeline device-on-base` would
    /// say so for `--base`, nothing runs and the stage is reported as `on_base`, a pass, with the
    /// commit the device suites last passed on for the PR. It keeps no record. Otherwise the
    /// stage runs, with a warning saying why. merge-prepared's verify asks for it (#4492).
    ///
    /// `--before-pr` (without `--stage`, or with `--stage test`) marks ticket-to-pr's first
    /// verify and its fix rounds (#4773). With `script_tests_before_pr = "near"` in verify.toml
    /// the pipeline script tests run only the files nearest to the change, as the check
    /// `pipeline script tests (near)` with the summary `N near files passed; M left to CI`, and
    /// the test stage keeps no memo, so a later verify runs them all. Without the setting it
    /// changes nothing.
    ///
    /// Exit status: 0 with a result, whether or not the checks passed; 1 when `--summary` reads
    /// a stage result that doesn't fit pipeline/verify-result.schema.json; 2 for `--defer`
    /// or `--early` without `--stage device`, `--early` with `--defer`, `--device-on-base`
    /// with another stage, `--defer`, `--early` or `--summary`, or `--before-pr` with another
    /// stage, `--defer`, `--device-on-base` or `--summary`; 143 when cancelled.
    Verify {
        /// Run only this stage's checks
        #[arg(long, value_enum)]
        stage: Option<VerifyStageArg>,
        /// Merge the stages' kept results for HEAD instead of running anything
        #[arg(long, conflicts_with = "stage")]
        summary: bool,
        /// With `--stage device` only: when a file the stage covers changed since it last
        /// passed, don't run it; report it as `deferred` (a pass) with the commit it last
        /// passed on and the `device_pending` marker, and keep no record (#4117)
        #[arg(long)]
        defer: bool,
        /// With `--stage device` only, not with `--defer`: a matched `[[test_when]]` entry with
        /// `run_early` runs that in place of `run`; the stage then keeps no record and, when it
        /// passes, is reported as `deferred` with the `device_pending` marker (#4470)
        #[arg(long)]
        early: bool,
        /// Not with `--defer`, `--early`, `--summary` or a stage other than device: when the
        /// queue runs the device suites on the base branch (`[queue.branch_suites]`) and they
        /// passed on the PR's own changes, report the device stage as `on_base` without running
        /// it, and keep no record (#4492)
        #[arg(long)]
        device_on_base: bool,
        /// Not with `--summary`, `--defer`, `--device-on-base` or a stage other than test:
        /// ticket-to-pr's first verify. With `script_tests_before_pr = "near"` in verify.toml,
        /// run only the pipeline script tests near the change and leave the rest to CI, and
        /// keep no memo of the test stage (#4773)
        #[arg(long)]
        before_pr: bool,
        /// The `[[test_when]]` suites an earlier step of this run passed, as JSON `{"run",
        /// "step", "head", "suites"}` (merged-suites.sh's suites_passed_record): each matched one
        /// is reported as passed without running, when `head` is HEAD, the tree is clean and
        /// `run` is $CONDUCTOR_WORKFLOW_RUN_ID (#4410)
        #[arg(long, value_name = "JSON")]
        passed_suites: Option<String>,
        /// The base branch (default: $FEATURE_BASE_BRANCH, else main)
        #[arg(long, value_name = "REF")]
        base: Option<String>,
        /// The repo or worktree root (default: the current directory)
        #[arg(long, value_name = "DIR")]
        repo: Option<std::path::PathBuf>,
        /// The verify.toml to read (default: $VERIFY_CONFIG, else <repo>/.conductor/verify.toml)
        #[arg(long, value_name = "PATH")]
        config: Option<std::path::PathBuf>,
    },
    /// Say whether the merge of the PR checked out here may leave its device suites to the base
    /// branch, and print the answer as one JSON object (#4492).
    ///
    /// The pipeline's device-on-base.sh calls it in prepare-merge and merge-prepared. It says
    /// yes only when all of these hold: `[queue.branch_suites]` in the registered checkout's
    /// .conductor/pipeline.toml (never the PR's own tree) matches `--base`; a full device run
    /// passed on the PR's own changes (verify's kept device pass; an early check doesn't count);
    /// no file in `--proof-files` is covered by the device stage; the tree is clean; and every
    /// commit since that pass on HEAD's first-parent line is a clean merge of origin/<base>
    /// (`git merge-tree --write-tree`, git 2.38) or touches no path the device stage covers.
    /// Any doubt says no.
    ///
    /// The object has `on_base`, `reason`, `passed_on` (the commit the device suites last passed
    /// on), `merges_between_runs`, `runs_only_at_release`, `base_pattern` and `note`, the text
    /// the merge's steps show when `on_base` is true. Reads verify.toml, the pipeline.toml and git; no database.
    ///
    /// Exit status: 0 with an answer, yes or no; 1 when `--proof-files` can't be read.
    DeviceOnBase {
        /// The PR's base branch
        #[arg(long, value_name = "REF")]
        base: String,
        /// A file with the files of the tests the PR lists as proof of its criteria, one a line
        #[arg(long, value_name = "FILE")]
        proof_files: Option<std::path::PathBuf>,
        /// The repo or worktree root (default: the current directory)
        #[arg(long, value_name = "DIR")]
        repo: Option<std::path::PathBuf>,
        /// The verify.toml to read (default: $VERIFY_CONFIG, else <repo>/.conductor/verify.toml)
        #[arg(long, value_name = "PATH")]
        config: Option<std::path::PathBuf>,
    },
    /// Run the checks of verify.toml that haven't run on this commit yet, before the acceptance
    /// verification, and print the result as one JSON object (#4364).
    ///
    /// The pipeline's acceptance-checks.sh calls it. The checks, their names, readers and time
    /// limits are the ones of `pipeline verify`, planned for the change's own diff plus the files
    /// changed since `--since`. A check is not run when `--evidence` says that verify passed it,
    /// or CI ran it, on exactly HEAD; a crate's tests are compared one by one with the tests CI
    /// passed, and only the others run. Files that are unchanged since a pass on another commit
    /// don't count.
    ///
    /// Nor is a check run that an earlier step ran and passed on exactly HEAD in this worktree,
    /// with the same scope, conductor version, verify.toml and pipeline scripts (#4706). In a
    /// workflow step ($CONDUCTOR_STEP and $CONDUCTOR_WORKFLOW_RUN_ID), a check that ran and passed
    /// is kept for that in `<git dir>/conductor-verify/<sha>/checks.json`. Both need a tree without
    /// changed or untracked files.
    ///
    /// `--part checks` runs every stage but device, in verify.toml's `[stages] order`, and names
    /// the checks the device part would run in `device_left`; `--part device` runs the device
    /// stage. The run stops at the first stage that fails; the checks after it are `not_run`.
    /// `--list` runs nothing and names the checks that would run in `left`.
    ///
    /// Each entry of `checks` has its name, stage, status, summary, the commit it is for, where
    /// the result comes from (`ran`, `verify`, `earlier_step` with its `step` and `run_id`, or
    /// `ci`), why it ran or was skipped and, for a failure, the failing tests and the start of the
    /// output.
    ///
    /// With `--proof-tests`, `proof_tests` has each test of that list with its state on HEAD and
    /// why: `missing`, `failed`, `passed`, `not_run` (it exists, but no check of this part ran
    /// it) or `unclear` (nothing says whether a check that ran included it) (#4365).
    ///
    /// Exit status: 0 with a result, whether or not the checks passed; 1 when verify.toml or the
    /// repo can't be read; 143 when cancelled.
    AcceptanceChecks {
        /// Which stages to run
        #[arg(long, value_enum)]
        part: AcceptancePartArg,
        /// The base branch (default: $FEATURE_BASE_BRANCH, else main)
        #[arg(long, value_name = "REF")]
        base: Option<String>,
        /// The head before a base merge: the files changed from it to HEAD count as changed too
        #[arg(long, value_name = "SHA")]
        since: Option<String>,
        /// The JSON file saying what already ran on HEAD (default: none, every check runs)
        #[arg(long, value_name = "FILE")]
        evidence: Option<std::path::PathBuf>,
        /// The JSON file with the tests the PR lists as proof, as [{"file": …, "name": …}]
        #[arg(long, value_name = "FILE")]
        proof_tests: Option<std::path::PathBuf>,
        /// Run nothing; print which checks would run
        #[arg(long)]
        list: bool,
        /// The repo or worktree root (default: the current directory)
        #[arg(long, value_name = "DIR")]
        repo: Option<std::path::PathBuf>,
        /// The verify.toml to read (default: $VERIFY_CONFIG, else <repo>/.conductor/verify.toml)
        #[arg(long, value_name = "PATH")]
        config: Option<std::path::PathBuf>,
    },
    /// Run the quick check of a review fix, for a repo with `checks_after_review = "quick"` in
    /// verify.toml, and print the result as one JSON object (#4367).
    ///
    /// The pipeline's quick-check.sh calls it. It runs the checks of `pipeline verify` that find
    /// most mistakes of a small fix: the test targets compile, `cargo fmt`, clippy for the
    /// change's crates, the tests near the files changed since `--since`, and the rerun of the
    /// tests changed since then for flakiness. CI runs the full tests.
    ///
    /// A changed file names its tests by its place: `src/a/b.rs` the tests under `a::b::`,
    /// `tests/x.rs` its own, a path under a `[path_tests]` key that key's filters. A document
    /// names none. For any other file, a changed Cargo.toml, Cargo.lock, build script or
    /// migration, or in a repo with `[commands]`, nothing runs and `mode` is `full`, with the
    /// `reason`: run `pipeline verify`.
    ///
    /// The result has `mode` (`quick` or `full`), `reason`, `head`, `passed`, `checks`, `failures`
    /// and `context`. It is no verify result: nothing is kept, and no later check is skipped
    /// because of it.
    ///
    /// Exit status: 0 with a result, whether or not the checks passed; 1 when verify.toml or the
    /// repo can't be read, or the repo's CI can't stand in for the full tests; 143 when cancelled.
    QuickCheck {
        /// The last reviewed commit: the files changed since it are the fix
        #[arg(long, value_name = "SHA")]
        since: String,
        /// The base branch (default: $FEATURE_BASE_BRANCH, else main)
        #[arg(long, value_name = "REF")]
        base: Option<String>,
        /// The repo or worktree root (default: the current directory)
        #[arg(long, value_name = "DIR")]
        repo: Option<std::path::PathBuf>,
        /// The verify.toml to read (default: $VERIFY_CONFIG, else <repo>/.conductor/verify.toml)
        #[arg(long, value_name = "PATH")]
        config: Option<std::path::PathBuf>,
    },
    /// Check a verify result against pipeline/verify-result.schema.json, for a repo's override
    /// of the verify script (#4114).
    ///
    /// Reads the result on stdin, as a FLOW_OUTPUT block or as JSON. `check` exits 1 with a
    /// message naming the script the step runs (`verify`, found as a workflow's `run` finds
    /// it), its layer (repo or base) and the first field that doesn't fit. With `--stage`, a
    /// result whose `stage` is missing or another stage's is an error that says how to fix
    /// it. `record` also keeps the result as that stage's for HEAD, as `pipeline verify
    /// --stage` does, and prints the input back unchanged, so a wrapping override can end
    /// with `| conductor pipeline verify-result record --stage "$VERIFY_STAGE"`.
    ///
    /// Exit status: 0 when the result fits, 1 when it doesn't (or can't be read), 2 on a usage
    /// error.
    VerifyResult {
        /// check: validate only; record: validate, keep it for HEAD and print it back
        #[arg(value_enum)]
        action: VerifyResultAction,
        /// The stage the result must be for (required by record)
        #[arg(long, value_enum)]
        stage: Option<VerifyStageArg>,
        /// The step name messages use (default: verify-<stage>, else verify)
        #[arg(long, value_name = "NAME")]
        step: Option<String>,
        /// The repo or worktree root (default: the current directory)
        #[arg(long, value_name = "DIR")]
        repo: Option<std::path::PathBuf>,
    },
    /// Match changed paths against globs, or against the repo's declared reviewers, and print
    /// the result as one line of JSON (#3899).
    ///
    /// Reads the changed paths, one per line, from `--paths`. With `--glob` it prints
    /// `{"matched", "files"}`: whether any path matched any glob, and which. With
    /// `--reviewers` it prints `{"reviewers": [{"agent", "marker", "matched", "files"}]}`, one
    /// entry per `[[review.reviewers]]` in .conductor/pipeline.toml, which
    /// detect-declared-reviewers.sh turns into markers.
    ///
    /// The globs follow the `[[test_when]]` rule: `*` matches within one folder, `**` as a
    /// whole segment crosses folders, `?` is one character other than `/`, a trailing `/` means
    /// `/**`, and the rest is literal and case-sensitive. Reads no database and no conductor
    /// config.
    ///
    /// Exit status: 0 whether or not anything matched, or 1 on an invalid pipeline.toml, an
    /// unreadable paths file or a blank or absolute glob, printed on stderr.
    #[command(group = clap::ArgGroup::new("against")
        .args(["glob", "reviewers"])
        .required(true))]
    Changed {
        /// Read the changed paths, one per line, from FILE (`-`: stdin)
        #[arg(long, value_name = "FILE")]
        paths: std::path::PathBuf,
        /// A glob on the repo-relative path (repeatable)
        #[arg(long, value_name = "GLOB")]
        glob: Vec<String>,
        /// Match each `[[review.reviewers]]` entry instead of globs
        #[arg(long)]
        reviewers: bool,
        /// The directory whose .conductor/pipeline.toml `--reviewers` reads (default: the
        /// current directory)
        #[arg(long, value_name = "DIR")]
        repo: Option<std::path::PathBuf>,
        /// Output format
        #[arg(long, value_enum, default_value_t = ChangedFormat::Json)]
        format: ChangedFormat,
    },
    /// Aggregate the review swarm's outputs and print the review-aggregator result as one
    /// line of JSON (#3707), as aggregate-reviews.sh's FLOW_OUTPUT.
    ///
    /// Reads the engine's prior_contexts from `--input` (`-`: stdin), else from the
    /// PRIOR_CONTEXTS environment variable (or the file $PRIOR_CONTEXTS_FILE names, when it is
    /// set). The rules are conductor-core's
    /// `pipeline::review_state`. Reads no database and no conductor config. Reads files at git
    /// HEAD in the current directory, to check the line review-reply-check quotes for a finding
    /// it says is still open (#3866).
    ///
    /// Exit status: 0, or 1 with the fail-closed aggregate (never an approval) when the prior
    /// contexts aren't a JSON array or hold no reviewer output; the reason goes to stderr.
    ReviewState {
        /// Read the prior_contexts JSON from FILE (`-`: stdin) instead of $PRIOR_CONTEXTS (or
        /// $PRIOR_CONTEXTS_FILE)
        #[arg(long, value_name = "FILE")]
        input: Option<std::path::PathBuf>,
        /// Whether warning findings block (`[review] warnings_block`, which the script reads)
        #[arg(long, value_name = "BOOL", default_value_t = true, action = clap::ArgAction::Set)]
        warnings_block: bool,
        /// Output format
        #[arg(long, value_enum, default_value_t = ReviewStateFormat::Json)]
        format: ReviewStateFormat,
    },
    /// Read the conductor reviews of a PR from what `gh` returned, and print them as one line of
    /// JSON (#4125).
    ///
    /// Stdin is the PR's reviews as the REST API returns them (`--delivery review`), or its issue
    /// comments as GraphQL nodes with `databaseId`, `isMinimized`, `createdAt`, `url`, `body`,
    /// `authorAssociation` and `author { login __typename }` (`--delivery comment`): JSON arrays,
    /// objects or both. Empty input is a PR without reviews. Calls no GitHub, and reads no
    /// database and no conductor config.
    ///
    /// Prints `newest_id`, `standing_id` (the newest that isn't dismissed), `ignored_untrusted`
    /// (posts with the review marker by an author who isn't trusted) and `reviews`, newest first:
    /// `id`, `url`, `commit`, `state` (approved, changes_requested, commented, or dismissed, also
    /// for a folded comment), `author`, `posted_at` and `data`. `data.kind` is readable (with the
    /// verdict, scope and findings), missing, or unreadable (with a `message`).
    ///
    /// A trusted author is an OWNER, MEMBER or COLLABORATOR, or a bot `--trusted-bots` names.
    ///
    /// Exit status: 0 for any answer, 1 when the input can't be read (the reason on stderr), 2
    /// for a wrong call.
    PostedReviews {
        /// What stdin holds: the repo's `[review] delivery`
        #[arg(long, value_enum)]
        delivery: ReviewDeliveryArg,
        /// The logins of the bots whose reviews count, with their `[bot]` suffix, separated by
        /// commas
        #[arg(
            long,
            value_name = "LOGINS",
            default_value = "",
            hide_default_value = true
        )]
        trusted_bots: String,
    },
    /// Build what `submit-review` posts on a PR, and print it as one line of JSON (#4729).
    ///
    /// Stdin is one JSON object: `aggregate` (review-aggregator's output), `delivery` (review or
    /// comment), `own_pr`, `base`, `reviewed_commit`, `pr_head`, `scope` (`kind`: full, or
    /// incremental with `since` and `paths`), `previous_round` (fetch-previous-round's output),
    /// `detected` (`code`, `security`, `workflow`: null when the detector failed; `context`),
    /// `sections` (`skipped_reviewers`, `coverage`, `since_last_review`), `pipeline_notice`
    /// (`text`, `withhold_approval`), `repo_sections`, `file_issues` and `filed` (`key`, `number`
    /// and `url` of each issue filed so far). A value that isn't known is null, not left out.
    ///
    /// Prints `body`, `event` (approve, request_changes or comment), `overall_approved`,
    /// `comment_reasons` (pipeline_changed, stale, incomplete, needs_sign_off, own_pr, delivery),
    /// `issues` to file (`key`, `title`, `body`, `labels`), `dropped` findings (with `why`:
    /// outside_diff or already_blocking), `has_data`, the filtered `aggregate`, `incomplete` and
    /// `stale`. Call it again with `filed` to get the body that links the issues. Messages for the
    /// log go to stderr.
    ///
    /// Reads the git history of the current directory. Calls no GitHub, and reads no database and
    /// no conductor config.
    ///
    /// Exit status: 0 for any answer, 1 when the input can't be read (the reason on stderr), 2
    /// for a wrong call.
    ReviewBody,
    /// Check what `submit-review` printed against pipeline/review-result.schema.json, for a repo's
    /// override of the script (#4729).
    ///
    /// Reads the step's output from stdin: a FLOW_OUTPUT block, or its JSON. Prints nothing when
    /// it fits. Reads no database.
    ///
    /// Exit status: 0 when it fits, 1 when it doesn't (one line on stderr names the script, the
    /// field, and what it expected and got), 2 for a wrong call.
    ReviewResult,
    /// Decide what the next review of a PR covers, or that an earlier one can be reused, and
    /// print it as one line of JSON (#4125).
    ///
    /// `full`, and `incremental` with a commit in `--since`, are taken as they are. `resolution`,
    /// the review after a base conflict was resolved, covers the PR's files that changed since
    /// `--since`. `auto`, and `incremental` without a usable commit, choose from `--reviews`: the
    /// commits since the last review, or the whole PR.
    ///
    /// Prints `next` (`kind`: full; incremental, with `since` and `paths`; or reuse, with
    /// `review_id` and that review's `scope`) and `reason` (`code` and `text`). `paths` is null
    /// for no limit. The codes: requested, first_review, new_commits, history_rewritten,
    /// head_already_reviewed, forced, review_dismissed, no_review_data, tests_accepted,
    /// resolution and reviews_unreadable.
    ///
    /// Reads the git history of the current directory. Calls no GitHub, and reads no database and
    /// no conductor config.
    ///
    /// Exit status: 0 for any answer, 1 when a file or the git history can't be read (the reason
    /// on stderr), 2 for a wrong call.
    ReviewScope {
        /// The scope the review is asked for with
        #[arg(long, value_enum)]
        requested: RequestedScopeArg,
        /// The commit an incremental or resolution review starts after
        #[arg(long, value_name = "SHA")]
        since: Option<String>,
        /// The files an incremental review is limited to, as a JSON array (`[]`: no limit)
        #[arg(long, value_name = "JSON")]
        paths: Option<conductor_core::pipeline::ScopePaths>,
        /// The PR's base branch, for a resolution review
        #[arg(long, value_name = "BRANCH")]
        base: Option<String>,
        /// The PR's reviews: the output of `pipeline posted-reviews`. Without it they count as
        /// unreadable
        #[arg(long, value_name = "FILE")]
        reviews: Option<std::path::PathBuf>,
        /// Whether a person accepted the last review's findings: the output of `pipeline
        /// review-acceptance`
        #[arg(long, value_name = "FILE")]
        acceptance: Option<std::path::PathBuf>,
        /// Review the whole PR again when the last review covers HEAD
        #[arg(long)]
        force: bool,
        /// Allow the last review to be reused when it covers HEAD
        #[arg(long)]
        allow_reuse: bool,
    },
    /// Collect the facts about the PR checked out here that decide whether it can merge, and print
    /// them as one line of JSON (#4730).
    ///
    /// It decides nothing. `--input` holds what the caller read from GitHub: a JSON object with
    /// `pr`, `default_branch`, `reviews`, `checks`, `base_fetch` and `replies` (or null), each as
    /// `exit`, `stdout` and `stderr` of the command that read it; `delivery`, `trusted_bots`,
    /// `recipe_path` and `pipeline_file_pattern`; `ticket`, `run_id` and `signed_off_sha`, each of
    /// which can be null; and `request`, the step's nine true-or-false inputs.
    ///
    /// Prints `pr`, `local_head`, `verify_recipe`, `verify_recipe_path`, `review`, `acceptance`,
    /// `acceptance_gap`, `sign_off`, `gate_sign_off`, `github_approval`, `answered_by`,
    /// `earlier_acceptances`, `ended_acceptances`, `checks`, `pipeline_files`, `base`, `request`
    /// and `unreadable`, as pipeline/pr-facts.schema.json describes them. A fact that can't be
    /// read is null and `unreadable` names it, with the reason. A null fact it doesn't name means
    /// that there is none. Fetch the base branch first.
    ///
    /// Reads the git history of the current directory and, with a `run_id`, conductor's database,
    /// opened read-only. Calls no GitHub and changes nothing.
    ///
    /// Exit status: 0 for any answer, 1 when the input can't be read (the reason on stderr), 2
    /// for a wrong call.
    PrFacts {
        /// What the caller read from GitHub, as JSON
        #[arg(long, value_name = "FILE")]
        input: std::path::PathBuf,
    },
    /// Hold the decision of the merge check's rules against the floor that no repo can change, and
    /// print the decision that counts as one line of JSON (#4126).
    ///
    /// `ready` becomes `refuse` when the PR is closed or a draft, the local head isn't the PR's, no
    /// trusted review and no person's recorded answer covers the head, a required check failed, the
    /// PR changes the review pipeline and no person approved that or will be asked at the merge
    /// gate, or a fact these need couldn't be read. Any other decision passes unchanged. Rules that
    /// failed, printed nothing or printed anything but a decision, as
    /// pipeline/pr-ready-decision.schema.json describes it, refuse too.
    ///
    /// Prints `decision` and `floor`, the points that changed it, each with a `code` and a
    /// `message`; `floor` is empty when nothing was changed. Reads the two files and no database,
    /// calls no GitHub and changes nothing.
    ///
    /// Exit status: 0 for any answer, a refusal too, 1 when a file can't be read (the reason on
    /// stderr), 2 for a wrong call.
    PrReadyCheck {
        /// The facts: the output of `pipeline pr-facts`
        #[arg(long, value_name = "FILE")]
        facts: std::path::PathBuf,
        /// What the rules printed
        #[arg(long, value_name = "FILE")]
        decision: std::path::PathBuf,
        /// The rules file that ran, which messages name with its layer: base when it is in
        /// $CONDUCTOR_PIPELINE_BASE/scripts, else repo
        #[arg(long, value_name = "PATH")]
        rules: std::path::PathBuf,
        /// The exit status of the rules
        #[arg(long, value_name = "N")]
        rules_exit: i32,
    },
    /// Print the caller values a non-review hook receives as one line of JSON (#3707), as
    /// hook-context.sh's FLOW_OUTPUT.
    ///
    /// Reads the engine's prior_contexts from `--input` (`-`: stdin), else from the
    /// PRIOR_CONTEXTS environment variable (or the file $PRIOR_CONTEXTS_FILE names, when it is
    /// set); anything but a JSON array counts as `[]`. The PR
    /// number, URL and head SHA are passed in (the script resolves them with gh and git). Reads
    /// no database and no conductor config.
    ///
    /// Exit status: 0. When a value can't be read, every hook_* value is empty and the reason
    /// goes to stderr.
    HookContext {
        /// Read the prior_contexts JSON from FILE (`-`: stdin) instead of $PRIOR_CONTEXTS (or
        /// $PRIOR_CONTEXTS_FILE)
        #[arg(long, value_name = "FILE")]
        input: Option<std::path::PathBuf>,
        /// The PR number ("" when unknown)
        #[arg(long, value_name = "N", default_value = "")]
        pr_number: String,
        /// The PR URL ("" when unknown)
        #[arg(long, value_name = "URL", default_value = "")]
        pr_url: String,
        /// The head commit SHA ("" when unknown)
        #[arg(long, value_name = "SHA", default_value = "")]
        head_sha: String,
        /// Output format
        #[arg(long, value_enum, default_value_t = HookContextFormat::Json)]
        format: HookContextFormat,
    },
    /// Print the squash commit message for a PR (#3708), for verify-and-merge's
    /// squash-merge.sh.
    ///
    /// Reads the PR as `gh pr view --json title,body,commits` prints it. The subject is
    /// `<title> (#N)`; the body is the PR's Summary (or first paragraph) without HTML comments
    /// or sentences naming a local path, a `Closes #N` line per linked issue, and the commits'
    /// Co-Authored-By and Claude-Session trailers, deduplicated. The rules are conductor-core's
    /// `pipeline::commit_message`. Reads no database and no conductor config.
    ///
    /// Exit status: 0, or 1 when the PR JSON can't be read or the PR number isn't a number,
    /// printed on stderr.
    CommitMessage {
        /// The PR JSON file (`-`: stdin)
        #[arg(long, value_name = "FILE")]
        pr_json: std::path::PathBuf,
        /// The PR number (default: $PR_NUMBER)
        #[arg(long, value_name = "N")]
        pr_number: Option<String>,
        /// The linked issue numbers, separated by spaces (default: $LINKED_ISSUES; a `{{...}}`
        /// placeholder counts as none)
        #[arg(long, value_name = "NUMBERS")]
        issues: Option<String>,
        /// Output format
        #[arg(long, value_enum, default_value_t = CommitMessageFormat::Json)]
        format: CommitMessageFormat,
    },
    /// Print the PR description built from the engine's prior_contexts (#3708), for
    /// pr-body.sh, or splice a `## Smokes` or `## Verification` section into an existing PR
    /// body.
    ///
    /// Reads the prior_contexts from `--input` (`-`: stdin), else from the PRIOR_CONTEXTS
    /// environment variable (or the file $PRIOR_CONTEXTS_FILE names, when it is set), and the
    /// plan gate's answer from PLAN_GATE_FEEDBACK (unset, or the
    /// literal `{{human_review.feedback}}`, means the gate never ran). The section defaults to
    /// PR_BODY_SECTION. The rules are conductor-core's `pipeline::pr_body`. Reads no database
    /// and no conductor config.
    ///
    /// With `--replace-in FILE` (only with `--section smokes`, `verification` or `removed-tests`),
    /// prints that PR body with its `## Smokes` section replaced (or inserted before `## Risks
    /// and open questions`, else before a trailing Closes line, else at the end), as
    /// update-pr-smokes.sh does after a push. The section is `--section-file`'s text when
    /// given, else built from the prior contexts; without one the body is printed unchanged.
    /// `--section removed-tests` (#3986) splices the `## Removed or changed tests` section the
    /// same way, from `--section-file` only, and an empty file removes the section.
    /// `--section verification` (#4022) splices the `## Verification` section, inserted before
    /// `## Smokes`, else before `## Removed or changed tests`, else where Smokes would go; an
    /// empty section leaves the body unchanged.
    ///
    /// When verify recorded the commit it tested, `## Verification` names it and carries
    /// `<!-- conductor:verified-sha <sha> -->` and `<!-- conductor:verified-passed [names] -->`.
    /// `--head` (default: PR_BODY_HEAD) is the commit the body is written for; when it differs
    /// from the tested one, the section says the later commits were not verified.
    ///
    /// Exit status: 0 (with no output when there is nothing to write), or 1: with nothing on
    /// stderr when the prior contexts are empty or a bare `{{...}}` template, with the reason
    /// on stderr when they can't be read.
    PrBody {
        /// Read the prior_contexts JSON from FILE (`-`: stdin) instead of $PRIOR_CONTEXTS (or
        /// $PRIOR_CONTEXTS_FILE)
        #[arg(long, value_name = "FILE")]
        input: Option<std::path::PathBuf>,
        /// The text to print (default: $PR_BODY_SECTION, else the whole body)
        #[arg(long, value_enum)]
        section: Option<PrBodySectionArg>,
        /// The PR body file to put the section in
        #[arg(long, value_name = "FILE", requires = "section")]
        replace_in: Option<std::path::PathBuf>,
        /// The rendered section to put in `--replace-in`'s body
        #[arg(long, value_name = "FILE", requires = "replace_in")]
        section_file: Option<std::path::PathBuf>,
        /// The commit the body is written for; `## Verification` flags it when it isn't the
        /// one verify tested (default: $PR_BODY_HEAD; empty: none)
        #[arg(long, value_name = "SHA")]
        head: Option<String>,
    },
    /// List the tests a PR removes, renames, moves or flips (#3986), for review-pr's
    /// detect-removed-tests step.
    ///
    /// Compares the test names in each changed file between the merge base of `--base` and
    /// `--head` and `--head` itself (the whole PR diff, renamed files by their old path). Test
    /// declarations are recognised for Rust (`#[test]`, `#[tokio::test]`, `#[rstest]`, … and
    /// `fn test_*` under `tests/`), Swift (`func test…`, `@Test`) and JS/TS (`it(`, `test(`),
    /// plus the `[[test_pattern]]` entries of `--patterns-from`'s .conductor/verify.toml (the
    /// base branch, never the PR's own). Within a file, a gone test and a new one with similar
    /// names pair as a rename, which is flipped when the names suggest the opposite expectation
    /// (`accepts`/`rejects`, `re_runs`/`refuses`, a negation on one side, …). A test that left
    /// one file for another is moved. The rules are conductor-core's
    /// `pipeline::removed_tests`. Reads no database and no conductor config.
    ///
    /// `--format json` prints `{removed, flipped, renamed, moved, config_error, section}`;
    /// `--format section` prints only the PR body's `## Removed or changed tests` section
    /// (nothing when no test is listed). An invalid verify.toml at `--patterns-from` is
    /// reported in `config_error`, and the built-in patterns still run.
    ///
    /// Exit status: 0, or 1 when git can't find the merge base or list the changes, printed
    /// on stderr.
    RemovedTests {
        /// The base: the PR's base branch, such as origin/main
        #[arg(long, value_name = "REF")]
        base: String,
        /// The PR's head
        #[arg(long, value_name = "REF", default_value = "HEAD")]
        head: String,
        /// Read `[[test_pattern]]` from this ref's .conductor/verify.toml (default: none)
        #[arg(long, value_name = "REF")]
        patterns_from: Option<String>,
        /// The repo or worktree root (default: the current directory)
        #[arg(long, value_name = "DIR")]
        repo: Option<std::path::PathBuf>,
        /// Output format
        #[arg(long, value_enum, default_value_t = RemovedTestsFormat::Json)]
        format: RemovedTestsFormat,
    },
    /// Say whether a person accepted a review's blocking findings at iterate-pr's review stop
    /// (#3853) or pushback gate (#3865), or at prepare-merge's merge gate (#4301), as one line
    /// of JSON.
    ///
    /// The answer comes from the gate's own row in conductor's database, never from a review, a
    /// comment or an agent's output. "Review stop" below and in `reason` means any of these gates.
    /// `--gate-run` reads the newest review stop of one iterate-pr
    /// run, for record-review-acceptance.sh. `--for-run` with `--pr` and `--head` finds the
    /// newest one about that PR and commit in the calling run's repo, for check-pr-ready.sh; only
    /// it reads the merge gate, and only one that asked about removed or flipped tests.
    /// `--withheld-review` with `--for-run` and `--pr` reads the newest answer at the merge gate
    /// of an earlier prepare-merge run about that PR, in the calling run's repo, whose gate asked
    /// a person to sign off the withheld review of a PR that changes the review pipeline (#4649);
    /// a gate that asked only about something else is skipped. It takes no `--head`:
    /// check-pr-ready.sh decides whether the answer's commit covers the PR's head.
    /// The rules are conductor-core's `workflow::review_acceptance`. Opens the database
    /// read-only and never migrates it.
    ///
    /// Prints `accepted` and `reason` (why not, "" when accepted), and for an acceptance also
    /// `run_id`, `gate_step_id`, `pr_number`, `head_sha`, `review_id`, `accepted_by`,
    /// `accepted_at`, `note`, `findings`, `sign_offs` (those of the findings about a removed or
    /// flipped test), `via` (`review_stop`, `pushback` or `merge_gate`) and `recorded` (posted
    /// on the PR). With `--withheld-review` an approval has `run_id`, `gate_step_id`,
    /// `pr_number`, `head_sha` (the commit the gate asked about), `accepted_by`, `accepted_at`,
    /// `note` and `via` (`merge_gate`), and none of the fields about findings.
    ///
    /// Exit status: 0 for either answer, 1 on an error, which includes an answer about a
    /// withheld review that can't be read (such as a gate row without its commit).
    ReviewAcceptance {
        /// The iterate-pr run whose review stop to read
        #[arg(
            long,
            value_name = "RUN_ID",
            required_unless_present = "for_run",
            conflicts_with = "for_run"
        )]
        gate_run: Option<String>,
        /// The run that asks; its repo is searched for the review stop
        #[arg(long, value_name = "RUN_ID", requires = "pr")]
        for_run: Option<String>,
        /// The PR number
        #[arg(long, value_name = "N", requires = "for_run")]
        pr: Option<u64>,
        /// The reviewed commit, the full SHA
        #[arg(
            long,
            value_name = "SHA",
            requires = "for_run",
            required_unless_present_any = ["gate_run", "withheld_review"]
        )]
        head: Option<String>,
        /// Read the answer about the PR's withheld review at an earlier prepare-merge run's
        /// merge gate, not an acceptance of findings
        #[arg(
            long,
            requires = "for_run",
            requires = "pr",
            conflicts_with_all = ["head", "gate_run"]
        )]
        withheld_review: bool,
    },
    /// Say which of a PR's removed or flipped tests a person accepted (#4312), as one line of
    /// JSON.
    ///
    /// A person accepts such a test at one of iterate-pr's review gates, at prepare-merge's merge
    /// gate (#4381), or with a reply on the PR that answers the finding and names the test file.
    /// The acceptance holds for the rest of the PR while the test stays removed or flipped: git
    /// history is checked, so a test that was restored, or whose kind or new name changed, is asked
    /// about again. The records come from the script steps' own rows in conductor's database, never
    /// from a comment. The rules are conductor-core's `pipeline::accepted_tests` and
    /// `workflow::review_acceptance`. Opens the database read-only and never migrates it.
    ///
    /// `--gate-run` prints what the approved gate of one iterate-pr or prepare-merge run accepts,
    /// for record-review-acceptance.sh and record-gate-answer.sh, with the state at the commit it
    /// was about. `--for-run` with `--pr` prints the state at `--head`, for detect-removed-tests.sh
    /// and accepted-tests.sh, and adds this round's replies from $PRIOR_CONTEXTS (or the file
    /// $PRIOR_CONTEXTS_FILE names) when it is set.
    ///
    /// Prints `head`, `accepted_tests` (`file`, `name`, `kind`, `new_name`, `count`,
    /// `accepted_by`, `accepted_at`, `via`, `commit`, `url`, `lines`), `open_tests` (the listed
    /// tests that still need a decision), `new_acceptances` (what the gate or this round's
    /// replies accept, for the step to record), `section` (the PR body's
    /// `## Removed or changed tests`) and `warnings` (why an acceptance could not be checked).
    ///
    /// `--for-run` also prints `accepted_findings` (#4520): the other findings a person accepted on
    /// the PR, at any of those gates, that still hold at `--head`, because the finding's file and
    /// every file its text names are the same as at the accepted commit. Each has `reviewer`,
    /// `file`, `line`, `severity`, `message`, `accepted_by`, `accepted_at`, `commit` and `via`.
    ///
    /// Exit status: 0, or 1 on an error, printed on stderr.
    AcceptedTests {
        /// The iterate-pr or prepare-merge run whose gate was approved
        #[arg(
            long,
            value_name = "RUN_ID",
            required_unless_present = "for_run",
            conflicts_with_all = ["for_run", "head"]
        )]
        gate_run: Option<String>,
        /// The run that asks; its repo is searched for acceptances
        #[arg(long, value_name = "RUN_ID", requires = "pr")]
        for_run: Option<String>,
        /// The PR number
        #[arg(long, value_name = "N", requires = "for_run")]
        pr: Option<u64>,
        /// The PR's head (default: HEAD)
        #[arg(long, value_name = "REF")]
        head: Option<String>,
        /// The base: the PR's base branch, such as origin/main
        #[arg(long, value_name = "REF")]
        base: String,
        /// Read `[[test_pattern]]` from this ref's .conductor/verify.toml (default: none)
        #[arg(long, value_name = "REF")]
        patterns_from: Option<String>,
        /// The repo or worktree root (default: the current directory)
        #[arg(long, value_name = "DIR")]
        repo: Option<std::path::PathBuf>,
    },
    /// Print the database schema versions this conductor supports, one per line (#4110), for
    /// lib-branch-home.sh.
    ///
    /// Each line is `<name>`, `<table>` and `<version>`, separated by tabs: conductor's own
    /// schema first, then each runkon store that keeps tables in conductor's database. The table
    /// is the one that holds the version there. Opening a database migrates every schema that is
    /// older in it, and is refused when one is newer, so the pipeline compares these versions
    /// with the real database before it runs a branch's build.
    ///
    /// Reads no database and no config, and creates nothing.
    SchemaVersions {},
    /// Print the JSON Schema of a settings file, as this conductor reads it (#4425).
    ///
    /// `pipeline` is .conductor/pipeline.toml, `verify` .conductor/verify.toml and `config`
    /// ~/.conductor/config.toml. An editor that reads a `#:schema` first line (Taplo and the
    /// extensions built on it) completes and checks the file with it. The same schemas are
    /// committed in conductor-ai's docs/schemas/.
    ///
    /// Reads no settings file, no database and no config, so it never prints a value from one.
    Schema {
        /// The settings file
        #[arg(value_enum)]
        file: SchemaFileArg,
    },
}

/// The settings file whose schema `pipeline schema` prints.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum SchemaFileArg {
    /// .conductor/pipeline.toml
    Pipeline,
    /// .conductor/verify.toml
    Verify,
    /// ~/.conductor/config.toml
    Config,
}

/// The output of `workflow diagram`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum DiagramFormatArg {
    /// A Mermaid flowchart
    Mermaid,
    /// The workflow graph as JSON
    Json,
}

/// The output of `pipeline commit-message`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum CommitMessageFormat {
    /// One line of JSON: `{"subject": …, "body": …}`
    Json,
    /// `Subject: …`, `Body:` and the body, as squash-merge.sh's dry run prints it
    Text,
}

/// The text `pipeline pr-body` prints.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum PrBodySectionArg {
    /// The whole description
    Full,
    /// Only the `## Smokes` section
    Smokes,
    /// Only the Decisions text, without its heading
    Decisions,
    /// Only the `## Verification` section, with the commit verify tested
    Verification,
    /// The `## Removed or changed tests` section; only with `--replace-in` and `--section-file`
    RemovedTests,
}

/// The output of `pipeline removed-tests`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum RemovedTestsFormat {
    /// The lists, the config error and the PR body section, as JSON
    Json,
    /// Only the PR body's `## Removed or changed tests` section
    Section,
}

/// The output of `pipeline review-state`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum ReviewStateFormat {
    /// One line of JSON, the step's FLOW_OUTPUT
    Json,
}

/// How a repo's reviews reach the PR, for `pipeline posted-reviews`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum ReviewDeliveryArg {
    /// Formal PR reviews (REST)
    Review,
    /// Issue comments with the review marker (GraphQL nodes)
    Comment,
}

impl From<ReviewDeliveryArg> for conductor_core::pipeline::ReviewDelivery {
    fn from(arg: ReviewDeliveryArg) -> Self {
        match arg {
            ReviewDeliveryArg::Review => Self::Review,
            ReviewDeliveryArg::Comment => Self::Comment,
        }
    }
}

impl From<RequestedScopeArg> for conductor_core::pipeline::RequestedScope {
    fn from(arg: RequestedScopeArg) -> Self {
        match arg {
            RequestedScopeArg::Auto => Self::Auto,
            RequestedScopeArg::Full => Self::Full,
            RequestedScopeArg::Incremental => Self::Incremental,
            RequestedScopeArg::Resolution => Self::Resolution,
        }
    }
}

/// The scope `pipeline review-scope` is asked for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum RequestedScopeArg {
    /// The commits since the last review
    Auto,
    /// The whole PR
    Full,
    /// The commits since `--since`
    Incremental,
    /// The PR's files that changed since `--since`, after a base conflict was resolved
    Resolution,
}

/// The output of `pipeline hook-context`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum HookContextFormat {
    /// One line of JSON, the step's FLOW_OUTPUT
    Json,
}

/// The output of `pipeline changed`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum ChangedFormat {
    /// One line of JSON
    Json,
}

/// A stage of `pipeline verify`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum VerifyStageArg {
    /// fmt and clippy, or the `lint` commands
    Lint,
    /// The build, test targets' compile, pending snapshots and validate
    Build,
    /// Tests, the flaky rerun, `[[test_when]]`, smokes and script tests
    Test,
    /// The `device` commands and `stage = "device"` suites
    Device,
}

impl From<VerifyStageArg> for conductor_core::pipeline::Stage {
    fn from(s: VerifyStageArg) -> Self {
        use conductor_core::pipeline::Stage;
        match s {
            VerifyStageArg::Lint => Stage::Lint,
            VerifyStageArg::Build => Stage::Build,
            VerifyStageArg::Test => Stage::Test,
            VerifyStageArg::Device => Stage::Device,
        }
    }
}

/// The stages of `pipeline acceptance-checks`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum AcceptancePartArg {
    /// Every stage but device
    Checks,
    /// The device stage
    Device,
}

impl From<AcceptancePartArg> for conductor_core::pipeline::AcceptancePart {
    fn from(p: AcceptancePartArg) -> Self {
        match p {
            AcceptancePartArg::Checks => Self::Checks,
            AcceptancePartArg::Device => Self::Device,
        }
    }
}

/// What `pipeline verify-result` does with the result.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum VerifyResultAction {
    /// Validate the result
    Check,
    /// Validate it, keep it as the stage's result for HEAD and print it back
    Record,
}

/// The output of `pipeline verify-plan`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum VerifyPlanFormat {
    /// The plan as one line of JSON
    Json,
}

/// The output of `pipeline verify-config`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum VerifyConfigFormat {
    /// `VC_*` shell assignments, single-quoted, for `eval`
    Sh,
    /// The settings as JSON
    Json,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn create_issue_milestone(extra: &[&str]) -> Option<String> {
        let mut argv = vec![
            "conductor",
            "agent",
            "create-issue",
            "--title",
            "t",
            "--body",
            "b",
        ];
        argv.extend_from_slice(extra);
        match Cli::try_parse_from(argv).unwrap().command {
            Commands::Agent {
                command: AgentCommands::CreateIssue { milestone, .. },
            } => milestone,
            _ => panic!("expected agent create-issue"),
        }
    }

    fn server_command(args: &[&str]) -> Result<ServerCommands, clap::Error> {
        let argv = ["conductor", "server"].iter().chain(args);
        match Cli::try_parse_from(argv)?.command {
            Commands::Server { command } => Ok(command),
            _ => panic!("expected server"),
        }
    }

    #[test]
    fn server_run_and_install_take_an_address() {
        let given = ["--host", "::1", "--port", "4000"];
        for name in ["run", "install"] {
            let args: Vec<&str> = std::iter::once(name).chain(given).collect();
            let (host, port) = match server_command(&args).unwrap() {
                ServerCommands::Run { host, port, .. } => (host, port),
                ServerCommands::Install { host, port, .. } => (host, port),
                _ => panic!("expected {name}"),
            };
            assert_eq!(host, Some("::1".parse().unwrap()), "{name}");
            assert_eq!(port, Some(4000), "{name}");
            assert!(server_command(&[name, "--host", "localhost"]).is_err());
        }
        // A free port is a new one at every start, which no client could find.
        assert!(server_command(&["run", "--port", "0"]).is_ok());
        assert!(server_command(&["install", "--port", "0"]).is_err());
    }

    #[test]
    fn server_install_takes_a_path() {
        match server_command(&["install", "--path", "/a:/b"]).unwrap() {
            ServerCommands::Install { path, .. } => assert_eq!(path.as_deref(), Some("/a:/b")),
            _ => panic!("expected install"),
        }
        assert!(server_command(&["install", "--path", ""]).is_err());
        assert!(server_command(&["run", "--path", "/a"]).is_err());
    }

    /// The `--allow-plain-http` of `conductor server run` with `args`.
    fn server_run_args(args: &[&str]) -> Result<bool, clap::Error> {
        let argv = ["conductor", "server", "run"].iter().chain(args);
        match Cli::try_parse_from(argv)?.command {
            Commands::Server {
                command:
                    ServerCommands::Run {
                        allow_plain_http, ..
                    },
            } => Ok(allow_plain_http),
            _ => panic!("expected server run"),
        }
    }

    #[test]
    fn parse_args_accepts_the_flag_and_help() {
        assert!(!server_run_args(&[]).unwrap());
        assert!(server_run_args(&["--allow-plain-http"]).unwrap());
        for help in ["--help", "-h"] {
            let kind = server_run_args(&[help]).err().map(|e| e.kind());
            assert_eq!(kind, Some(clap::error::ErrorKind::DisplayHelp), "{help}");
        }
    }

    #[test]
    fn parse_args_refuses_an_unknown_argument() {
        let err = server_run_args(&["--tls"]).err().unwrap().to_string();
        assert!(err.contains("--tls"), "{err}");
    }

    #[test]
    fn the_old_web_command_takes_anything() {
        for args in [
            &[][..],
            &["token"],
            &["token", "--rotate"],
            &["--help"],
            &["-h"],
        ] {
            let argv = ["conductor", "web"].iter().chain(args);
            let command = Cli::try_parse_from(argv).unwrap().command;
            assert!(matches!(command, Commands::Web { .. }), "{args:?}");
        }
    }

    #[test]
    fn test_worktree_create_refuses_auto_agent() {
        let argv = [
            "conductor",
            "worktree",
            "create",
            "my-repo",
            "fix-42-crash",
            "--ticket",
            "42",
        ];
        assert!(Cli::try_parse_from(argv).is_ok());

        let kind = Cli::try_parse_from(argv.into_iter().chain(["--auto-agent"]))
            .err()
            .map(|e| e.kind());
        assert_eq!(kind, Some(clap::error::ErrorKind::UnknownArgument));
    }

    #[test]
    fn test_workflow_dismiss_parses() {
        for (argv, want) in [
            (vec!["conductor", "workflow", "dismiss", "r1"], false),
            (
                vec!["conductor", "workflow", "dismiss", "r1", "--undo"],
                true,
            ),
        ] {
            match Cli::try_parse_from(argv).unwrap().command {
                Commands::Workflow {
                    command: WorkflowCommands::Dismiss { id, undo },
                } => assert_eq!((id.as_str(), undo), ("r1", want)),
                _ => panic!("expected workflow dismiss"),
            }
        }
    }

    #[test]
    fn test_workflow_pause_parses() {
        for (argv, want) in [
            (vec!["conductor", "workflow", "pause", "r1"], None),
            (
                vec![
                    "conductor",
                    "workflow",
                    "pause",
                    "r1",
                    "--reason",
                    "an upgrade",
                ],
                Some("an upgrade"),
            ),
        ] {
            match Cli::try_parse_from(argv).unwrap().command {
                Commands::Workflow {
                    command: WorkflowCommands::Pause { id, reason },
                } => assert_eq!((id.as_str(), reason.as_deref()), ("r1", want)),
                _ => panic!("expected workflow pause"),
            }
        }
        assert!(Cli::try_parse_from(["conductor", "workflow", "pause"]).is_err());
    }

    #[test]
    fn test_workflow_purge_run_is_repeatable_and_conflicts_with_filters() {
        let argv = ["conductor", "workflow", "purge", "--run", "a", "--run", "b"];
        match Cli::try_parse_from(argv).unwrap().command {
            Commands::Workflow {
                command: WorkflowCommands::Purge { run, .. },
            } => assert_eq!(run, ["a", "b"]),
            _ => panic!("expected workflow purge"),
        }
        for extra in [["--repo", "x"], ["--status", "failed"]] {
            let argv = ["conductor", "workflow", "purge", "--run", "a"]
                .into_iter()
                .chain(extra);
            let kind = Cli::try_parse_from(argv).err().map(|e| e.kind());
            assert_eq!(kind, Some(clap::error::ErrorKind::ArgumentConflict));
        }
    }

    #[test]
    fn queue_add_takes_after_release_together_with_after_or_before() {
        let base = [
            "conductor",
            "queue",
            "add",
            "conductor-ai",
            "--milestone",
            "0.30.1",
        ];
        let with = |extra: &[&'static str]| {
            Cli::try_parse_from(base.iter().copied().chain(extra.iter().copied()))
                .err()
                .map(|e| e.kind())
        };
        assert_eq!(with(&["--after-release", "0.30.0"]), None);
        assert_eq!(with(&["--after", "12"]), None);
        assert_eq!(with(&["--after-release", "0.30.0", "--after", "12"]), None);
        assert_eq!(with(&["--after-release", "0.30.0", "--before", "12"]), None);
    }

    #[test]
    fn test_needs_you_parses() {
        for (argv, want) in [
            (vec!["conductor", "needs-you"], false),
            (vec!["conductor", "needs-you", "--json"], true),
        ] {
            match Cli::try_parse_from(argv).unwrap().command {
                Commands::NeedsYou { json, server } => {
                    assert_eq!(json, want);
                    assert_eq!(server, None);
                }
                _ => panic!("expected needs-you"),
            }
        }
    }

    #[test]
    fn test_plan_parses() {
        for (argv, want) in [
            (vec!["conductor", "plan"], (vec![], false)),
            (
                vec!["conductor", "plan", "--repo", "a", "--repo", "b", "--json"],
                (vec!["a".to_string(), "b".to_string()], true),
            ),
        ] {
            match Cli::try_parse_from(argv).unwrap().command {
                Commands::Plan { repo, json } => assert_eq!((repo, json), want),
                _ => panic!("expected plan"),
            }
        }
    }

    #[test]
    fn test_statusline_parses() {
        for (argv, want) in [
            (vec!["conductor", "statusline"], (false, None)),
            (
                vec!["conductor", "statusline", "--no-color", "--max-width", "60"],
                (true, Some(60)),
            ),
        ] {
            match Cli::try_parse_from(argv).unwrap().command {
                Commands::Statusline {
                    no_color,
                    max_width,
                } => assert_eq!((no_color, max_width), want),
                _ => panic!("expected statusline"),
            }
        }
        let wide = ["conductor", "statusline", "--max-width", "wide"];
        assert!(Cli::try_parse_from(wide).is_err());
    }

    #[test]
    fn test_create_issue_milestone_flag() {
        assert_eq!(create_issue_milestone(&[]), None);
        assert_eq!(
            create_issue_milestone(&["--milestone", "0.20.0"]),
            Some("0.20.0".to_string())
        );
    }

    fn queue_command(argv: &[&str]) -> QueueCommands {
        let mut full = vec!["conductor", "queue"];
        full.extend_from_slice(argv);
        match Cli::try_parse_from(full).unwrap().command {
            Commands::Queue { command } => command,
            _ => panic!("expected a queue command"),
        }
    }

    #[test]
    fn test_queue_run_and_stop_parse() {
        assert!(matches!(
            queue_command(&["run"]),
            QueueCommands::Run { foreground: false }
        ));
        assert!(matches!(
            queue_command(&["run", "--foreground"]),
            QueueCommands::Run { foreground: true }
        ));
        assert!(matches!(queue_command(&["stop"]), QueueCommands::Stop));
    }

    #[test]
    fn test_queue_status_parses() {
        match queue_command(&["status"]) {
            QueueCommands::Status {
                json, all, color, ..
            } => {
                assert!(!json && !all);
                assert_eq!(color, ColorWhen::Auto);
            }
            _ => panic!("expected status"),
        }
        match queue_command(&["status", "--json", "--all", "--color", "always"]) {
            QueueCommands::Status {
                json, all, color, ..
            } => {
                assert!(json && all);
                assert_eq!(color, ColorWhen::Always);
            }
            _ => panic!("expected status"),
        }
    }

    #[test]
    fn test_queue_status_parses_the_filters_and_the_brief_form() {
        match queue_command(&["status"]) {
            QueueCommands::Status {
                repo,
                base,
                open,
                brief,
                ..
            } => {
                assert!(repo.is_empty());
                assert_eq!(base, None);
                assert!(!open && !brief);
            }
            _ => panic!("expected status"),
        }
        let argv = [
            "status",
            "--repo",
            "a",
            "--repo",
            "b",
            "--base",
            "release/1.2.0",
            "--open",
            "--brief",
            "--json",
        ];
        match queue_command(&argv) {
            QueueCommands::Status {
                json,
                repo,
                base,
                open,
                brief,
                ..
            } => {
                assert!(json && open && brief);
                assert_eq!(repo, ["a", "b"]);
                assert_eq!(base.as_deref(), Some("release/1.2.0"));
            }
            _ => panic!("expected status"),
        }
        for flag in ["--open", "--brief"] {
            let argv = ["conductor", "queue", "status", "--all", flag];
            assert!(Cli::try_parse_from(argv).is_err(), "{flag} with --all");
        }
    }

    #[test]
    fn test_queue_wait_parses() {
        match queue_command(&["wait", "--repo", "a", "--repo", "b", "--timeout", "5"]) {
            QueueCommands::Wait {
                repo,
                timeout,
                exit_on,
                ignore,
                since,
                cost_cap,
                json,
            } => {
                assert_eq!(repo, ["a", "b"]);
                assert_eq!(timeout, Some(5));
                assert!(exit_on.is_empty());
                assert!(ignore.is_empty());
                assert_eq!(since, None);
                assert_eq!(cost_cap, None);
                assert!(!json);
            }
            _ => panic!("expected wait"),
        }
        use conductor_core::queue::QueueWaitEvent;
        match queue_command(&[
            "wait",
            "--exit-on",
            "gate,parked",
            "--exit-on",
            "runner-gone",
        ]) {
            QueueCommands::Wait { exit_on, .. } => assert_eq!(
                exit_on,
                [
                    QueueWaitEvent::Gate,
                    QueueWaitEvent::Parked,
                    QueueWaitEvent::RunnerGone
                ]
            ),
            _ => panic!("expected wait"),
        }
        match queue_command(&["wait", "--ignore", "a#1", "--ignore", "2"]) {
            QueueCommands::Wait { ignore, .. } => assert_eq!(ignore, ["a#1", "2"]),
            _ => panic!("expected wait"),
        }
        match queue_command(&["wait", "--since", "c1.e30", "--ignore", "a#1"]) {
            QueueCommands::Wait { since, ignore, .. } => {
                assert_eq!(since.as_deref(), Some("c1.e30"));
                assert_eq!(ignore, ["a#1"]);
            }
            _ => panic!("expected wait"),
        }
        let err = Cli::try_parse_from(["conductor", "queue", "wait", "--exit-on", "gate,nope"])
            .err()
            .expect("an unknown event is refused")
            .to_string();
        assert!(err.contains("unknown event `nope`"), "{err}");

        match queue_command(&[
            "wait",
            "--cost-cap",
            "20",
            "--exit-on",
            "over-cost,usage-hold,disk-hold",
        ]) {
            QueueCommands::Wait {
                cost_cap, exit_on, ..
            } => {
                assert_eq!(cost_cap, Some(20.0));
                assert_eq!(
                    exit_on,
                    [
                        QueueWaitEvent::OverCost,
                        QueueWaitEvent::UsageHold,
                        QueueWaitEvent::DiskHold
                    ]
                );
            }
            _ => panic!("expected wait"),
        }
        for bad in ["-1", "NaN", "inf", "lots"] {
            let parsed = Cli::try_parse_from(["conductor", "queue", "wait", "--cost-cap", bad]);
            assert!(parsed.is_err(), "--cost-cap {bad} was taken");
        }
    }

    #[test]
    fn test_queue_clear_parses() {
        match queue_command(&["clear"]) {
            QueueCommands::Clear { repo, yes, json } => {
                assert_eq!(repo, None);
                assert!(!yes && !json);
            }
            _ => panic!("expected clear"),
        }
        match queue_command(&["clear", "--repo", "alpha", "--yes", "--json"]) {
            QueueCommands::Clear { repo, yes, json } => {
                assert_eq!(repo.as_deref(), Some("alpha"));
                assert!(yes && json);
            }
            _ => panic!("expected clear"),
        }
    }

    #[test]
    fn test_queue_approve_parses() {
        match queue_command(&["approve", "alpha#7"]) {
            QueueCommands::Approve { ticket, actor } => {
                assert_eq!(ticket, "alpha#7");
                assert_eq!(actor.flag, None);
            }
            _ => panic!("expected approve"),
        }
        assert!(Cli::try_parse_from(["conductor", "queue", "approve"]).is_err());
    }

    #[test]
    fn test_queue_show_parses() {
        match queue_command(&["show", "alpha#7"]) {
            QueueCommands::Show { ticket, json } => {
                assert_eq!(ticket, "alpha#7");
                assert!(!json);
            }
            _ => panic!("expected show"),
        }
        match queue_command(&["show", "7", "--json"]) {
            QueueCommands::Show { ticket, json } => {
                assert_eq!(ticket, "7");
                assert!(json);
            }
            _ => panic!("expected show"),
        }
        assert!(Cli::try_parse_from(["conductor", "queue", "show"]).is_err());
    }

    #[test]
    fn test_queue_recheck_parses() {
        match queue_command(&["recheck", "alpha#7"]) {
            QueueCommands::Recheck { ticket, .. } => assert_eq!(ticket, "alpha#7"),
            _ => panic!("expected recheck"),
        }
    }

    #[test]
    fn test_queue_answer_parses() {
        match queue_command(&["answer", "alpha#7", "--body", "Use v2."]) {
            QueueCommands::Answer {
                ticket,
                body,
                body_file,
                ..
            } => {
                assert_eq!(ticket, "alpha#7");
                assert_eq!(body.as_deref(), Some("Use v2."));
                assert_eq!(body_file, None);
            }
            _ => panic!("expected answer"),
        }
        match queue_command(&["answer", "alpha#7", "--body-file", "-"]) {
            QueueCommands::Answer {
                body, body_file, ..
            } => {
                assert_eq!(body, None);
                assert_eq!(body_file, Some(std::path::PathBuf::from("-")));
            }
            _ => panic!("expected answer"),
        }
        // Exactly one of the two.
        for args in [
            &["queue", "answer", "alpha#7"][..],
            &[
                "queue",
                "answer",
                "alpha#7",
                "--body",
                "a",
                "--body-file",
                "f",
            ][..],
        ] {
            let args = std::iter::once("conductor").chain(args.iter().copied());
            assert!(Cli::try_parse_from(args).is_err());
        }
    }

    #[test]
    fn queue_retry_takes_max_turns_with_a_step_only() {
        match queue_command(&[
            "retry",
            "alpha#7",
            "--from-step",
            "implement",
            "--max-turns",
            "500",
        ]) {
            QueueCommands::Retry {
                from_step,
                max_turns,
                ..
            } => {
                assert_eq!(from_step.as_deref(), Some("implement"));
                assert_eq!(max_turns, Some(500));
            }
            _ => panic!("expected retry"),
        }
        for args in [
            &["queue", "retry", "7", "--max-turns", "500"][..],
            &[
                "queue",
                "retry",
                "7",
                "--from-step",
                "x",
                "--max-turns",
                "-1",
            ][..],
            &[
                "queue",
                "retry",
                "7",
                "--from-step",
                "x",
                "--max-turns",
                "500",
                "--start-over",
            ][..],
        ] {
            let args = std::iter::once("conductor").chain(args.iter().copied());
            assert!(Cli::try_parse_from(args).is_err());
        }
    }

    #[test]
    fn workflow_resume_takes_max_turns_with_a_step_only() {
        let cli = Cli::try_parse_from([
            "conductor",
            "workflow",
            "resume",
            "R1",
            "--from-step",
            "implement",
            "--max-turns",
            "500",
        ])
        .unwrap();
        match cli.command {
            Commands::Workflow {
                command:
                    WorkflowCommands::Resume {
                        from_step,
                        max_turns,
                        ..
                    },
            } => {
                assert_eq!(from_step.as_deref(), Some("implement"));
                assert_eq!(max_turns, Some(500));
            }
            _ => panic!("expected workflow resume"),
        }
        for args in [
            &["workflow", "resume", "R1", "--max-turns", "500"][..],
            &[
                "workflow",
                "resume",
                "R1",
                "--from-step",
                "x",
                "--max-turns",
                "5",
                "--restart",
            ][..],
        ] {
            let args = std::iter::once("conductor").chain(args.iter().copied());
            assert!(Cli::try_parse_from(args).is_err());
        }
    }

    #[test]
    fn test_queue_retry_parses() {
        match queue_command(&["retry", "alpha#7"]) {
            QueueCommands::Retry {
                ticket,
                from_step,
                close_as_fixed,
                start_over,
                fix_from_note,
                use_finished_run,
                after,
                max_turns,
                actor,
            } => {
                assert_eq!(ticket, "alpha#7");
                assert_eq!(actor.flag, None);
                assert_eq!(from_step, None);
                assert!(!close_as_fixed && !start_over && !fix_from_note && !use_finished_run);
                assert_eq!(after, None);
                assert_eq!(max_turns, None);
            }
            _ => panic!("expected retry"),
        }
        match queue_command(&["retry", "7", "--from-step", "verify"]) {
            QueueCommands::Retry {
                ticket, from_step, ..
            } => {
                assert_eq!(ticket, "7");
                assert_eq!(from_step.as_deref(), Some("verify"));
            }
            _ => panic!("expected retry"),
        }
        match queue_command(&["retry", "7", "--close-as-fixed"]) {
            QueueCommands::Retry {
                close_as_fixed,
                start_over,
                from_step,
                ..
            } => {
                assert!(close_as_fixed && !start_over && from_step.is_none());
            }
            _ => panic!("expected retry"),
        }
        match queue_command(&["retry", "7", "--start-over"]) {
            QueueCommands::Retry { start_over, .. } => assert!(start_over),
            _ => panic!("expected retry"),
        }
        match queue_command(&["retry", "7", "--fix-from-note"]) {
            QueueCommands::Retry {
                fix_from_note,
                start_over,
                close_as_fixed,
                from_step,
                ..
            } => assert!(fix_from_note && !start_over && !close_as_fixed && from_step.is_none()),
            _ => panic!("expected retry"),
        }
        match queue_command(&["retry", "7", "--use-finished-run"]) {
            QueueCommands::Retry {
                use_finished_run,
                start_over,
                from_step,
                after,
                ..
            } => assert!(use_finished_run && !start_over && from_step.is_none() && after.is_none()),
            _ => panic!("expected retry"),
        }
        match queue_command(&["retry", "7", "--from-step", "verify", "--after", "alpha#3"]) {
            QueueCommands::Retry {
                from_step, after, ..
            } => {
                assert_eq!(from_step.as_deref(), Some("verify"));
                assert_eq!(after.as_deref(), Some("alpha#3"));
            }
            _ => panic!("expected retry"),
        }
        match queue_command(&["retry", "7", "--start-over", "--after", "3"]) {
            QueueCommands::Retry {
                start_over, after, ..
            } => assert!(start_over && after.as_deref() == Some("3")),
            _ => panic!("expected retry"),
        }
        assert!(Cli::try_parse_from(["conductor", "queue", "retry"]).is_err());
        for conflict in [
            &["--close-as-fixed", "--after", "3"][..],
            &["--close-as-fixed", "--start-over"][..],
            &["--close-as-fixed", "--from-step", "verify"][..],
            &["--start-over", "--from-step", "verify"][..],
            &["--fix-from-note", "--from-step", "verify"][..],
            &["--fix-from-note", "--close-as-fixed"][..],
            &["--fix-from-note", "--start-over"][..],
            &["--fix-from-note", "--after", "3"][..],
            &["--use-finished-run", "--start-over"][..],
            &["--use-finished-run", "--close-as-fixed"][..],
            &["--use-finished-run", "--fix-from-note"][..],
            &["--use-finished-run", "--from-step", "verify"][..],
            &["--use-finished-run", "--after", "3"][..],
        ] {
            let mut argv = vec!["conductor", "queue", "retry", "7"];
            argv.extend_from_slice(conflict);
            assert!(Cli::try_parse_from(argv).is_err(), "{conflict:?}");
        }
    }

    #[test]
    fn test_queue_milestone_report_and_its_old_name_take_the_same_options() {
        let args = ["--milestone", "1.2.0", "--repo", "alpha", "--json"];
        let new = match queue_command(&[&["milestone-report"][..], &args[..]].concat()) {
            QueueCommands::MilestoneReport(args) => args,
            _ => panic!("expected milestone-report"),
        };
        let old = match queue_command(&[&["report"][..], &args[..]].concat()) {
            QueueCommands::Report(args) => args,
            _ => panic!("expected report"),
        };
        assert_eq!(new, old);
        assert_eq!(new.milestone, "1.2.0");
        use clap::CommandFactory;
        let queue = Cli::command();
        let queue = queue.find_subcommand("queue").unwrap();
        assert!(queue.find_subcommand("report").unwrap().is_hide_set());
        assert!(!queue
            .find_subcommand("milestone-report")
            .unwrap()
            .is_hide_set());
    }

    #[test]
    fn test_queue_recap_parses() {
        match queue_command(&["recap"]) {
            QueueCommands::Recap { since, repo, json } => {
                assert_eq!((since, repo, json), (None, None, false));
            }
            _ => panic!("expected recap"),
        }
        match queue_command(&["recap", "--since", "8h", "--repo", "alpha", "--json"]) {
            QueueCommands::Recap { since, repo, json } => {
                assert_eq!(since.as_deref(), Some("8h"));
                assert_eq!(repo.as_deref(), Some("alpha"));
                assert!(json);
            }
            _ => panic!("expected recap"),
        }
    }

    #[test]
    fn test_actor_parses_on_the_commands_that_record_it() {
        use conductor_core::queue::Actor;
        match queue_command(&["fixing", "7", "--clear", "--actor", "agent"]) {
            QueueCommands::Fixing { actor, .. } => assert_eq!(actor.flag, Some(Actor::Agent)),
            _ => panic!("expected fixing"),
        }
        match queue_command(&["recheck", "7", "--actor", "person"]) {
            QueueCommands::Recheck { actor, .. } => assert_eq!(actor.flag, Some(Actor::Person)),
            _ => panic!("expected recheck"),
        }
        assert!(
            Cli::try_parse_from(["conductor", "queue", "approve", "7", "--actor", "bot"]).is_err()
        );
    }

    #[test]
    fn test_queue_fixing_parses() {
        match queue_command(&["fixing", "alpha#7", "--note", "fix on the PR", "--for", "6"]) {
            QueueCommands::Fixing {
                ticket,
                note,
                hours,
                clear,
                ..
            } => {
                assert_eq!(ticket, "alpha#7");
                assert_eq!(note.as_deref(), Some("fix on the PR"));
                assert_eq!(hours, Some(6));
                assert!(!clear);
            }
            _ => panic!("expected fixing"),
        }
        match queue_command(&["fixing", "7", "--clear"]) {
            QueueCommands::Fixing {
                note, hours, clear, ..
            } => assert!(clear && note.is_none() && hours.is_none()),
            _ => panic!("expected fixing"),
        }
        for bad in [
            &["fixing", "7"][..],
            &["fixing", "7", "--clear", "--note", "x"][..],
            &["fixing", "7", "--clear", "--for", "2"][..],
            &["fixing", "--note", "x"][..],
        ] {
            let mut argv = vec!["conductor", "queue"];
            argv.extend_from_slice(bad);
            assert!(Cli::try_parse_from(argv).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn test_queue_pause_and_resume_parse() {
        match queue_command(&[
            "pause",
            "--reason",
            "cutting 0.34.2",
            "--for",
            "2h",
            "--let-merges-finish",
        ]) {
            QueueCommands::Pause {
                reason,
                for_,
                let_merges_finish,
                in_flight,
                except,
            } => {
                assert_eq!(reason.as_deref(), Some("cutting 0.34.2"));
                assert_eq!(for_.as_deref(), Some("2h"));
                assert!(let_merges_finish);
                assert!(!in_flight && except.is_empty());
            }
            _ => panic!("expected pause"),
        }
        match queue_command(&["pause"]) {
            QueueCommands::Pause {
                reason,
                for_,
                let_merges_finish,
                in_flight,
                except,
            } => assert!(
                reason.is_none()
                    && for_.is_none()
                    && !let_merges_finish
                    && !in_flight
                    && except.is_empty()
            ),
            _ => panic!("expected pause"),
        }
        match queue_command(&["pause", "--in-flight", "--except", "4351", "alpha#12"]) {
            QueueCommands::Pause {
                in_flight, except, ..
            } => {
                assert!(in_flight);
                assert_eq!(except, ["4351", "alpha#12"]);
            }
            _ => panic!("expected pause"),
        }
        assert!(Cli::try_parse_from(["conductor", "queue", "pause", "--except"]).is_err());
        assert!(matches!(queue_command(&["resume"]), QueueCommands::Resume));
        assert!(Cli::try_parse_from(["conductor", "queue", "resume", "--reason", "x"]).is_err());
    }

    #[test]
    fn test_queue_pool_run_takes_the_command_after_the_dashes() {
        let argv = [
            "pool",
            "run",
            "simulator",
            "--max-wait",
            "10m",
            "--label",
            "Test the parser",
            "--",
            "sh",
            "--max-wait",
            "--label",
        ];
        match queue_command(&argv) {
            QueueCommands::Pool {
                command:
                    PoolCommands::Run {
                        pool,
                        max_wait,
                        label,
                        command,
                    },
            } => {
                assert_eq!(pool, "simulator");
                assert_eq!(max_wait.as_deref(), Some("10m"));
                assert_eq!(label.as_deref(), Some("Test the parser"));
                assert_eq!(command, ["sh", "--max-wait", "--label"]);
            }
            _ => panic!("expected pool run"),
        }
        for wrong in [
            &["simulator"][..],
            &["simulator", "sh"],
            &["simulator", "--"],
        ] {
            let argv = [&["conductor", "queue", "pool", "run"][..], wrong].concat();
            assert!(Cli::try_parse_from(argv).is_err(), "{wrong:?}");
        }
    }

    #[test]
    fn test_queue_pool_parses() {
        let pool_command = |argv: &[&str]| {
            let argv = [&["pool"][..], argv].concat();
            match queue_command(&argv) {
                QueueCommands::Pool { command } => command,
                _ => panic!("expected pool"),
            }
        };
        for (argv, as_json) in [(&["list"][..], false), (&["list", "--json"][..], true)] {
            match pool_command(argv) {
                PoolCommands::List { json } => assert_eq!(json, as_json),
                _ => panic!("expected pool list"),
            }
        }
        match pool_command(&["set", "merge:alpha/main", "0", "--for", "1h"]) {
            PoolCommands::Set {
                pool,
                capacity,
                for_,
            } => {
                assert_eq!((pool.as_str(), capacity), ("merge:alpha/main", 0));
                assert_eq!(for_.as_deref(), Some("1h"));
            }
            _ => panic!("expected pool set"),
        }
        match pool_command(&["reset", "agent"]) {
            PoolCommands::Reset { pool } => assert_eq!(pool, "agent"),
            _ => panic!("expected pool reset"),
        }
        for bad in [
            &["set", "agent"][..],
            &["set", "agent", "-1"][..],
            &["set", "agent", "two"][..],
            &["reset"][..],
        ] {
            let argv = [&["conductor", "queue", "pool"][..], bad].concat();
            assert!(Cli::try_parse_from(argv).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn test_queue_hold_parses() {
        match queue_command(&["hold", "alpha#7", "--after", "alpha#3"]) {
            QueueCommands::Hold {
                ticket,
                after,
                clear,
            } => {
                assert_eq!(ticket, "alpha#7");
                assert_eq!(after.as_deref(), Some("alpha#3"));
                assert!(!clear);
            }
            _ => panic!("expected hold"),
        }
        match queue_command(&["hold", "7", "--clear"]) {
            QueueCommands::Hold { after, clear, .. } => assert!(clear && after.is_none()),
            _ => panic!("expected hold"),
        }
        for bad in [
            &["hold", "7"][..],
            &["hold", "7", "--clear", "--after", "3"][..],
            &["hold", "--after", "3"][..],
        ] {
            let mut argv = vec!["conductor", "queue"];
            argv.extend_from_slice(bad);
            assert!(Cli::try_parse_from(argv).is_err(), "{bad:?}");
        }
    }
}
