use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use conductor_core::error::{ConductorError, ANSWERED_IN_SESSION_CODE};
use conductor_core::queue::recheck::{RecheckRefusal, RecheckRefusalReason};
use conductor_core::queue::{RetryRefusal, RetryRefusalReason};
use conductor_core::refusals::{RemovalBlocker, RepoInUse, WorktreeRemoval};
use conductor_core::usage::admission::AdmissionDecision;
use conductor_core::workflow::{GateRefusal, GateRefusalReason, OpenGate};
use serde::Serialize;

/// The JSON body of every error conductor's own routes answer: runkon's shape (`code`, `message`,
/// `ids`), with the old `error` beside it.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct ErrorResponse {
    /// What went wrong, for a program to decide by. A release may add codes.
    ///
    /// By status, for an error that isn't one of the refusals below: 400, 413, 415 and 422
    /// `invalid_request`, 403 `forbidden`, 404 `not_found` (`no_such_route` for a path that
    /// doesn't exist), 405 `method_not_allowed`, 409 `conflict`, 500 `internal_error`, 501
    /// `not_configured` and 502 `upstream_failed`.
    ///
    /// A refused gate answer: `gate_step_id_required`, `gate_already_answered` or
    /// `gate_not_waiting`. A queue retry: `queue_item_not_found`, `queue_item_not_failed`,
    /// `queue_item_waiting`, `queue_item_needs_sign_off`, `queue_retry_unavailable` or
    /// `queue_item_changed`. A queue recheck: `queue_item_not_found`, `queue_item_started`,
    /// `queue_item_finished`, `queue_item_not_checked`, `queue_check_off`, `queue_check_skipped` or
    /// `queue_item_changed`. A resume: `run_not_resumable` (the run is completed, cancelled,
    /// refused or replaced) or `run_dismissed`. A pause: `run_not_pausable` (the run has ended or is being
    /// cancelled). A dismiss: `run_not_dismissable`. An answer to a Claude session's permission
    /// request, which only the session answers: `answered_in_session`. A `machine` key on a route
    /// that changes something: `role_not_allowed`. The 401 of a server that has never had a key,
    /// for any change and for a read from another machine: `server_has_no_key`. A removal of a
    /// repo in use: `repo_in_use`. An add of a repo whose name or remote is registered:
    /// `repo_already_registered`; one that is being added: `repo_being_added`. A worktree delete:
    /// `worktree_in_use`, `worktree_has_work` or `worktree_already_removed`.
    code: &'static str,
    /// What went wrong, in words for a person. The wording may change in any release.
    message: String,
    /// The ids the error is about. Always empty on conductor's own routes.
    ids: Vec<runkon_ops::RefusedId>,
    /// Deprecated: the same as `message`. A later release removes it.
    #[schema(deprecated)]
    error: String,
    /// The usage check that refused the run. Only on the 409 of a refused resume.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    admission: Option<AdmissionDecision>,
    /// The gates waiting now in the run and its child runs, maybe none. Only on a refused gate
    /// answer.
    #[serde(skip_serializing_if = "Option::is_none")]
    waiting_gates: Option<Vec<OpenGate>>,
    /// What keeps the repo from being removed. Only on the 409 `repo_in_use`.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    blockers: Option<Vec<RemovalBlocker>>,
    /// The registered repo the name or the remote belongs to. Only on the 409
    /// `repo_already_registered`.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    repo_id: Option<String>,
    /// What deleting the worktree would remove, and what is in the way. Only on the 409s
    /// `worktree_in_use` and `worktree_has_work`.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    removal: Option<WorktreeRemoval>,
}

/// The code of an error by its status, for every error that has no code of its own. The one
/// place that names them.
pub(crate) const STATUS_CODES: &[(StatusCode, &str)] = &[
    (StatusCode::BAD_REQUEST, "invalid_request"),
    (StatusCode::FORBIDDEN, "forbidden"),
    (StatusCode::NOT_FOUND, "not_found"),
    (StatusCode::METHOD_NOT_ALLOWED, "method_not_allowed"),
    (StatusCode::CONFLICT, "conflict"),
    (StatusCode::PAYLOAD_TOO_LARGE, "invalid_request"),
    (StatusCode::UNSUPPORTED_MEDIA_TYPE, "invalid_request"),
    (StatusCode::UNPROCESSABLE_ENTITY, "invalid_request"),
    (StatusCode::INTERNAL_SERVER_ERROR, "internal_error"),
    (StatusCode::NOT_IMPLEMENTED, "not_configured"),
    (StatusCode::BAD_GATEWAY, "upstream_failed"),
];

