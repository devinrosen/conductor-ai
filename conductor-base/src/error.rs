use runkon_flow::engine_error::EngineError;
use runkon_ops::OpError;
use runkon_pool::PoolError;
use thiserror::Error;

/// The message of [`ConductorError::AnsweredInSession`]: every interface gives this text.
pub const ANSWERED_IN_SESSION_MESSAGE: &str = "This is a Claude session's permission request: \
     answer it where the session runs. Dismiss it if the session no longer waits.";

/// The code interfaces give [`ConductorError::AnsweredInSession`] with: the API's `code`, and
/// the prefix of the MCP tool's error.
pub const ANSWERED_IN_SESSION_CODE: &str = "answered_in_session";

/// Structured data from a failed subprocess invocation.
///
/// Preserves the command string, exit code, and captured output so callers can
/// programmatically classify failures (transient vs permanent, auth vs network, etc.)
/// instead of parsing opaque error messages.
///
/// Part of: semantic-exit-code-convention@1.0.0, bounded-retry-with-escalation@1.0.0
#[derive(Debug, Clone)]
pub struct SubprocessFailure {
    pub command: String,
    pub exit_code: Option<i32>,
    pub stderr: String,
    pub stdout: String,
}

impl SubprocessFailure {
    /// Convenience constructor for call sites that only have a pre-formatted message
    /// (e.g. spawn failures where no Output is available).
    pub fn from_message(command: &str, message: String) -> Self {
        Self {
            command: command.to_string(),
            exit_code: None,
            stderr: message,
            stdout: String::new(),
        }
    }
}

impl std::fmt::Display for SubprocessFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if !self.stderr.is_empty() {
            write!(f, "{} failed: {}", self.command, self.stderr)
        } else if let Some(code) = self.exit_code {
            write!(f, "{} exited with code {}", self.command, code)
        } else {
            write!(f, "{} failed", self.command)
        }
    }
}

