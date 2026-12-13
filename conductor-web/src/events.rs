use serde::Serialize;
use tokio::sync::broadcast;

/// Event types that flow through SSE to connected clients.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "event", content = "data")]
pub enum ConductorEvent {
    #[serde(rename = "repo_registered")]
    RepoRegistered { id: String },
    #[serde(rename = "repo_unregistered")]
    RepoUnregistered { id: String },
    #[serde(rename = "worktree_created")]
    WorktreeCreated { id: String, repo_id: String },
    #[serde(rename = "worktree_deleted")]
    WorktreeDeleted { id: String, repo_id: String },
    #[serde(rename = "tickets_synced")]
    TicketsSynced { repo_id: String },
    #[serde(rename = "agent_started")]
    AgentStarted { run_id: String, worktree_id: String },
    #[serde(rename = "agent_stopped")]
    AgentStopped { run_id: String, worktree_id: String },
    #[serde(rename = "repo_agent_started")]
    RepoAgentStarted { run_id: String, repo_id: String },
    #[serde(rename = "repo_agent_stopped")]
    RepoAgentStopped { run_id: String, repo_id: String },
    #[serde(rename = "agent_restarted")]
    AgentRestarted {
        run_id: String,
        old_run_id: String,
        worktree_id: String,
    },
    #[serde(rename = "agent_event")]
    AgentEvent { run_id: String, worktree_id: String },
    #[serde(rename = "feedback_requested")]
    FeedbackRequested {
        run_id: String,
        worktree_id: String,
        feedback_id: String,
    },
    /// An interactive session has been idle past `[notifications.session_idle] delay_secs`.
    /// Emitted only when `web_push = true`; drives Web Push.
    #[serde(rename = "session_idle")]
    SessionIdle {
        run_id: String,
        worktree_id: String,
        worktree_slug: String,
        last_message_preview: String,
        background_tasks: i64,
    },
    #[serde(rename = "feedback_submitted")]
    FeedbackSubmitted {
        run_id: String,
        worktree_id: String,
        feedback_id: String,
    },
    #[serde(rename = "issue_sources_changed")]
    IssueSourcesChanged { repo_id: String },
    #[serde(rename = "workflow_run_status_changed")]
    WorkflowRunStatusChanged {
        run_id: String,
        worktree_id: Option<String>,
        status: String,
    },
    #[serde(rename = "workflow_step_status_changed")]
    WorkflowStepStatusChanged {
        run_id: String,
        step_id: String,
        status: String,
    },
    #[serde(rename = "workflow_gate_waiting")]
    WorkflowGateWaiting { run_id: String, step_id: String },
    #[serde(rename = "agent_step")]
    AgentStep {
        #[serde(rename = "agentRunId")]
        agent_run_id: String,
        description: String,
        #[serde(rename = "stepIndex", skip_serializing_if = "Option::is_none")]
        step_index: Option<i64>,
    },
    #[serde(rename = "agent_live_event")]
    AgentLiveEvent {
        run_id: String,
        worktree_id: Option<String>,
        kind: String,
        summary: String,
    },
}

impl ConductorEvent {
    /// The SSE event name used as the `event:` field.
    pub fn event_name(&self) -> &'static str {
        match self {
            Self::RepoRegistered { .. } => "repo_registered",
            Self::RepoUnregistered { .. } => "repo_unregistered",
            Self::WorktreeCreated { .. } => "worktree_created",
            Self::WorktreeDeleted { .. } => "worktree_deleted",
            Self::TicketsSynced { .. } => "tickets_synced",
            Self::AgentStarted { .. } => "agent_started",
            Self::AgentStopped { .. } => "agent_stopped",
            Self::RepoAgentStarted { .. } => "repo_agent_started",
            Self::RepoAgentStopped { .. } => "repo_agent_stopped",
            Self::AgentRestarted { .. } => "agent_restarted",
            Self::AgentEvent { .. } => "agent_event",
            Self::FeedbackRequested { .. } => "feedback_requested",
            Self::SessionIdle { .. } => "session_idle",
            Self::FeedbackSubmitted { .. } => "feedback_submitted",
            Self::IssueSourcesChanged { .. } => "issue_sources_changed",
            Self::WorkflowRunStatusChanged { .. } => "workflow_run_status_changed",
            Self::WorkflowStepStatusChanged { .. } => "workflow_step_status_changed",
            Self::WorkflowGateWaiting { .. } => "workflow_gate_waiting",
            Self::AgentStep { .. } => "agent_step",
            Self::AgentLiveEvent { .. } => "agent_live_event",
        }
    }
}

