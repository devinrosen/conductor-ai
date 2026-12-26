use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use conductor_core::error::ConductorError;
use conductor_core::queue::recheck::{RecheckRefusal, RecheckRefusalReason};
use conductor_core::queue::{RetryRefusal, RetryRefusalReason};
use conductor_core::usage::admission::AdmissionDecision;
use conductor_core::workflow::{GateRefusal, GateRefusalReason, OpenGate};
use serde::Serialize;

/// The JSON body of every error a handler answers.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct ErrorResponse {
    /// What went wrong, in words for a person.
    pub error: String,
    /// The usage check that refused the run. Only on the 409 of a refused resume.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub admission: Option<AdmissionDecision>,
    /// Why a gate answer, a queue retry, a queue recheck, a resume or a pause was refused. Only on
    /// those refusals. A gate answer: `gate_step_id_required`, `gate_already_answered` or
    /// `gate_not_waiting`. A queue retry: `queue_item_not_found`, `queue_item_not_failed`,
    /// `queue_item_waiting`, `queue_item_needs_sign_off`, `queue_retry_unavailable` or
    /// `queue_item_changed`. A queue recheck: `queue_item_not_found`, `queue_item_started`,
    /// `queue_item_finished`, `queue_item_not_checked`, `queue_check_off`, `queue_check_skipped` or
    /// `queue_item_changed`. A resume: `run_not_resumable` (the run is completed, cancelled or
    /// refused). A pause: `run_not_pausable` (the run has ended or is being cancelled).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<&'static str>,
    /// The gates waiting now in the run and its child runs, maybe none. Only on a refused gate
    /// answer.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub waiting_gates: Option<Vec<OpenGate>>,
}

impl ErrorResponse {
    pub(crate) fn new(error: String) -> Self {
        Self {
            error,
            admission: None,
            code: None,
            waiting_gates: None,
        }
    }
}

/// A refused gate answer (#3822). For a gate that was already answered, `error` is only who
/// answered and when, which the iPhone app shows as it is; the waiting gates are beside it.
fn gate_refusal_response(refusal: GateRefusal) -> Response {
    tracing::warn!("gate answer refused: {refusal}");
    let (status, error) = match refusal.reason {
        GateRefusalReason::StepIdMissing => (StatusCode::UNPROCESSABLE_ENTITY, refusal.to_string()),
        GateRefusalReason::AlreadyAnswered { .. } => (StatusCode::CONFLICT, refusal.message()),
        GateRefusalReason::NotWaiting { .. } => (StatusCode::CONFLICT, refusal.to_string()),
    };
    let body = ErrorResponse {
        code: Some(refusal.code()),
        waiting_gates: Some(refusal.waiting_gates),
        ..ErrorResponse::new(error)
    };
    (status, axum::Json(body)).into_response()
}

/// A refused queue change (#3848, #4303). Nothing was changed, and `error` is the sentence to show.
/// `what` names the command for the log; `code` is the reason's code.
fn queue_refusal_response(
    what: &str,
    status: StatusCode,
    code: &'static str,
    message: String,
) -> Response {
    tracing::warn!("queue {what} refused: {message}");
    let body = ErrorResponse {
        code: Some(code),
        ..ErrorResponse::new(message)
    };
    (status, axum::Json(body)).into_response()
}

fn retry_refusal_response(refusal: RetryRefusal) -> Response {
    let status = match refusal.reason {
        RetryRefusalReason::NotFound => StatusCode::NOT_FOUND,
        RetryRefusalReason::NotFailed
        | RetryRefusalReason::Waiting
        | RetryRefusalReason::NeedsSignOff
        | RetryRefusalReason::Unavailable
        | RetryRefusalReason::Changed => StatusCode::CONFLICT,
    };
    queue_refusal_response("retry", status, refusal.reason.code(), refusal.message)
}

fn recheck_refusal_response(refusal: RecheckRefusal) -> Response {
    let status = match refusal.reason {
        RecheckRefusalReason::NotFound => StatusCode::NOT_FOUND,
        RecheckRefusalReason::Finished
        | RecheckRefusalReason::Started
        | RecheckRefusalReason::CheckOff
        | RecheckRefusalReason::NotChecked
        | RecheckRefusalReason::Skipped
        | RecheckRefusalReason::Changed => StatusCode::CONFLICT,
    };
    queue_refusal_response("recheck", status, refusal.reason.code(), refusal.message)
}