#[derive(Debug, Error)]
pub enum ConductorError {
    #[error("database error: {0}")]
    Database(#[from] rusqlite::Error),

    #[error("repo not found: {slug}")]
    RepoNotFound { slug: String },

    /// The name, or (with `remote`) the remote, is registered already, as the repo `repo_id`.
    #[error("{}", repo_already_exists_message(.slug, .remote.as_deref()))]
    RepoAlreadyExists {
        slug: String,
        repo_id: String,
        /// The remote that is registered, when the remote is what is taken (#4586); `None` when
        /// the name is.
        remote: Option<String>,
    },

    /// A removal of a repo that is in use (#4586). Nothing was changed.
    #[error("{}", .0.message())]
    RepoInUse(Box<crate::refusals::RepoInUse>),

    /// A worktree delete that was refused (#4827): it is in use, has unsaved work, or is
    /// removed already. Nothing was changed.
    #[error("{}", .0.message())]
    WorktreeDeleteRefused(Box<crate::refusals::WorktreeDeleteRefusal>),

    #[error("worktree not found: {slug}")]
    WorktreeNotFound { slug: String },

    #[error("worktree already exists: {slug}")]
    WorktreeAlreadyExists { slug: String },

    #[error("git error: {0}")]
    Git(SubprocessFailure),

    #[error("gh cli error: {0}")]
    GhCli(SubprocessFailure),

    #[error("config error: {0}")]
    Config(String),

    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    #[error("ticket sync error: {0}")]
    TicketSync(String),

    #[error("issue source already exists for repo '{repo_slug}' with type '{source_type}'")]
    IssueSourceAlreadyExists {
        repo_slug: String,
        source_type: String,
    },

    #[error("ticket not found: {id}")]
    TicketNotFound { id: String },

    #[error("agent error: {0}")]
    Agent(String),

    #[error("agent run not found: {id}")]
    AgentRunNotFound { id: String },

    #[error("feedback request not found: {id}")]
    FeedbackNotFound { id: String },

    #[error("feedback request {id} is not pending (current status: {status})")]
    FeedbackNotPending { id: String, status: String },

    /// An answer to a Claude session's permission request, which only the program the session
    /// runs in answers (#4802). Nothing was changed. The message is
    /// [`ANSWERED_IN_SESSION_MESSAGE`], and interfaces name it with [`ANSWERED_IN_SESSION_CODE`].
    #[error("{}", ANSWERED_IN_SESSION_MESSAGE)]
    AnsweredInSession { id: String },

    #[error("worktree already has a linked ticket")]
    TicketAlreadyLinked,

    #[error("workflow error: {0}")]
    Workflow(String),

    /// The log recorded for an ended script step no longer exists (#4306).
    #[error("workflow error: {0}")]
    ScriptLogGone(String),

    #[error("workflow cancelled")]
    WorkflowCancelled,

    #[error("workflow lease lost to another process")]
    WorkflowLeaseLost,

    #[error("workflow run not found: {id}")]
    WorkflowRunNotFound { id: String },

    #[error("gate plan unavailable: {reason}")]
    GatePlanUnavailable { reason: String },

    /// A gate answer that named no gate, or one that takes no answer any more (#3822).
    /// Nothing was written.
    #[error("{0}")]
    GateAnswerRefused(Box<crate::refusals::GateRefusal>),

    #[error("plan_path is outside the run's worktree and git dir: {path}")]
    PathNotAllowed { path: String },

    #[error("agent config error: {0}")]
    AgentConfig(String),

    #[error("schema error: {0}")]
    Schema(String),

    #[error("worktree already has an active workflow run (\"{name}\") — wait for it to finish or cancel it before starting another")]
    WorkflowRunAlreadyActive { name: String },

    #[error("invalid input: {0}")]
    InvalidInput(String),

    /// A dismissal of a run that has not ended (#4078). Nothing was written.
    #[error("{0}")]
    RunNotDismissable(String),

    #[error("unknown ticket source type: {0} (supported: github, jira)")]
    UnknownSourceType(String),

    /// The usage admission check refused to start a run (#3491). The message is
    /// the full refusal sentence, naming the numbers and `--force`.
    #[error("{}", .0.message)]
    UsageAdmissionRefused(Box<crate::refusals::AdmissionDecision>),

    /// A queue item can't be retried, or not in the way asked (#3848). Nothing was changed.
    #[error("{}", .0.message)]
    QueueRetryRefused(Box<crate::refusals::RetryRefusal>),

    /// A queue item's ticket can't be checked again (#4303). Nothing was changed.
    #[error("{}", .0.message)]
    QueueRecheckRefused(Box<crate::refusals::RecheckRefusal>),

    /// An agent's queue action that the watch mode, the repo's `[queue.agent]` or the rule that
    /// only a person takes it refused (#3999). Nothing was changed.
    #[error("{}", .0.message)]
    QueueAgentRefused(Box<crate::refusals::AgentRefusal>),

    /// `queue answer` refused the answer before posting it (#4519): the item isn't held as not
    /// ready, its ticket isn't a GitHub issue, or the text is empty. Nothing was posted or changed.
    #[error("{}", .0.message)]
    QueueAnswerRefused(Box<crate::refusals::AnswerRefusal>),

    /// `queue answer` posted the comment, then the sync or the recheck failed (#4519). The comment
    /// stays; the message says so and names the command to run next.
    #[error("{}", .0.message)]
    QueueAnswerUnfinished(Box<crate::refusals::AnswerUnfinished>),

    /// The server's service couldn't be installed, restarted or read (#4325).
    #[error("{0}")]
    Service(String),

    #[error("notification error: {0}")]
    Notification(String),

    /// A post to a public (or unknown-visibility) repo whose text names a private registered
    /// repo (#4176). The message names each match. Nothing was posted.
    #[error("{}", .0.message())]
    PrivateNamesInText(Box<crate::private_names::PrivateNamesRefusal>),

    /// An agent of a run asked for an issue in a repo that doesn't allow agent issues (#4735).
    /// Nothing was posted.
    #[error("agents may not create issues in {repo}. Don't create it another way: put what you wanted to file in your result. The owner can allow it with `conductor repo allow-agent-issues {repo}`.")]
    AgentIssuesNotAllowed { repo: String },

    /// Another conductor server (`conductor server remote`) didn't answer in time, or what
    /// answered isn't conductor (#4809). The message is the whole sentence.
    #[error("{0}")]
    RemoteUnavailable(String),

    /// Another conductor server refused the key stored for it (#4809). The message is the whole
    /// sentence and never has the key.
    #[error("{0}")]
    RemoteKeyRefused(String),
}

/// The text of [`ConductorError::RepoAlreadyExists`].
fn repo_already_exists_message(slug: &str, remote: Option<&str>) -> String {
    match remote {
        None => format!("repo already exists: {slug}"),
        Some(remote) => format!("{remote} is already registered as {slug}"),
    }
}

impl From<runkon_runtimes::RuntimeError> for ConductorError {
    fn from(err: runkon_runtimes::RuntimeError) -> Self {
        match err {
            runkon_runtimes::RuntimeError::InvalidInput(msg) => Self::InvalidInput(msg),
            runkon_runtimes::RuntimeError::Config(msg) => Self::Config(msg),
            runkon_runtimes::RuntimeError::Agent(msg) => Self::Agent(msg),
            runkon_runtimes::RuntimeError::Workflow(msg) => Self::Workflow(msg),
        }
    }
}

/// The conversion of a runkon store's error: a newer schema is a [`ConductorError::Schema`], as
/// conductor's own is, and a backend failure keeps its cause, which its message leaves out.
macro_rules! from_runkon_store_error {
    ($krate:ident, $error:ident) => {
        impl From<$krate::$error> for ConductorError {
            fn from(err: $krate::$error) -> Self {
                match &err {
                    $krate::$error::NewerSchema { .. } => Self::Schema(err.to_string()),
                    $krate::$error::Backend {
                        source: Some(source),
                        ..
                    } => Self::Workflow(format!("{err}: {source}")),
                    _ => Self::Workflow(err.to_string()),
                }
            }
        }
    };
}

from_runkon_store_error!(runkon_queue, QueueError);
from_runkon_store_error!(runkon_pool, PoolError);

/// A refusal is the caller's to fix, and a failure keeps the store's own error.
impl From<OpError> for ConductorError {
    fn from(error: OpError) -> Self {
        match error {
            OpError::Refused(refusal) => Self::InvalidInput(refusal.message),
            OpError::Failed(source) => match source.downcast::<PoolError>() {
                Ok(source) => (*source).into(),
                Err(source) => Self::Workflow(source.to_string()),
            },
            other => Self::Workflow(other.to_string()),
        }
    }
}

impl From<runkon_stats::StatsError> for ConductorError {
    fn from(err: runkon_stats::StatsError) -> Self {
        Self::Workflow(err.to_string())
    }
}

/// Convert `ConductorError` to `EngineError`, preserving the cancellation
/// signal: `WorkflowCancelled` maps to `Cancelled`, all other errors to
/// `Workflow`.  Centralising this avoids the special-case match being
/// copy-pasted at every `map_err` site.
impl From<ConductorError> for EngineError {
    fn from(e: ConductorError) -> Self {
        match e {
            ConductorError::WorkflowCancelled => EngineError::Cancelled(
                runkon_flow::cancellation_reason::CancellationReason::UserRequested(None),
            ),
            ConductorError::WorkflowLeaseLost => EngineError::Cancelled(
                runkon_flow::cancellation_reason::CancellationReason::LeaseLost,
            ),
            other => EngineError::Workflow(other.to_string()),
        }
    }
}

impl ConductorError {
    /// The message of a failed lookup, without the prefix that a `TicketSync` error adds.
    pub fn into_lookup_message(self) -> String {
        match self {
            ConductorError::TicketSync(message) => message,
            other => other.to_string(),
        }
    }

