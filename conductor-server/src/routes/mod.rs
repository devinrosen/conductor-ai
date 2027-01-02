pub mod agents;
pub mod caller;
pub mod events;
pub mod health;
pub mod idle;
pub mod milestones;
pub mod needs_you;
pub(crate) mod paging;
pub mod push;
pub mod queue;
pub mod repos;
pub mod tickets;
pub mod workflows;
pub mod worktrees;

use crate::error::ApiError;
use crate::state::AppState;
use axum::routing::{delete, get, post};
use axum::Router;
use conductor_core::error::ConductorError;
use conductor_core::server_keys::Access;
use std::net::SocketAddr;

/// Reject a request whose peer isn't on this machine, on a server without a key. A caller with a
/// key in use (`Some(Access::Key(_))`) passes from any machine. `action` starts the error message.
pub(crate) fn ensure_local_without_key(
    caller: Option<&Access>,
    peer: SocketAddr,
    action: &str,
) -> Result<(), ApiError> {
    if matches!(caller, Some(Access::Key(_))) || peer.ip().is_loopback() {
        return Ok(());
    }
    Err(ApiError::Core(ConductorError::InvalidInput(format!(
        "{action} is only permitted from localhost"
    ))))
}

/// The routes for the iPhone app, plus `/health`, without those of the pools, which are runkon's
/// ([`crate::pools::router`]) or have their rules ([`crate::pool_assignments::router`]), and
/// those of the queue but its report, which are runkon's too or have the queue's rules
/// ([`crate::queue_routes::router`]), as `POST /api/tickets/sync` ([`tickets::router`]) has. A new
/// route also needs an entry in `openapi.rs` and in `KEPT_ROUTES` in `tests/all/api_tests.rs`. After any change to a route, its
/// parameters or its responses, run `cargo run --bin gen-api-docs` and commit `docs/api/`.
pub fn api_router() -> Router<AppState> {
    Router::new()
        // Health check
        .route("/health", get(health::health))
        // SSE event stream
        .route("/api/events", get(events::event_stream))
        // Who is calling: the key and its role, or a server without a key
        .route("/api/caller", get(caller::get_caller))
        // Repos: listing, adding and removing them (#4586)
        .route("/api/repos", get(repos::list_repos).post(repos::add_repo))
        .route("/api/repos/adding", get(repos::list_adding))
        .route("/api/repos/{id}", delete(repos::remove_repo))
        .route("/api/repos/{id}/removal", get(repos::get_removal))
        // The GitHub repos that can be added, as `gh` on this machine sees them
        .route("/api/github/owners", get(repos::github_owners))
        .route("/api/github/repos", get(repos::github_repos))
        // Worktrees
        .route("/api/repos/{id}/worktrees", get(worktrees::list_worktrees))
        .route("/api/worktrees/{id}", get(worktrees::get_worktree))
        // Agent runs
        .route("/api/agent/runs", get(agents::list_all_agent_runs))
        .route("/api/agent/runs/{id}", get(agents::get_agent_run_by_id))
        .route(
            "/api/agent/runs/{id}/timeline",
            get(agents::get_agent_run_timeline),
        )
        // Agent feedback (human-in-the-loop)
        .route(
            "/api/agent/runs/{id}/feedback",
            get(agents::get_agent_run_feedback_by_run_id),
        )
        .route(
            "/api/worktrees/{id}/agent/feedback/{feedback_id}/respond",
            post(agents::submit_feedback),
        )
        // Milestone queue; `queue_routes` has the queue itself and its changes
        .route(
            "/api/queue/milestone-report",
            get(queue::get_queue_milestone_report),
        )
        .route("/api/queue/report", get(queue::get_queue_report))
        .route("/api/queue/trends", get(queue::get_queue_trends))
        .route("/api/queue/recap", get(queue::get_queue_recap))
        // GitHub tickets filed and closed per week, from the database
        .route("/api/tickets/flow", get(tickets::get_ticket_flow))
        // Open milestones, from the database
        .route("/api/milestones", get(milestones::list_milestones))
        .route(
            "/api/milestones/ticket",
            get(milestones::get_milestone_ticket),
        )
        // What a person is asked to answer
        .route("/api/needs-you", get(needs_you::get_needs_you))
        // Whether conductor is idle, and why
        .route("/api/idle", get(idle::get_idle))
        // The devices that take Apple push (#4045)
        .route("/api/push/devices", post(push::register_device))
        .route("/api/push/devices/{token}", delete(push::remove_device))
        // What the requests since the server started cost (loopback only without a key)
        .route(
            "/api/debug/timings",
            get(crate::timings::report::get_timings),
        )
        // Workflows
        .route(
            "/api/workflows/runs",
            get(workflows::list_all_workflow_runs_handler),
        )
        .route("/api/workflows/runs/{id}", get(workflows::get_workflow_run))
        .route(
            "/api/workflows/runs/{id}/steps",
            get(workflows::get_workflow_steps),
        )
        .route(
            "/api/workflows/runs/{id}/steps/{step_name}/log",
            get(workflows::get_workflow_step_log),
        )
        .route(
            "/api/workflows/runs/{id}/cancel",
            post(workflows::cancel_workflow),
        )
        .route(
            "/api/workflows/runs/{id}/dismiss",
            post(workflows::dismiss_workflow_run),
        )
        .route(
            "/api/workflows/runs/{id}/pause",
            post(workflows::pause_workflow_run),
        )
        .route(
            "/api/workflows/runs/{id}/resume",
            post(workflows::resume_workflow_endpoint),
        )
        .route(
            "/api/workflows/runs/{id}/gate/plan",
            get(workflows::get_gate_plan),
        )
        .route(
            "/api/workflows/runs/{id}/gate/approve",
            post(workflows::approve_gate),
        )
        .route(
            "/api/workflows/runs/{id}/gate/reject",
            post(workflows::reject_gate),
        )
}