#[derive(Debug)]
pub enum ApiError {
    Core(ConductorError),
    Internal(String),
    /// A 409 Conflict with its whole body (a usage admission refusal, or a refused resume of a
    /// final run).
    Conflict(Box<ErrorResponse>),
    /// 404 Not Found for cases not covered by ConductorError variants.
    NotFound(String),
    /// 422 Unprocessable Entity (malformed or incomplete request body).
    UnprocessableEntity(String),
    /// 501 Not Implemented: what the route needs isn't configured on this server.
    NotImplemented(String),
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let (status, message) = match self {
            ApiError::Conflict(body) => {
                return (StatusCode::CONFLICT, axum::Json(body)).into_response();
            }
            ApiError::Core(ConductorError::QueueRetryRefused(refusal)) => {
                return retry_refusal_response(*refusal);
            }
            ApiError::Core(ConductorError::QueueRecheckRefused(refusal)) => {
                return recheck_refusal_response(*refusal);
            }
            ApiError::NotFound(msg) => (StatusCode::NOT_FOUND, msg),
            ApiError::UnprocessableEntity(msg) => (StatusCode::UNPROCESSABLE_ENTITY, msg),
            ApiError::NotImplemented(msg) => (StatusCode::NOT_IMPLEMENTED, msg),
            ApiError::Internal(msg) => {
                tracing::error!(error = %msg, "internal request error");
                (StatusCode::INTERNAL_SERVER_ERROR, msg)
            }
            ApiError::Core(ConductorError::GateAnswerRefused(refusal)) => {
                return gate_refusal_response(*refusal);
            }
            ApiError::Core(ref err) => {
                let status = match err {
                    ConductorError::RepoNotFound { .. }
                    | ConductorError::WorktreeNotFound { .. }
                    | ConductorError::TicketNotFound { .. }
                    | ConductorError::WorkflowRunNotFound { .. }
                    | ConductorError::GatePlanUnavailable { .. }
                    | ConductorError::ScriptLogGone(_)
                    | ConductorError::AgentRunNotFound { .. }
                    | ConductorError::FeedbackNotFound { .. } => StatusCode::NOT_FOUND,
                    ConductorError::PathNotAllowed { .. } => StatusCode::FORBIDDEN,
                    ConductorError::RepoAlreadyExists { .. }
                    | ConductorError::WorktreeAlreadyExists { .. }
                    | ConductorError::IssueSourceAlreadyExists { .. }
                    | ConductorError::TicketAlreadyLinked
                    | ConductorError::WorkflowRunAlreadyActive { .. }
                    | ConductorError::UsageAdmissionRefused(_) => StatusCode::CONFLICT,
                    ConductorError::TicketSync(_) => StatusCode::BAD_GATEWAY,
                    ConductorError::Agent(_)
                    | ConductorError::InvalidInput(_)
                    | ConductorError::UnknownSourceType(_) => StatusCode::BAD_REQUEST,
                    _ => StatusCode::INTERNAL_SERVER_ERROR,
                };
                let msg = err.to_string();
                if status.is_server_error() {
                    tracing::error!(status = status.as_u16(), error = %err, "request failed");
                } else {
                    tracing::warn!(status = status.as_u16(), error = %err, "request error");
                }
                (status, msg)
            }
        };
        (status, axum::Json(ErrorResponse::new(message))).into_response()
    }
}

impl From<ConductorError> for ApiError {
    fn from(err: ConductorError) -> Self {
        ApiError::Core(err)
    }
}

impl From<rusqlite::Error> for ApiError {
    fn from(err: rusqlite::Error) -> Self {
        ApiError::Core(ConductorError::Database(err))
    }
}

