use utoipa::OpenApi;

use conductor_core::workflow::{
    BlockedOn, ConductorWorkflowRun, UsageLimitState, WorkflowRun, WorkflowRunStatus,
    WorkflowRunStep, WorkflowStepStatus,
};
use conductor_core::worktree::{Worktree, WorktreeStatus};

/// OpenAPI documentation for the Conductor REST API. Most schemas come from the paths' request
/// and response bodies; `components` lists the types that are flattened into those, and the
/// types they refer to.
#[derive(OpenApi)]
#[openapi(
    info(
        title = "Conductor API",
        description = "REST API for the Conductor multi-repo orchestration tool",
        version = "1.0.0"
    ),
    paths(
        // Health
        crate::routes::health::health,
        // SSE events
        crate::routes::events::event_stream,
        // Repos
        crate::routes::repos::list_repos,
        // Interactive Claude sessions
        crate::routes::sessions::open_repo_session,
        crate::routes::sessions::get_session_link,
        // Worktrees
        crate::routes::worktrees::list_worktrees,
        crate::routes::worktrees::get_worktree,
        // Agents
        crate::routes::agents::list_all_agent_runs,
        crate::routes::agents::get_agent_run_by_id,
        crate::routes::agents::get_agent_run_feedback_by_run_id,
        crate::routes::agents::submit_feedback,
        // Workflows
        crate::routes::workflows::list_all_workflow_runs_handler,
        crate::routes::workflows::get_workflow_run,
        crate::routes::workflows::get_workflow_steps,
        crate::routes::workflows::get_workflow_step_log,
        crate::routes::workflows::cancel_workflow,
        crate::routes::workflows::resume_workflow_endpoint,
        crate::routes::workflows::get_gate_plan,
        crate::routes::workflows::approve_gate,
        crate::routes::workflows::reject_gate,
    ),
    components(schemas(
        ConductorWorkflowRun,
        WorkflowRun,
        WorkflowRunStatus,
        BlockedOn,
        UsageLimitState,
        WorkflowRunStep,
        WorkflowStepStatus,
        Worktree,
        WorktreeStatus,
    ))
)]
pub struct ApiDoc;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    fn collect_refs(value: &Value, out: &mut Vec<String>) {
        match value {
            Value::Object(map) => {
                if let Some(Value::String(r)) = map.get("$ref") {
                    out.push(r.clone());
                }
                map.values().for_each(|v| collect_refs(v, out));
            }
            Value::Array(items) => items.iter().for_each(|v| collect_refs(v, out)),
            _ => {}
        }
    }

    #[test]
    fn every_schema_reference_resolves() {
        let doc = serde_json::to_value(ApiDoc::openapi()).unwrap();
        let mut refs = Vec::new();
        collect_refs(&doc, &mut refs);
        assert!(!refs.is_empty());
        for r in refs {
            let pointer = r.strip_prefix('#').expect("a local reference");
            assert!(doc.pointer(pointer).is_some(), "{r} does not resolve");
        }
    }

    #[test]
    fn agent_run_schema_has_no_plan() {
        let doc = serde_json::to_value(ApiDoc::openapi()).unwrap();
        let schemas = &doc["components"]["schemas"];
        let properties = &schemas["AgentRun"]["properties"];
        assert!(properties.get("id").is_some(), "{properties}");
        assert!(properties.get("plan").is_none(), "{properties}");
        assert!(schemas.get("PlanStep").is_none());
    }
}