/// Fan-out event bus built on `tokio::sync::broadcast`.
#[derive(Clone)]
pub struct EventBus {
    tx: broadcast::Sender<ConductorEvent>,
}

impl EventBus {
    /// Create a new EventBus with the given channel buffer capacity.
    pub fn new(capacity: usize) -> Self {
        let (tx, _) = broadcast::channel(capacity);
        Self { tx }
    }

    /// Emit an event to all subscribers. Silently ignores "no receivers" errors
    /// (which occur when no SSE clients are connected).
    pub fn emit(&self, event: ConductorEvent) {
        let _ = self.tx.send(event);
    }

    /// Subscribe to the event stream.
    pub fn subscribe(&self) -> broadcast::Receiver<ConductorEvent> {
        self.tx.subscribe()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn emit_with_no_subscribers_does_not_panic() {
        let bus = EventBus::new(16);
        bus.emit(ConductorEvent::RepoRegistered { id: "test".into() });
    }

    #[tokio::test]
    async fn subscriber_receives_events() {
        let bus = EventBus::new(16);
        let mut rx = bus.subscribe();
        bus.emit(ConductorEvent::RepoRegistered { id: "abc".into() });
        let event = rx.recv().await.unwrap();
        assert_eq!(event.event_name(), "repo_registered");
    }

    #[test]
    fn event_serializes_to_expected_json() {
        let event = ConductorEvent::WorktreeCreated {
            id: "wt1".into(),
            repo_id: "r1".into(),
        };
        let json = serde_json::to_string(&event).unwrap();
        assert!(json.contains("\"event\":\"worktree_created\""));
        assert!(json.contains("\"id\":\"wt1\""));
        assert!(json.contains("\"repo_id\":\"r1\""));
    }

    /// The exact JSON of the events the iPhone app decodes, and their siblings (#3805).
    #[test]
    fn kept_events_serialize_exactly() {
        use serde_json::json;
        for (event, data) in [
            (
                ConductorEvent::FeedbackRequested {
                    run_id: "r".into(),
                    worktree_id: "w".into(),
                    feedback_id: "f".into(),
                },
                json!({"run_id": "r", "worktree_id": "w", "feedback_id": "f"}),
            ),
            (
                ConductorEvent::FeedbackSubmitted {
                    run_id: "r".into(),
                    worktree_id: "w".into(),
                    feedback_id: "f".into(),
                },
                json!({"run_id": "r", "worktree_id": "w", "feedback_id": "f"}),
            ),
            (
                ConductorEvent::WorkflowRunStatusChanged {
                    run_id: "r".into(),
                    worktree_id: None,
                    status: "running".into(),
                },
                json!({"run_id": "r", "worktree_id": null, "status": "running"}),
            ),
            (
                ConductorEvent::WorkflowStepStatusChanged {
                    run_id: "r".into(),
                    step_id: "s".into(),
                    status: "failed".into(),
                },
                json!({"run_id": "r", "step_id": "s", "status": "failed"}),
            ),
            (
                ConductorEvent::WorkflowGateWaiting {
                    run_id: "r".into(),
                    step_id: "s".into(),
                },
                json!({"run_id": "r", "step_id": "s"}),
            ),
            (
                ConductorEvent::AgentStep {
                    agent_run_id: "a".into(),
                    description: "d".into(),
                    step_index: Some(3),
                },
                json!({"agentRunId": "a", "description": "d", "stepIndex": 3}),
            ),
        ] {
            assert_eq!(
                serde_json::to_value(&event).unwrap(),
                json!({"event": event.event_name(), "data": data})
            );
        }
    }

    #[test]
    fn event_name_matches_all_variants() {
        let cases: Vec<(ConductorEvent, &str)> = vec![
            (
                ConductorEvent::RepoRegistered { id: "".into() },
                "repo_registered",
            ),
            (
                ConductorEvent::RepoUnregistered { id: "".into() },
                "repo_unregistered",
            ),
            (
                ConductorEvent::WorktreeCreated {
                    id: "".into(),
                    repo_id: "".into(),
                },
                "worktree_created",
            ),
            (
                ConductorEvent::WorktreeDeleted {
                    id: "".into(),
                    repo_id: "".into(),
                },
                "worktree_deleted",
            ),
            (
                ConductorEvent::TicketsSynced { repo_id: "".into() },
                "tickets_synced",
            ),
            (
                ConductorEvent::AgentStarted {
                    run_id: "".into(),
                    worktree_id: "".into(),
                },
                "agent_started",
            ),
            (
                ConductorEvent::AgentStopped {
                    run_id: "".into(),
                    worktree_id: "".into(),
                },
                "agent_stopped",
            ),
            (
                ConductorEvent::RepoAgentStarted {
                    run_id: "".into(),
                    repo_id: "".into(),
                },
                "repo_agent_started",
            ),
            (
                ConductorEvent::RepoAgentStopped {
                    run_id: "".into(),
                    repo_id: "".into(),
                },
                "repo_agent_stopped",
            ),
            (
                ConductorEvent::AgentRestarted {
                    run_id: "".into(),
                    old_run_id: "".into(),
                    worktree_id: "".into(),
                },
                "agent_restarted",
            ),
            (
                ConductorEvent::AgentEvent {
                    run_id: "".into(),
                    worktree_id: "".into(),
                },
                "agent_event",
            ),
            (
                ConductorEvent::FeedbackRequested {
                    run_id: "".into(),
                    worktree_id: "".into(),
                    feedback_id: "".into(),
                },
                "feedback_requested",
            ),
            (
                ConductorEvent::SessionIdle {
                    run_id: "".into(),
                    worktree_id: "".into(),
                    worktree_slug: "".into(),
                    last_message_preview: "".into(),
                    background_tasks: 0,
                },
                "session_idle",
            ),
            (
                ConductorEvent::FeedbackSubmitted {
                    run_id: "".into(),
                    worktree_id: "".into(),
                    feedback_id: "".into(),
                },
                "feedback_submitted",
            ),
            (
                ConductorEvent::IssueSourcesChanged { repo_id: "".into() },
                "issue_sources_changed",
            ),
            (
                ConductorEvent::WorkflowRunStatusChanged {
                    run_id: "".into(),
                    worktree_id: None,
                    status: "".into(),
                },
                "workflow_run_status_changed",
            ),
            (
                ConductorEvent::WorkflowStepStatusChanged {
                    run_id: "".into(),
                    step_id: "".into(),
                    status: "".into(),
                },
                "workflow_step_status_changed",
            ),
            (
                ConductorEvent::WorkflowGateWaiting {
                    run_id: "".into(),
                    step_id: "".into(),
                },
                "workflow_gate_waiting",
            ),
            (
                ConductorEvent::AgentStep {
                    agent_run_id: "".into(),
                    description: "".into(),
                    step_index: None,
                },
                "agent_step",
            ),
            (
                ConductorEvent::AgentLiveEvent {
                    run_id: "".into(),
                    worktree_id: None,
                    kind: "".into(),
                    summary: "".into(),
                },
                "agent_live_event",
            ),
        ];
        for (event, expected) in cases {
            assert_eq!(event.event_name(), expected);
        }
    }
}