impl From<tokio::task::JoinError> for ApiError {
    fn from(err: tokio::task::JoinError) -> Self {
        if err.is_panic() {
            ApiError::Internal("internal server error".into())
        } else {
            ApiError::Internal(format!("blocking task failed: {err}"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::response::IntoResponse;
    use serde_json::{json, Value};
    use utoipa::OpenApi;

    async fn body_json(err: ApiError) -> (StatusCode, Value) {
        let response = err.into_response();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    #[tokio::test]
    async fn plain_error_body_has_only_the_message() {
        let (status, body) = body_json(ApiError::NotFound("no such thing".into())).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body, json!({"error": "no such thing"}));
    }

    #[tokio::test]
    async fn not_implemented_is_a_501_with_the_message() {
        let (status, body) = body_json(ApiError::NotImplemented("not set up".into())).await;
        assert_eq!(status, StatusCode::NOT_IMPLEMENTED);
        assert_eq!(body, json!({"error": "not set up"}));
    }

    #[tokio::test]
    async fn admission_refusal_body_has_the_decision() {
        let admission = json!({
            "admitted": false,
            "forced": false,
            "reason": "five_hour_over",
            "workflow": "wf",
            "repo_id": null,
            "size": {"cost_usd": 2.5, "duration_secs": 60, "samples": 3, "source": "repo"},
            "five_hour": null,
            "seven_day": null,
            "checked_at": "2026-01-01T00:00:00Z",
            "probed": false,
            "probe_error": null,
            "message": "over the limit",
        });
        let (status, body) = body_json(ApiError::Conflict(Box::new(ErrorResponse {
            admission: Some(serde_json::from_value(admission.clone()).unwrap()),
            ..ErrorResponse::new("over the limit".into())
        })))
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(
            body,
            json!({"error": "over the limit", "admission": admission})
        );
    }

    /// The status each reason answers with is the one that the OpenAPI document and the web
    /// guide list its code under.
    #[tokio::test]
    async fn every_retry_refusal_answers_as_documented() {
        let doc = serde_json::to_value(crate::openapi::ApiDoc::openapi()).unwrap();
        let guide = include_str!("../../docs/user-guides/getting-started-web.md");
        let responses = &doc["paths"]["/api/queue/{item_id}/fix-from-note"]["post"]["responses"];
        let field = &doc["components"]["schemas"]["ErrorResponse"]["properties"]["code"];

        for &reason in RetryRefusalReason::ALL {
            let refusal = RetryRefusal {
                reason,
                message: "why".into(),
            };
            let err = ConductorError::QueueRetryRefused(Box::new(refusal));
            let (status, body) = body_json(ApiError::Core(err)).await;
            let code = reason.code();
            assert_eq!(body, json!({"error": "why", "code": code}));

            let expected = match reason {
                RetryRefusalReason::NotFound => StatusCode::NOT_FOUND,
                _ => StatusCode::CONFLICT,
            };
            assert_eq!(status, expected, "{code}");

            let quoted = format!("`{code}`");
            let status = status.as_str();
            for description in [&responses[status]["description"], &field["description"]] {
                let description = description.as_str().unwrap();
                assert!(description.contains(&quoted), "{code}: {description}");
            }
            let row = format!("| {status} | {quoted} |");
            assert!(guide.contains(&row), "the web guide lacks {row}");
        }
    }

    /// The same for a recheck, whose codes the web guide lists in a table of their own.
    #[tokio::test]
    async fn every_recheck_refusal_answers_as_documented() {
        let doc = serde_json::to_value(crate::openapi::ApiDoc::openapi()).unwrap();
        let guide = include_str!("../../docs/user-guides/getting-started-web.md");
        let (_, guide) = guide.split_once("/recheck` answers").unwrap();
        let responses = &doc["paths"]["/api/queue/{item_id}/recheck"]["post"]["responses"];
        let field = &doc["components"]["schemas"]["ErrorResponse"]["properties"]["code"];

        for &reason in RecheckRefusalReason::ALL {
            let refusal = RecheckRefusal {
                reason,
                message: "why".into(),
            };
            let err = ConductorError::QueueRecheckRefused(Box::new(refusal));
            let (status, body) = body_json(ApiError::Core(err)).await;
            let code = reason.code();
            assert_eq!(body, json!({"error": "why", "code": code}));

            let expected = match reason {
                RecheckRefusalReason::NotFound => StatusCode::NOT_FOUND,
                _ => StatusCode::CONFLICT,
            };
            assert_eq!(status, expected, "{code}");

            let quoted = format!("`{code}`");
            let status = status.as_str();
            for description in [&responses[status]["description"], &field["description"]] {
                let description = description.as_str().unwrap();
                assert!(description.contains(&quoted), "{code}: {description}");
            }
            let row = format!("| {status} | {quoted} |");
            assert!(guide.contains(&row), "the web guide lacks {row}");
        }
    }

    #[test]
    fn internal_variant_maps_to_500() {
        let err = ApiError::Internal("something went wrong".into());
        let response = err.into_response();
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[test]
    fn unknown_source_type_maps_to_400() {
        let err = ApiError::Core(ConductorError::UnknownSourceType("bogus".into()));
        let response = err.into_response();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn join_error_panic_sanitized_to_generic_message() {
        // Verify that a panicking spawn_blocking task does NOT leak the panic
        // payload (e.g. internal file paths) into the ApiError message.
        let result = tokio::task::spawn_blocking(|| -> () {
            panic!("secret internal path: /home/user/.conductor/conductor.db");
        })
        .await;
        let join_err = result.unwrap_err();
        assert!(join_err.is_panic(), "expected a panic JoinError");
        let api_err = ApiError::from(join_err);
        match api_err {
            ApiError::Internal(msg) => {
                assert_eq!(msg, "internal server error");
            }
            other => panic!(
                "expected ApiError::Internal, got {:?}",
                other.into_response().status()
            ),
        }
    }

    #[tokio::test]
    async fn join_error_cancellation_includes_context() {
        // Verify the non-panic path includes diagnostic context.
        let handle = tokio::task::spawn(async {});
        handle.abort();
        let join_err = handle.await.unwrap_err();
        assert!(!join_err.is_panic(), "expected a cancellation JoinError");
        let api_err = ApiError::from(join_err);
        match api_err {
            ApiError::Internal(msg) => {
                assert!(
                    msg.starts_with("blocking task failed:"),
                    "unexpected message: {msg}"
                );
            }
            other => panic!(
                "expected ApiError::Internal, got {:?}",
                other.into_response().status()
            ),
        }
    }
}