    /// Semantic exit code for this error.
    ///
    /// Ranges:
    ///   0      = success
    ///   1      = unspecified / anyhow fallthrough
    ///   10-19  = infrastructure (DB, I/O)
    ///   20-29  = user input / entity-not-found errors
    ///   30-39  = subprocess / external tool failures (33 = entity state / precondition error,
    ///            35 = an agent's issue in a repo that doesn't allow them; the command exits 1, so
    ///            no process returns it; 36 = another conductor server didn't answer, 37 = it
    ///            refused the key, 38 = a repo in use can't be removed, 39 = a worktree delete
    ///            was refused)
    ///   40-49  = configuration errors (43 = unknown/invalid config value type)
    ///   50-59  = agent subsystem
    ///   60-69  = workflow subsystem
    ///   70-79  = notifications, refusals and partial outcomes of their own (75 = `queue answer`
    ///            refused, 76 = `queue answer` posted its comment but didn't finish, 77 = a
    ///            long-running process's database is gone, [`crate::db_base::DATABASE_GONE_EXIT_CODE`],
    ///            which no error returns)
    ///
    /// Codes 53 and 55-58 (#3795) and 63-64 (#3805) belonged to errors that were removed.
    /// Don't reuse them.
    ///
    /// Part of: semantic-exit-code-convention@1.0.0
    pub fn exit_code(&self) -> i32 {
        match self {
            Self::Database(_) => 10,
            Self::Io(_) => 11,
            Self::RepoNotFound { .. } => 20,
            Self::RepoAlreadyExists { .. } => 21,
            Self::WorktreeNotFound { .. } => 22,
            Self::WorktreeAlreadyExists { .. } => 23,
            Self::IssueSourceAlreadyExists { .. } => 24,
            Self::TicketNotFound { .. } => 25,
            Self::TicketAlreadyLinked => 26,
            Self::InvalidInput(_) => 27,
            Self::QueueRetryRefused(_) => 28,
            Self::PrivateNamesInText(_) => 29,
            Self::Git(_) => 30,
            Self::GhCli(_) => 31,
            Self::TicketSync(_) => 32,
            Self::QueueRecheckRefused(_) => 33,
            Self::Service(_) => 34,
            Self::AgentIssuesNotAllowed { .. } => 35,
            Self::RemoteUnavailable(_) => 36,
            Self::RemoteKeyRefused(_) => 37,
            Self::RepoInUse(_) => 38,
            Self::WorktreeDeleteRefused(_) => 39,
            Self::Config(_) => 40,
            Self::AgentConfig(_) => 41,
            Self::Schema(_) => 42,
            Self::Agent(_) => 50,
            Self::FeedbackNotPending { .. } => 51,
            Self::AgentRunNotFound { .. } => 52,
            Self::FeedbackNotFound { .. } => 54,
            Self::AnsweredInSession { .. } => 59,
            Self::Workflow(_) => 60,
            Self::WorkflowCancelled => 65,
            Self::WorkflowLeaseLost => 68,
            Self::WorkflowRunAlreadyActive { .. } => 61,
            Self::WorkflowRunNotFound { .. } => 62,
            Self::PathNotAllowed { .. } => 66,
            Self::GatePlanUnavailable { .. } => 67,
            Self::GateAnswerRefused(_) => 69,
            Self::UnknownSourceType(_) => 43,
            Self::Notification(_) => 70,
            Self::UsageAdmissionRefused(_) => 71,
            Self::RunNotDismissable(_) => 72,
            Self::ScriptLogGone(_) => 73,
            Self::QueueAgentRefused(_) => 74,
            Self::QueueAnswerRefused(_) => 75,
            Self::QueueAnswerUnfinished(_) => 76,
        }
    }
}

pub type Result<T> = std::result::Result<T, ConductorError>;

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn all_variants() -> Vec<ConductorError> {
        vec![
            ConductorError::Database(rusqlite::Error::InvalidQuery),
            ConductorError::Io(std::io::Error::other("io")),
            ConductorError::RepoNotFound { slug: "r".into() },
            ConductorError::RepoAlreadyExists {
                slug: "r".into(),
                repo_id: "id".into(),
                remote: None,
            },
            ConductorError::RepoInUse(Box::new(crate::refusals::RepoInUse {
                slug: "r".into(),
                blockers: vec![],
            })),
            ConductorError::WorktreeDeleteRefused(Box::new(
                crate::refusals::WorktreeDeleteRefusal {
                    reason: crate::refusals::WorktreeDeleteRefusalReason::AlreadyRemoved,
                    slug: "w".into(),
                    status: "merged".into(),
                    removal: None,
                },
            )),
            ConductorError::WorktreeNotFound { slug: "w".into() },
            ConductorError::WorktreeAlreadyExists { slug: "w".into() },
            ConductorError::IssueSourceAlreadyExists {
                repo_slug: "r".into(),
                source_type: "github".into(),
            },
            ConductorError::TicketNotFound { id: "t".into() },
            ConductorError::TicketAlreadyLinked,
            ConductorError::InvalidInput("bad".into()),
            ConductorError::RunNotDismissable("live".into()),
            ConductorError::QueueRetryRefused(Box::new(crate::refusals::RetryRefusal {
                reason: crate::refusals::RetryRefusalReason::NotFailed,
                message: "refused".into(),
            })),
            ConductorError::QueueRecheckRefused(Box::new(crate::refusals::RecheckRefusal {
                reason: crate::refusals::RecheckRefusalReason::Started,
                message: "refused".into(),
            })),
            ConductorError::Git(SubprocessFailure::from_message("git", "err".into())),
            ConductorError::GhCli(SubprocessFailure::from_message("gh", "err".into())),
            ConductorError::TicketSync("sync".into()),
            ConductorError::Service("service".into()),
            ConductorError::Config("cfg".into()),
            ConductorError::AgentConfig("acfg".into()),
            ConductorError::Schema("schema".into()),
            ConductorError::Agent("agent".into()),
            ConductorError::AgentRunNotFound { id: "id".into() },
            ConductorError::FeedbackNotFound { id: "id".into() },
            ConductorError::FeedbackNotPending {
                id: "id".into(),
                status: "done".into(),
            },
            ConductorError::AnsweredInSession { id: "id".into() },
            ConductorError::Workflow("wf".into()),
            ConductorError::ScriptLogGone("gone".into()),
            ConductorError::WorkflowCancelled,
            ConductorError::WorkflowLeaseLost,
            ConductorError::WorkflowRunAlreadyActive { name: "wf".into() },
            ConductorError::WorkflowRunNotFound { id: "id".into() },
            ConductorError::PathNotAllowed { path: "p".into() },
            ConductorError::GateAnswerRefused(Box::new(crate::refusals::GateRefusal {
                reason: crate::refusals::GateRefusalReason::StepIdMissing,
                waiting_gates: vec![],
            })),
            ConductorError::UnknownSourceType("jira".into()),
            ConductorError::Notification("notif".into()),
            ConductorError::QueueAgentRefused(Box::new(crate::refusals::AgentRefusal {
                action: "queue retry".into(),
                key: "retry".into(),
                mode: "off".into(),
                by: crate::refusals::RefusedBy::Mode,
                repo: None,
                message: "refused".into(),
            })),
            ConductorError::QueueAnswerRefused(Box::new(crate::refusals::AnswerRefusal {
                reason: crate::refusals::AnswerRefusalReason::NotHeld,
                message: "refused".into(),
            })),
            ConductorError::QueueAnswerUnfinished(Box::new(crate::refusals::AnswerUnfinished {
                comment_url: None,
                failed: crate::refusals::AnswerStep::Sync,
                next: "conductor queue recheck alpha#1".into(),
                message: "posted".into(),
            })),
            ConductorError::PrivateNamesInText(Box::new(
                crate::private_names::PrivateNamesRefusal {
                    target: "o/r".into(),
                    matches: vec![],
                    visibility_unknown: false,
                },
            )),
            ConductorError::AgentIssuesNotAllowed { repo: "r".into() },
            ConductorError::RemoteUnavailable("no answer".into()),
            ConductorError::RemoteKeyRefused("refused".into()),
        ]
    }

