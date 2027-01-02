use conductor_core::milestones::ReleasedMilestone;
use conductor_core::workflow::StepProgress;
use serde::Serialize;
use tokio::sync::broadcast;

/// Event types that flow through SSE to connected clients.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "event", content = "data")]
pub enum ConductorEvent {
    #[serde(rename = "feedback_requested")]
    FeedbackRequested {
        run_id: String,
        worktree_id: String,
        feedback_id: String,
        /// The person request's kind: `question`, or `permission` for a Claude session's
        /// permission request, which only the session answers.
        kind: String,
    },
    #[serde(rename = "feedback_submitted")]
    FeedbackSubmitted {
        run_id: String,
        worktree_id: String,
        feedback_id: String,
    },
    #[serde(rename = "workflow_run_status_changed")]
    WorkflowRunStatusChanged {
        run_id: String,
        worktree_id: Option<String>,
        status: String,
        /// The milestone the run releases, as the run's `releases_milestone` has it (#4716):
        /// `null` for every run but a top-level `release` run of a repo's open milestone.
        releases_milestone: Option<ReleasedMilestone>,
    },
    #[serde(rename = "workflow_step_status_changed")]
    WorkflowStepStatusChanged {
        run_id: String,
        step_id: String,
        status: String,
    },
    /// A running script step reported other progress (#4123), at most once every 2 seconds for a
    /// step.
    #[serde(rename = "workflow_step_progress")]
    WorkflowStepProgress {
        run_id: String,
        step_id: String,
        step_name: String,
        progress: StepProgress,
        last_output_at: Option<String>,
    },
    #[serde(rename = "workflow_gate_waiting")]
    WorkflowGateWaiting {
        run_id: String,
        step_id: String,
        /// The person request's kind, such as `merge_sign_off`; `None` for a gate that waits
        /// on a resource (`pr_checks`, `quality_gate`), where nobody is asked.
        kind: Option<String>,
    },
    #[serde(rename = "agent_step")]
    AgentStep {
        #[serde(rename = "agentRunId")]
        agent_run_id: String,
        description: String,
        #[serde(rename = "stepIndex", skip_serializing_if = "Option::is_none")]
        step_index: Option<i64>,
    },
    /// The queue runner's state or an unfinished item changed: fetch `/api/queue` again.
    #[serde(rename = "queue_changed")]
    QueueChanged {},
    /// A pool's size, holders or waiters changed, or which workflows use which pool: fetch
    /// `/api/pools` and `/api/pool-assignments` again.
    #[serde(rename = "pools_changed")]
    PoolsChanged {},
    /// A sync found other milestones, tickets or blockers in a repo, or its error changed: fetch
    /// `/api/milestones` again.
    #[serde(rename = "milestones_changed")]
    MilestonesChanged {},
    /// An idle spell began or ended (#4044): fetch `/api/idle` again. Not sent when only the
    /// reason changes inside a spell.
    #[serde(rename = "idle_changed")]
    IdleChanged {},
    /// A repo was added or removed, or what `GET /api/repos/adding` lists changed (#4586): fetch
    /// `/api/repos` and `/api/repos/adding` again.
    #[serde(rename = "repos_changed")]
    ReposChanged {},
    /// A worktree was created, deleted or cleaned up, by this server or another process (#4827):
    /// fetch the worktree list again.
    #[serde(rename = "worktrees_changed")]
    WorktreesChanged {},
}

