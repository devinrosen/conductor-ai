pub mod agents;
pub mod conversations;
pub mod events;
pub mod health;
pub mod hooks;
pub mod issue_sources;
pub mod model_config;
pub mod push;
pub mod repos;
pub mod sessions;
pub mod slack;
pub mod stats;
pub mod tickets;
pub mod workflows;
pub mod worktrees;

use crate::error::ApiError;
use crate::state::AppState;
use axum::http::{header, HeaderValue, Method};
use axum::routing::{delete, get, patch, post, put};
use axum::Router;
use conductor_core::error::ConductorError;
use std::net::SocketAddr;
use tower_http::cors::CorsLayer;

/// Reject a request whose peer isn't on this machine. `action` starts the error message.
pub(crate) fn ensure_loopback(peer: SocketAddr, action: &str) -> Result<(), ApiError> {
    if peer.ip().is_loopback() {
        return Ok(());
    }
    Err(ApiError::Core(ConductorError::InvalidInput(format!(
        "{action} is only permitted from localhost"
    ))))
}

/// Build the API router with CORS restricted to the given origins.
///
/// This keeps CORS configuration inside conductor-web so that embedders
/// (e.g. conductor-desktop) don't need to depend on axum/tower-http directly.
/// Methods and headers are restricted to the specific values the API uses,
/// matching the production server config in `conductor-web/src/main.rs`.
pub fn api_router_with_cors(allowed_origins: Vec<HeaderValue>) -> Router<AppState> {
    let cors = CorsLayer::new()
        .allow_origin(allowed_origins)
        .allow_methods([
            Method::GET,
            Method::POST,
            Method::PUT,
            Method::DELETE,
            Method::PATCH,
        ])
        .allow_headers([header::CONTENT_TYPE, header::AUTHORIZATION]);
    api_router().layer(cors)
}