/// The whole body of an error of conductor's own routes, for the tests of this crate to compare
/// with.
#[cfg(test)]
pub(crate) fn error_body(code: &str, message: &str) -> serde_json::Value {
    serde_json::json!({"code": code, "message": message, "ids": [], "error": message})
}

/// An error answer in the one shape every client reads: `{code, message, ids: []}`.
pub(crate) fn refusal_response(status: StatusCode, code: &str, message: &str) -> Response {
    let body = serde_json::json!({"code": code, "message": message, "ids": []});
    (status, Json(body)).into_response()
}

/// A failure no one can act on (a body that can't be read, a queue that can't be shown): runkon's
/// own answer, an `ErrorBody` whose code is
/// `failed`. What went wrong is logged.
pub(crate) fn failed(what: &str, e: impl std::fmt::Display) -> Response {
    tracing::warn!("/api: {what}: {e}");
    refusal_response(
        StatusCode::INTERNAL_SERVER_ERROR,
        "failed",
        "something went wrong on the server; its log says what",
    )
}

/// The code of a 404 for a path under `/api` that no route has.
pub(crate) const NO_SUCH_ROUTE: &str = "no_such_route";

/// The code [`STATUS_CODES`] gives `status`. A status it doesn't name, which no route answers
/// today, is `internal_error` for a 5xx and `invalid_request` otherwise.
pub(crate) fn code_for_status(status: StatusCode) -> &'static str {
    STATUS_CODES
        .iter()
        .find(|(known, _)| *known == status)
        .map(|(_, code)| *code)
        .unwrap_or(if status.is_server_error() {
            "internal_error"
        } else {
            "invalid_request"
        })
}

impl ErrorResponse {
    /// An error with its own `code`.
    pub(crate) fn new(code: &'static str, message: String) -> Self {
        Self {
            code,
            error: message.clone(),
            message,
            ids: Vec::new(),
            admission: None,
            waiting_gates: None,
            blockers: None,
            repo_id: None,
            removal: None,
        }
    }

    /// An error whose code is its status's ([`code_for_status`]).
    pub(crate) fn for_status(status: StatusCode, message: String) -> Self {
        Self::new(code_for_status(status), message)
    }

    pub(crate) fn with_admission(mut self, admission: AdmissionDecision) -> Self {
        self.admission = Some(admission);
        self
    }

    pub(crate) fn with_waiting_gates(mut self, gates: Vec<OpenGate>) -> Self {
        self.waiting_gates = Some(gates);
        self
    }

    pub(crate) fn with_blockers(mut self, blockers: Vec<RemovalBlocker>) -> Self {
        self.blockers = Some(blockers);
        self
    }

    pub(crate) fn with_repo_id(mut self, repo_id: String) -> Self {
        self.repo_id = Some(repo_id);
        self
    }

    pub(crate) fn with_removal(mut self, removal: Option<WorktreeRemoval>) -> Self {
        self.removal = removal;
        self
    }
}

/// The code of a 409 for an add of a repo that is being added (#4586).
pub(crate) const REPO_BEING_ADDED: &str = "repo_being_added";
/// The code of the 409 for an add of a repo whose name or remote is registered.
pub(crate) const REPO_ALREADY_REGISTERED: &str = "repo_already_registered";

/// A refused gate answer (#3822). For a gate that was already answered, `error` is only who
/// answered and when, which the iPhone app shows as it is; the waiting gates are beside it.
fn gate_refusal_response(refusal: GateRefusal) -> Response {
    tracing::warn!("gate answer refused: {refusal}");
    let (status, error) = match refusal.reason {
        GateRefusalReason::StepIdMissing => (StatusCode::UNPROCESSABLE_ENTITY, refusal.to_string()),
        GateRefusalReason::AlreadyAnswered { .. } => (StatusCode::CONFLICT, refusal.message()),
        GateRefusalReason::NotWaiting { .. } => (StatusCode::CONFLICT, refusal.to_string()),
    };
    let body = ErrorResponse::new(refusal.code(), error).with_waiting_gates(refusal.waiting_gates);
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
    let body = ErrorResponse::new(code, message);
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
    /// 404 Not Found for a path under `/api` that no route has (`no_such_route`).
    NoSuchRoute(String),
    /// 422 Unprocessable Entity (malformed or incomplete request body).
    UnprocessableEntity(String),
    /// 501 Not Implemented: what the route needs isn't configured on this server.
    NotImplemented(String),
    /// 502 Bad Gateway: a program the route asks (`gh`) failed; the message is its own.
    Upstream(String),
}