impl ConductorEvent {
    /// The SSE event name used as the `event:` field.
    pub fn event_name(&self) -> &'static str {
        match self {
            Self::FeedbackRequested { .. } => "feedback_requested",
            Self::FeedbackSubmitted { .. } => "feedback_submitted",
            Self::WorkflowRunStatusChanged { .. } => "workflow_run_status_changed",
            Self::WorkflowStepStatusChanged { .. } => "workflow_step_status_changed",
            Self::WorkflowStepProgress { .. } => "workflow_step_progress",
            Self::WorkflowGateWaiting { .. } => "workflow_gate_waiting",
            Self::AgentStep { .. } => "agent_step",
            Self::QueueChanged {} => "queue_changed",
            Self::PoolsChanged {} => "pools_changed",
            Self::MilestonesChanged {} => "milestones_changed",
            Self::IdleChanged {} => "idle_changed",
            Self::ReposChanged {} => "repos_changed",
            Self::WorktreesChanged {} => "worktrees_changed",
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

    fn gate_waiting() -> ConductorEvent {
        ConductorEvent::WorkflowGateWaiting {
            run_id: "r1".into(),
            step_id: "s1".into(),
            kind: Some("gate".into()),
        }
    }

    #[test]
    fn emit_with_no_subscribers_does_not_panic() {
        let bus = EventBus::new(16);
        bus.emit(gate_waiting());
    }

    #[tokio::test]
    async fn subscriber_receives_events() {
        let bus = EventBus::new(16);
        let mut rx = bus.subscribe();
        bus.emit(gate_waiting());
        let event = rx.recv().await.unwrap();
        assert_eq!(event.event_name(), "workflow_gate_waiting");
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
                    kind: "question".into(),
                },
                json!({"run_id": "r", "worktree_id": "w", "feedback_id": "f", "kind": "question"}),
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
                    releases_milestone: None,
                },
                json!({
                    "run_id": "r", "worktree_id": null, "status": "running",
                    "releases_milestone": null,
                }),
            ),
            (
                ConductorEvent::WorkflowRunStatusChanged {
                    run_id: "r".into(),
                    worktree_id: None,
                    status: "running".into(),
                    releases_milestone: Some(ReleasedMilestone {
                        repo: "app".into(),
                        number: 28,
                        title: "1.19.1".into(),
                    }),
                },
                json!({
                    "run_id": "r", "worktree_id": null, "status": "running",
                    "releases_milestone": {"repo": "app", "number": 28, "title": "1.19.1"},
                }),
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
                ConductorEvent::WorkflowStepProgress {
                    run_id: "r".into(),
                    step_id: "s".into(),
                    step_name: "verify".into(),
                    progress: StepProgress {
                        doing: "UI tests".into(),
                        done: Some(43),
                        total: Some(74),
                    },
                    last_output_at: Some("2026-12-23T12:00:00Z".into()),
                },
                json!({
                    "run_id": "r",
                    "step_id": "s",
                    "step_name": "verify",
                    "progress": {"doing": "UI tests", "done": 43, "total": 74},
                    "last_output_at": "2026-12-23T12:00:00Z",
                }),
            ),
            (
                ConductorEvent::WorkflowGateWaiting {
                    run_id: "r".into(),
                    step_id: "s".into(),
                    kind: Some("merge_sign_off".into()),
                },
                json!({"run_id": "r", "step_id": "s", "kind": "merge_sign_off"}),
            ),
            (
                ConductorEvent::WorkflowGateWaiting {
                    run_id: "r".into(),
                    step_id: "s".into(),
                    kind: None,
                },
                json!({"run_id": "r", "step_id": "s", "kind": null}),
            ),
            (
                ConductorEvent::AgentStep {
                    agent_run_id: "a".into(),
                    description: "d".into(),
                    step_index: Some(3),
                },
                json!({"agentRunId": "a", "description": "d", "stepIndex": 3}),
            ),
            (ConductorEvent::QueueChanged {}, json!({})),
            (ConductorEvent::PoolsChanged {}, json!({})),
            (ConductorEvent::MilestonesChanged {}, json!({})),
            (ConductorEvent::IdleChanged {}, json!({})),
            (ConductorEvent::ReposChanged {}, json!({})),
            (ConductorEvent::WorktreesChanged {}, json!({})),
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
                ConductorEvent::FeedbackRequested {
                    run_id: "".into(),
                    worktree_id: "".into(),
                    feedback_id: "".into(),
                    kind: "".into(),
                },
                "feedback_requested",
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
                ConductorEvent::WorkflowRunStatusChanged {
                    run_id: "".into(),
                    worktree_id: None,
                    status: "".into(),
                    releases_milestone: None,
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
                ConductorEvent::WorkflowStepProgress {
                    run_id: "".into(),
                    step_id: "".into(),
                    step_name: "".into(),
                    progress: StepProgress::default(),
                    last_output_at: None,
                },
                "workflow_step_progress",
            ),
            (
                ConductorEvent::WorkflowGateWaiting {
                    run_id: "".into(),
                    step_id: "".into(),
                    kind: None,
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
            (ConductorEvent::QueueChanged {}, "queue_changed"),
            (ConductorEvent::PoolsChanged {}, "pools_changed"),
            (ConductorEvent::MilestonesChanged {}, "milestones_changed"),
            (ConductorEvent::IdleChanged {}, "idle_changed"),
            (ConductorEvent::ReposChanged {}, "repos_changed"),
            (ConductorEvent::WorktreesChanged {}, "worktrees_changed"),
        ];
        for (event, expected) in cases {
            assert_eq!(event.event_name(), expected);
        }
    }
}