pub fn api_router() -> Router<AppState> {
    Router::new()
        // Health check
        .route("/health", get(health::health))
        // SSE event stream
        .route("/api/events", get(events::event_stream))
        // Repos
        .route(
            "/api/repos",
            get(repos::list_repos).post(repos::register_repo),
        )
        .route("/api/repos/{id}", delete(repos::unregister_repo))
        .route("/api/repos/{id}/model", patch(repos::patch_repo_model))
        .route(
            "/api/repos/{id}/settings",
            patch(repos::update_repo_settings),
        )
        // GitHub repo discovery
        .route("/api/github/orgs", get(repos::list_github_orgs_handler))
        .route(
            "/api/github/repos",
            get(repos::discover_github_repos_handler),
        )
        // PRs
        .route("/api/repos/{id}/prs", get(repos::list_prs))
        // Interactive Claude sessions
        .route(
            "/api/repos/{id}/sessions",
            post(sessions::open_repo_session),
        )
        .route("/api/sessions/{handle}", get(sessions::get_session_link))
        // Worktrees
        .route("/api/worktrees", get(worktrees::list_all_worktrees))
        .route(
            "/api/repos/{id}/worktrees",
            get(worktrees::list_worktrees).post(worktrees::create_worktree),
        )
        .route(
            "/api/worktrees/{id}",
            get(worktrees::get_worktree).delete(worktrees::delete_worktree),
        )
        .route(
            "/api/repos/{repo_id}/worktrees/{id}",
            get(worktrees::get_worktree_for_repo).delete(worktrees::delete_worktree_for_repo),
        )
        .route(
            "/api/worktrees/{id}/model",
            patch(worktrees::patch_worktree_model),
        )
        .route("/api/worktrees/{id}/ticket", put(worktrees::link_ticket))
        // Tickets
        .route("/api/ticket-labels", get(tickets::list_ticket_labels))
        .route("/api/tickets", get(tickets::list_all_tickets))
        .route("/api/repos/{id}/tickets", get(tickets::list_tickets))
        .route("/api/repos/{id}/tickets/sync", post(tickets::sync_tickets))
        .route(
            "/api/repos/{id}/workflows",
            get(workflows::list_repo_workflow_defs),
        )
        .route("/api/tickets/{id}", get(tickets::ticket_detail))
        // Agent stats (aggregates)
        .route(
            "/api/worktrees/{id}/agent-runs",
            get(agents::list_agent_runs),
        )
        .route("/api/agent/runs", get(agents::list_all_agent_runs))
        .route("/api/agent/runs/{id}", get(agents::get_agent_run_by_id))
        .route(
            "/api/agent/runs/{id}/feedback",
            get(agents::get_agent_run_feedback_by_run_id),
        )
        .route(
            "/api/agent/runs/{id}/events",
            get(agents::get_agent_run_events_by_id),
        )
        // Conversations
        .route(
            "/api/conversations",
            get(conversations::list_conversations).post(conversations::create_conversation),
        )
        .route(
            "/api/conversations/{id}",
            get(conversations::get_conversation).delete(conversations::delete_conversation),
        )
        .route(
            "/api/conversations/{id}/messages",
            post(conversations::send_message),
        )
        .route(
            "/api/conversations/{id}/messages/{run_id}/respond",
            post(conversations::respond_to_run_feedback),
        )
        .route(
            "/api/conversations/{id}/feedback",
            post(conversations::respond_to_feedback),
        )
        .route(
            "/api/agent/latest-runs",
            get(agents::latest_runs_by_worktree),
        )
        .route("/api/agent/ticket-totals", get(agents::ticket_totals))
        .route(
            "/api/repos/{id}/agent/latest-runs",
            get(agents::latest_runs_by_worktree_for_repo),
        )
        .route(
            "/api/repos/{id}/agent/ticket-totals",
            get(agents::ticket_totals_for_repo),
        )
        // Repo-scoped agents (read-only)
        .route(
            "/api/repos/{id}/agent/start",
            post(agents::start_repo_agent),
        )
        .route(
            "/api/repos/{id}/agent/runs",
            get(agents::list_repo_agent_runs),
        )
        .route(
            "/api/repos/{id}/agent/{run_id}/stop",
            post(agents::stop_repo_agent),
        )
        .route(
            "/api/repos/{id}/agent/{run_id}/events",
            get(agents::repo_agent_events),
        )
        // Agent orchestration
        .route("/api/worktrees/{id}/agent/runs", get(agents::list_runs))
        .route("/api/worktrees/{id}/agent/latest", get(agents::latest_run))
        .route("/api/worktrees/{id}/agent/start", post(agents::start_agent))
        .route("/api/worktrees/{id}/agent/stop", post(agents::stop_agent))
        .route("/api/worktrees/{id}/agent/events", get(agents::get_events))
        .route(
            "/api/worktrees/{id}/agent/runs/{run_id}/restart",
            post(agents::restart_agent),
        )
        .route(
            "/api/worktrees/{id}/agent/runs/{run_id}/events",
            get(agents::get_run_events),
        )
        .route(
            "/api/worktrees/{id}/agent/runs/{run_id}/children",
            get(agents::list_child_runs),
        )
        .route(
            "/api/worktrees/{id}/agent/runs/{run_id}/tree",
            get(agents::get_run_tree),
        )
        .route(
            "/api/worktrees/{id}/agent/runs/{run_id}/tree-totals",
            get(agents::get_run_tree_totals),
        )
        .route("/api/worktrees/{id}/agent/prompt", get(agents::get_prompt))
        .route(
            "/api/worktrees/{id}/agent/created-issues",
            get(agents::list_created_issues),
        )
        // Agent feedback (human-in-the-loop)
        .route(
            "/api/worktrees/{id}/agent/feedback",
            get(agents::get_pending_feedback).post(agents::request_feedback),
        )
        .route(
            "/api/worktrees/{id}/agent/feedback/{feedback_id}/respond",
            post(agents::submit_feedback),
        )
        .route(
            "/api/worktrees/{id}/agent/feedback/{feedback_id}/dismiss",
            post(agents::dismiss_feedback),
        )
        .route(
            "/api/worktrees/{id}/agent/runs/{run_id}/feedback",
            get(agents::list_run_feedback),
        )
        // Workflows
        .route(
            "/api/worktrees/{id}/workflows/defs",
            get(workflows::list_workflow_defs),
        )
        .route(
            "/api/worktrees/{id}/workflows/defs/{name}",
            get(workflows::get_workflow_def),
        )
        .route(
            "/api/worktrees/{id}/workflows/run",
            post(workflows::run_workflow),
        )
        .route(
            "/api/worktrees/{id}/workflows/runs",
            get(workflows::list_workflow_runs),
        )
        .route(
            "/api/workflows/runs",
            get(workflows::list_all_workflow_runs_handler).post(workflows::post_workflow_run),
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
            "/api/workflows/runs/{id}/steps/{step_id}/fan_out_items",
            get(workflows::get_fan_out_items),
        )
        .route(
            "/api/workflows/runs/{id}/children",
            get(workflows::get_child_workflow_runs),
        )
        .route(
            "/api/workflows/runs/{id}/cancel",
            post(workflows::cancel_workflow),
        )
        .route(
            "/api/workflows/runs/{id}/resume",
            post(workflows::resume_workflow_endpoint),
        )
        .route(
            "/api/workflows/runs/{id}/gate/approve",
            post(workflows::approve_gate),
        )
        .route(
            "/api/workflows/runs/{id}/gate/plan",
            get(workflows::get_gate_plan),
        )
        .route(
            "/api/workflows/runs/{id}/gate/reject",
            post(workflows::reject_gate),
        )
        // Workflow token analytics
        .route(
            "/api/workflows/analytics/aggregates",
            get(workflows::get_token_aggregates),
        )
        .route(
            "/api/workflows/analytics/trend",
            get(workflows::get_token_trend),
        )
        .route(
            "/api/workflows/analytics/heatmap",
            get(workflows::get_step_heatmap),
        )
        .route(
            "/api/workflows/analytics/runs",
            get(workflows::get_run_metrics),
        )
        .route(
            "/api/workflows/analytics/failure-trend",
            get(workflows::get_failure_trend),
        )
        .route(
            "/api/workflows/analytics/failure-heatmap",
            get(workflows::get_failure_heatmap),
        )
        .route(
            "/api/workflows/analytics/step-retries",
            get(workflows::get_step_retry_analytics),
        )
        .route(
            "/api/workflows/analytics/percentiles",
            get(workflows::get_workflow_percentiles),
        )
        .route(
            "/api/workflows/analytics/regressions",
            get(workflows::get_workflow_regressions),
        )
        .route(
            "/api/workflows/analytics/gates",
            get(workflows::get_gate_analytics),
        )
        .route(
            "/api/workflows/analytics/gates/pending",
            get(workflows::get_pending_gates),
        )
        // Workflow Templates
        .route("/api/templates", get(workflows::list_templates))
        .route(
            "/api/templates/instantiate",
            post(workflows::instantiate_template),
        )
        // Issue Sources
        .route(
            "/api/repos/{id}/sources",
            get(issue_sources::list_issue_sources).post(issue_sources::create_issue_source),
        )
        .route(
            "/api/repos/{id}/sources/{source_id}",
            delete(issue_sources::delete_issue_source),
        )
        // Stats
        .route("/api/stats/theme-unlocks", get(stats::theme_unlock_stats))
        // Push Notifications
        .route(
            "/api/push/vapid-public-key",
            get(push::get_vapid_public_key),
        )
        .route(
            "/api/push/subscribe",
            post(push::subscribe_push).delete(push::unsubscribe_push),
        )
        // Slack slash commands
        .route("/api/slack/commands", post(slack::handle_slash_command))
        // Model Config
        .route(
            "/api/config/model",
            get(model_config::get_global_model).patch(model_config::patch_global_model),
        )
        .route(
            "/api/config/known-models",
            get(model_config::list_known_models),
        )
        .route(
            "/api/config/suggest-model",
            post(model_config::suggest_model),
        )
        // Notification Hooks
        .route("/api/config/hooks", get(hooks::list_hooks))
        .route("/api/config/hooks/test", post(hooks::test_hook))
        .route("/api/config/hooks/events", get(hooks::list_hook_events))
        .route("/api/config/hooks/{index}/on", patch(hooks::patch_hook_on))
    // OpenAPI spec is served by SwaggerUi in main.rs at /api/openapi.json
}