    #[test]
    fn exit_codes_are_unique() {
        let mut seen: HashMap<i32, String> = HashMap::new();
        for variant in all_variants() {
            let code = variant.exit_code();
            let name = format!("{:?}", variant);
            if let Some(existing) = seen.get(&code) {
                panic!("duplicate exit code {}: {} and {}", code, existing, name);
            }
            seen.insert(code, name);
        }
    }

    #[test]
    fn retired_exit_codes_are_not_reused() {
        for variant in all_variants() {
            let code = variant.exit_code();
            assert!(
                !matches!(code, 53 | 55..=58 | 63..=64),
                "{variant:?} reuses retired exit code {code}"
            );
        }
    }

    /// 77 is the code a long-running process ends with when its database is gone (#4701). It
    /// isn't an error, so no variant may return it.
    #[test]
    fn no_error_takes_the_exit_code_of_a_database_that_is_gone() {
        assert_eq!(crate::db::DATABASE_GONE_EXIT_CODE, 77);
        for variant in all_variants() {
            assert_ne!(
                variant.exit_code(),
                crate::db::DATABASE_GONE_EXIT_CODE,
                "{variant:?} takes the exit code of a database that is gone"
            );
        }
    }

    #[test]
    fn another_servers_errors_have_their_codes_and_only_their_own_words() {
        let off = ConductorError::RemoteUnavailable("studio didn't answer".into());
        assert_eq!(off.exit_code(), 36);
        assert_eq!(off.to_string(), "studio didn't answer");
        let refused = ConductorError::RemoteKeyRefused("studio refused the key".into());
        assert_eq!(refused.exit_code(), 37);
        assert_eq!(refused.to_string(), "studio refused the key");
    }

    #[test]
    fn a_taken_name_keeps_its_text_and_a_taken_remote_names_the_repo() {
        let name = ConductorError::RepoAlreadyExists {
            slug: "my-app".into(),
            repo_id: "r1".into(),
            remote: None,
        };
        assert_eq!(name.to_string(), "repo already exists: my-app");
        let remote = ConductorError::RepoAlreadyExists {
            slug: "my-app".into(),
            repo_id: "r1".into(),
            remote: Some("https://github.com/acme/my-app".into()),
        };
        assert_eq!(
            remote.to_string(),
            "https://github.com/acme/my-app is already registered as my-app"
        );
        assert_eq!(remote.exit_code(), 21);
    }

    #[test]
    fn invalid_input_and_unknown_source_type_have_distinct_exit_codes() {
        let invalid_input = ConductorError::InvalidInput("x".into()).exit_code();
        let unknown_source = ConductorError::UnknownSourceType("x".into()).exit_code();
        assert_ne!(
            invalid_input, unknown_source,
            "InvalidInput (exit {}) and UnknownSourceType (exit {}) must have distinct exit codes",
            invalid_input, unknown_source
        );
        assert_eq!(invalid_input, 27);
        assert_eq!(unknown_source, 43);
    }
}