/// A 409 with `body`.
fn conflict(body: ErrorResponse) -> Response {
    (StatusCode::CONFLICT, axum::Json(body)).into_response()
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let (status, message) = match self {
            ApiError::Conflict(body) => return conflict(*body),
            ApiError::Core(ConductorError::QueueRetryRefused(refusal)) => {
                return retry_refusal_response(*refusal);
            }
            ApiError::Core(ConductorError::QueueRecheckRefused(refusal)) => {
                return recheck_refusal_response(*refusal);
            }
            ApiError::NoSuchRoute(msg) => {
                let body = ErrorResponse::new(NO_SUCH_ROUTE, msg);
                return (StatusCode::NOT_FOUND, axum::Json(body)).into_response();
            }
            ApiError::NotFound(msg) => (StatusCode::NOT_FOUND, msg),
            ApiError::UnprocessableEntity(msg) => (StatusCode::UNPROCESSABLE_ENTITY, msg),
            ApiError::NotImplemented(msg) => (StatusCode::NOT_IMPLEMENTED, msg),
            ApiError::Upstream(msg) => {
                tracing::warn!(error = %msg, "upstream failed");
                (StatusCode::BAD_GATEWAY, msg)
            }
            ApiError::Core(ConductorError::RepoInUse(refusal)) => {
                let message = refusal.message();
                tracing::warn!("repo removal refused: {message}");
                return conflict(
                    ErrorResponse::new(RepoInUse::CODE, message).with_blockers(refusal.blockers),
                );
            }
            ApiError::Core(ConductorError::WorktreeDeleteRefused(refusal)) => {
                let message = refusal.message();
                tracing::warn!("worktree delete refused: {message}");
                return conflict(
                    ErrorResponse::new(refusal.reason.code(), message)
                        .with_removal(refusal.removal),
                );
            }
            ApiError::Core(ref err @ ConductorError::RepoAlreadyExists { ref repo_id, .. }) => {
                let message = err.to_string();
                tracing::warn!("repo add refused: {message}");
                return conflict(
                    ErrorResponse::new(REPO_ALREADY_REGISTERED, message)
                        .with_repo_id(repo_id.clone()),
                );
            }
            ApiError::Internal(msg) => {
                tracing::error!(error = %msg, "internal request error");
                (StatusCode::INTERNAL_SERVER_ERROR, msg)
            }
            ApiError::Core(ConductorError::GateAnswerRefused(refusal)) => {
                return gate_refusal_response(*refusal);
            }
            ApiError::Core(err @ ConductorError::AnsweredInSession { .. }) => {
                let body = ErrorResponse::new(ANSWERED_IN_SESSION_CODE, err.to_string());
                return (StatusCode::CONFLICT, axum::Json(body)).into_response();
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
                    ConductorError::WorktreeAlreadyExists { .. }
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
        (
            status,
            axum::Json(ErrorResponse::for_status(status, message)),
        )
            .into_response()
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
    async fn plain_error_body_has_the_code_of_its_status_and_the_message() {
        let (status, body) = body_json(ApiError::NotFound("no such thing".into())).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body, error_body("not_found", "no such thing"));
    }

    #[tokio::test]
    async fn not_implemented_is_a_501_with_the_message() {
        let (status, body) = body_json(ApiError::NotImplemented("not set up".into())).await;
        assert_eq!(status, StatusCode::NOT_IMPLEMENTED);
        assert_eq!(body, error_body("not_configured", "not set up"));
    }

    /// Each status of the table, with the code it gives and the message as `message` and `error`.
    #[tokio::test]
    async fn every_status_of_the_table_answers_its_code() {
        let expected = [
            (400, "invalid_request"),
            (403, "forbidden"),
            (404, "not_found"),
            (405, "method_not_allowed"),
            (409, "conflict"),
            (413, "invalid_request"),
            (415, "invalid_request"),
            (422, "invalid_request"),
            (500, "internal_error"),
            (501, "not_configured"),
            (502, "upstream_failed"),
        ];
        let table: Vec<(u16, &str)> = STATUS_CODES
            .iter()
            .map(|(status, code)| (status.as_u16(), *code))
            .collect();
        assert_eq!(table, expected);
        for (status, code) in STATUS_CODES {
            let body = serde_json::to_value(ErrorResponse::for_status(*status, "why".into()));
            assert_eq!(body.unwrap(), error_body(code, "why"), "{status}");
        }
    }

    #[test]
    fn a_status_the_table_lacks_gets_the_code_of_its_class() {
        assert_eq!(code_for_status(StatusCode::GONE), "invalid_request");
        assert_eq!(
            code_for_status(StatusCode::GATEWAY_TIMEOUT),
            "internal_error"
        );
    }

    #[tokio::test]
    async fn each_api_error_answers_the_whole_body_of_its_status() {
        let not_allowed = ConductorError::PathNotAllowed {
            path: "/etc".into(),
        };
        let forbidden_message = not_allowed.to_string();
        let sync = ConductorError::TicketSync("gh failed".into());
        let sync_message = sync.to_string();
        let cases = [
            (
                ApiError::Internal("it broke".into()),
                StatusCode::INTERNAL_SERVER_ERROR,
                error_body("internal_error", "it broke"),
            ),
            (
                ApiError::Core(sync),
                StatusCode::BAD_GATEWAY,
                error_body("upstream_failed", &sync_message),
            ),
            (
                ApiError::Core(not_allowed),
                StatusCode::FORBIDDEN,
                error_body("forbidden", &forbidden_message),
            ),
            (
                ApiError::Core(ConductorError::InvalidInput("bad".into())),
                StatusCode::BAD_REQUEST,
                error_body("invalid_request", "invalid input: bad"),
            ),
            (
                ApiError::UnprocessableEntity("no token".into()),
                StatusCode::UNPROCESSABLE_ENTITY,
                error_body("invalid_request", "no token"),
            ),
            (
                ApiError::Core(ConductorError::TicketAlreadyLinked),
                StatusCode::CONFLICT,
                error_body("conflict", &ConductorError::TicketAlreadyLinked.to_string()),
            ),
        ];
        for (err, status, expected) in cases {
            let (given, body) = body_json(err).await;
            assert_eq!((given, body), (status, expected));
        }
    }

    /// The refusals of the repo routes (#4586) carry what the client acts on beside the text.
    #[tokio::test]
    async fn repo_refusals_carry_their_blockers_or_repo_and_gh_failures_are_a_502() {
        let refusal = RepoInUse {
            slug: "my-app".into(),
            blockers: vec![RemovalBlocker::AgentRun {
                id: "a1".into(),
                status: "running".into(),
            }],
        };
        let message = refusal.message();
        let (status, body) =
            body_json(ApiError::Core(ConductorError::RepoInUse(Box::new(refusal)))).await;
        assert_eq!(status, StatusCode::CONFLICT);
        let mut expected = error_body("repo_in_use", &message);
        expected["blockers"] = json!([{"kind": "agent_run", "id": "a1", "status": "running"}]);
        assert_eq!(body, expected);

        let taken = ConductorError::RepoAlreadyExists {
            slug: "my-app".into(),
            repo_id: "r1".into(),
            remote: Some("https://github.com/acme/my-app".into()),
        };
        let message = taken.to_string();
        let (status, body) = body_json(ApiError::Core(taken)).await;
        assert_eq!(status, StatusCode::CONFLICT);
        let mut expected = error_body(REPO_ALREADY_REGISTERED, &message);
        expected["repo_id"] = json!("r1");
        assert_eq!(body, expected);

        let (status, body) = body_json(ApiError::Upstream("gh: not logged in".into())).await;
        assert_eq!(status, StatusCode::BAD_GATEWAY);
        assert_eq!(body, error_body("upstream_failed", "gh: not logged in"));
    }

    #[tokio::test]
    async fn no_such_route_is_a_404_with_its_own_code() {
        let message = "no such API route: GET /api/nope";
        let (status, body) = body_json(ApiError::NoSuchRoute(message.into())).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body, error_body("no_such_route", message));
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
        let decision = serde_json::from_value(admission.clone()).unwrap();
        let body = ErrorResponse::for_status(StatusCode::CONFLICT, "over the limit".into())
            .with_admission(decision);
        let (status, body) = body_json(ApiError::Conflict(Box::new(body))).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(
            body,
            json!({
                "code": "conflict",
                "message": "over the limit",
                "ids": [],
                "error": "over the limit",
                "admission": admission,
            })
        );
    }

    /// Check that a refusal answers with `code` and `status`, and that the OpenAPI document of
    /// `route`, the `ErrorResponse.code` description and the web `guide` all list that code.
    async fn assert_refusal_documented(
        err: ConductorError,
        code: &str,
        expected: StatusCode,
        route: &str,
        guide: &str,
    ) {
        let doc = serde_json::to_value(crate::openapi::ApiDoc::openapi()).unwrap();
        let responses = &doc["paths"][route]["post"]["responses"];
        let field = &doc["components"]["schemas"]["ErrorResponse"]["properties"]["code"];

        let (status, body) = body_json(ApiError::Core(err)).await;
        assert_eq!(body, error_body(code, "why"));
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

    const WEB_GUIDE: &str = include_str!("../../docs/user-guides/getting-started-web.md");

    /// The status each reason answers with is the one that the OpenAPI document and the web
    /// guide list its code under.
    #[tokio::test]
    async fn every_retry_refusal_answers_as_documented() {
        for &reason in RetryRefusalReason::ALL {
            let refusal = RetryRefusal {
                reason,
                message: "why".into(),
            };
            let expected = match reason {
                RetryRefusalReason::NotFound => StatusCode::NOT_FOUND,
                _ => StatusCode::CONFLICT,
            };
            let err = ConductorError::QueueRetryRefused(Box::new(refusal));
            let route = "/api/queue/{item_id}/fix-from-note";
            assert_refusal_documented(err, reason.code(), expected, route, WEB_GUIDE).await;
        }
    }

    /// The same for a recheck, whose codes the web guide lists in a table of their own.
    #[tokio::test]
    async fn every_recheck_refusal_answers_as_documented() {
        let (_, guide) = WEB_GUIDE.split_once("/recheck` answers").unwrap();
        for &reason in RecheckRefusalReason::ALL {
            let refusal = RecheckRefusal {
                reason,
                message: "why".into(),
            };
            let expected = match reason {
                RecheckRefusalReason::NotFound => StatusCode::NOT_FOUND,
                _ => StatusCode::CONFLICT,
            };
            let err = ConductorError::QueueRecheckRefused(Box::new(refusal));
            let route = "/api/queue/{item_id}/recheck";
            assert_refusal_documented(err, reason.code(), expected, route, guide).await;
        }
    }

    /// The prose lists of the status codes follow `STATUS_CODES`: a row that changes or is added
    /// has to change in the `ErrorResponse.code` description and in the API description too.
    #[test]
    fn the_documented_status_codes_follow_the_table() {
        let doc = serde_json::to_value(crate::openapi::ApiDoc::openapi()).unwrap();
        let field = &doc["components"]["schemas"]["ErrorResponse"]["properties"]["code"];
        let texts = [
            ("ErrorResponse.code", field["description"].as_str().unwrap()),
            (
                "API description",
                doc["info"]["description"].as_str().unwrap(),
            ),
        ];
        for (name, text) in texts {
            // The prose wraps lines, so compare on single spaces.
            let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
            for (status, code) in STATUS_CODES {
                let quoted = format!("`{code}`");
                assert!(text.contains(&quoted), "{name} lacks {quoted}");
                let status = status.as_str();
                let listed = text.split(&quoted).next().unwrap();
                assert!(
                    listed.contains(status),
                    "{name} lacks {status} before {quoted}"
                );
            }
        }
    }

    #[tokio::test]
    async fn an_answer_to_a_session_permission_is_a_409_answered_in_session() {
        let err = ConductorError::AnsweredInSession { id: "f1".into() };
        let (status, body) = body_json(ApiError::Core(err)).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(
            body,
            error_body(
                "answered_in_session",
                conductor_core::error::ANSWERED_IN_SESSION_MESSAGE
            )
        );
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
