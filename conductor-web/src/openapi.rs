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
        // Milestone queue
        crate::routes::queue::get_queue,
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
    fn run_list_documents_its_filters_and_header() {
        let doc = serde_json::to_value(ApiDoc::openapi()).unwrap();
        let get = &doc["paths"]["/api/workflows/runs"]["get"];
        for name in ["top_level_only", "ticket"] {
            let param = get["parameters"]
                .as_array()
                .unwrap()
                .iter()
                .find(|p| p["name"] == name)
                .unwrap_or_else(|| panic!("{name} is not documented"));
            assert_eq!(param["in"], "query", "{name}");
            assert_ne!(param["required"], true, "{name} must be optional");
            assert!(param["description"].is_string(), "{name}");
        }
        let header = &get["responses"]["200"]["headers"]["X-Conductor-Filters"];
        assert!(header["description"].is_string(), "{get}");
    }

    #[test]
    fn queue_route_documents_its_fields() {
        let doc = serde_json::to_value(ApiDoc::openapi()).unwrap();
        let body = &doc["paths"]["/api/queue"]["get"]["responses"]["200"]["content"]
            ["application/json"]["schema"];
        assert_eq!(body["$ref"], "#/components/schemas/QueueStatus");
        let schemas = &doc["components"]["schemas"];
        let expected: [(&str, &[&str]); 4] = [
            ("QueueStatus", &["runner", "items"]),
            (
                "RunnerStatus",
                &["running", "admission_hold_until", "admission_message"],
            ),
            (
                "QueueStatusItem",
                &[
                    "state",
                    "position",
                    "parked_reason",
                    "workflow_run_id",
                    "waiting_on",
                ],
            ),
            ("QueueStatusBlocker", &["repo", "ticket", "reason"]),
        ];
        for (schema, fields) in expected {
            let properties = &schemas[schema]["properties"];
            for field in fields {
                assert!(properties.get(field).is_some(), "{schema}.{field}");
            }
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
