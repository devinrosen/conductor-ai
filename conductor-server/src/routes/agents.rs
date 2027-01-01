use crate::recorded::RequestCaller;
use axum::extract::{Path, Query, State};
use axum::Json;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use conductor_core::agent::{
    AgentManager, AgentRun, AgentRunStatus, CurrentCommand, FeedbackRequest, StepTimeline,
    TimelineSection,
};
use conductor_core::error::{ConductorError, Result as CoreResult};

use conductor_core::queue::{ActionRecord, QueueActionKind};

use crate::error::{ApiError, ErrorResponse};
use crate::events::ConductorEvent;
use crate::routes::paging::Page;
use crate::state::AppState;

// ── Agent runs ────────────────────────────────────────────────────────

#[derive(serde::Deserialize, utoipa::IntoParams)]
pub struct ListAllAgentRunsQuery {
    /// Only runs with this status: `running`, `waiting_for_feedback`, `idle`, `completed`,
    /// `failed` or `cancelled`. Left out or empty, runs with any status are returned.
    pub status: Option<String>,
    /// Maximum number of runs to return, newest first. Defaults to 50; values above 500 are clamped to 500.
    pub limit: Option<usize>,
    /// Number of runs to skip (for paging). Defaults to 0.
    pub offset: Option<usize>,
}

/// List the agent runs of all repos, newest first: 50 by default and at most 500.
///
/// A client asks for the next page with `offset` until a page is shorter than its `limit`.
#[utoipa::path(
    get,
    path = "/api/agent/runs",
    params(ListAllAgentRunsQuery),
    responses(
        (status = 200, description = "List of all agent runs", body = Vec<AgentRun>),
        (status = 400, description = "Unknown status, or a malformed query string", body = ErrorResponse),
        (status = 500, description = "Internal error", body = ErrorResponse),
    ),
    tag = "agents",
)]
pub async fn list_all_agent_runs(
    State(state): State<AppState>,
    Query(params): Query<ListAllAgentRunsQuery>,
) -> Result<Json<Vec<AgentRun>>, ApiError> {
    use std::str::FromStr;
    let status: Option<AgentRunStatus> = params
        .status
        .as_deref()
        .filter(|s| !s.is_empty())
        .map(|s| {
            AgentRunStatus::from_str(s).map_err(|e| ApiError::Core(ConductorError::InvalidInput(e)))
        })
        .transpose()?;

    let page = Page::from_query(params.limit, params.offset);
    let db = state.db.lock().await;
    let mgr = AgentManager::new(&db);
    let runs = mgr.list_agent_runs(None, None, status.as_ref(), page.limit, page.offset, false)?;
    Ok(Json(runs))
}

/// Get one agent run.
#[utoipa::path(
    get,
    path = "/api/agent/runs/{id}",
    params(
        ("id" = String, Path, description = "Agent run ID"),
    ),
    responses(
        (status = 200, description = "Agent run", body = AgentRun),
        (status = 400, description = "Agent run not found: this route answers 400, not 404", body = ErrorResponse),
        (status = 500, description = "Internal error", body = ErrorResponse),
    ),
    tag = "agents",
)]
pub async fn get_agent_run_by_id(
    State(state): State<AppState>,
    Path(run_id): Path<String>,
) -> Result<Json<AgentRun>, ApiError> {
    let db = state.db.lock().await;
    let mgr = AgentManager::new(&db);
    let run = mgr.get_run(&run_id)?.ok_or_else(|| {
        ApiError::Core(ConductorError::Agent(format!(
            "agent run {run_id} not found"
        )))
    })?;
    Ok(Json(run))
}

// ── Timeline ──────────────────────────────────────────────────────────

/// How long after its start a running run may lack a log file. The run is recorded just
/// before its agent starts, and the agent's start creates the file.
const LOG_START_SECS: i64 = 60;

/// Whether the agent run has a log to make a timeline from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum TimelineLogState {
    /// The log exists. The agent may not have written anything to it yet.
    Found,
    /// The run started less than a minute ago and has no log yet: ask again.
    Starting,
    /// The log doesn't exist, so there is no timeline. Asking again won't help.
    Missing,
}

/// Where an agent run's time goes. "Command" means any tool call. `total_ms` is the sum of
/// `commands_ms`, `model_ms` and `idle_ms`. While the run is active, times go up to the moment
/// of the answer.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct AgentRunTimeline {
    pub run_id: String,
    pub status: AgentRunStatus,
    /// Read this first: unless it is `found`, the times are 0 and the rest is empty.
    pub log: TimelineLogState,
    /// First time in the log. `null` when the agent hasn't written anything yet, or when the
    /// log has no times.
    pub started_at: Option<String>,
    pub total_ms: i64,
    /// Time during which at least one command ran. Commands can overlap, and overlapping time
    /// counts once, so this is not the sum of their durations.
    pub commands_ms: i64,
    /// Time the model worked: the total without commands and idle time.
    pub model_ms: i64,
    /// Time between two sessions of the run, or spent waiting for a person.
    pub idle_ms: i64,
    /// Share of the working time (total without idle time) spent in commands, 0 to 100. `null`
    /// when there is no working time.
    pub commands_pct: Option<i64>,
    /// The parts of the timeline in order, one for each text update of the agent.
    pub sections: Vec<AgentRunTimelineSection>,
    /// The agent's latest text update: its first line, redacted and cut like a section's
    /// `heading`.
    pub latest_update: Option<String>,
    pub latest_update_at: Option<String>,
    /// The command running now. `null` while no command runs, and after the run has ended.
    pub current: Option<AgentRunCurrentCommand>,
}

/// One text update of the agent and the work that followed it.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct AgentRunTimelineSection {
    /// First line of the text, with secrets redacted and cut to 160 characters. `null` for work
    /// done before the agent's first text.
    pub heading: Option<String>,
    /// `null` when the log has no time for it, as for `offset_ms` and `duration_ms`.
    pub started_at: Option<String>,
    /// Time from the start of the timeline to the start of this section.
    pub offset_ms: Option<i64>,
    /// Time until the next section, or until the end of the timeline.
    pub duration_ms: Option<i64>,
    /// Time during which at least one of the section's commands ran. A command can run on into
    /// the next section, so this can be more than `duration_ms`.
    pub commands_ms: i64,
}

/// The running command that started first.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct AgentRunCurrentCommand {
    /// The tool and a short description of the call, with secrets redacted and cut to 160
    /// characters. Never the command's output.
    pub label: String,
    /// `null` when the log has no time for it, as for `running_ms`.
    pub started_at: Option<String>,
    pub running_ms: Option<i64>,
    /// How many other commands are running at the same time.
    pub others: usize,
}

/// The API's view of `timeline`: its numbers as they are, without the list of commands.
///
/// Core's structs are destructured without `..`, so a field added to core doesn't compile
/// until it is either passed on or left out by name here.
fn run_timeline(run: &AgentRun, timeline: StepTimeline, now: DateTime<Utc>) -> AgentRunTimeline {
    let StepTimeline {
        log_found,
        started_at,
        total_ms,
        commands_ms,
        model_ms,
        idle_ms,
        commands_pct,
        turns: _,
        cost_usd: _,
        sections,
        current,
        latest_update,
        latest_update_at,
        progress: _,
    } = timeline;
    let just_started = || {
        run.status == AgentRunStatus::Running
            && DateTime::parse_from_rfc3339(&run.started_at)
                .is_ok_and(|started| (now - started.to_utc()).num_seconds() < LOG_START_SECS)
    };
    let log = if log_found {
        TimelineLogState::Found
    } else if just_started() {
        TimelineLogState::Starting
    } else {
        TimelineLogState::Missing
    };
    AgentRunTimeline {
        run_id: run.id.clone(),
        status: run.status,
        log,
        started_at,
        total_ms,
        commands_ms,
        model_ms,
        idle_ms,
        commands_pct,
        sections: sections.into_iter().map(run_timeline_section).collect(),
        latest_update,
        latest_update_at,
        current: current.map(run_current_command),
    }
}

fn run_timeline_section(section: TimelineSection) -> AgentRunTimelineSection {
    let TimelineSection {
        heading,
        started_at,
        offset_ms,
        duration_ms,
        commands_ms,
        commands: _,
    } = section;
    AgentRunTimelineSection {
        heading,
        started_at,
        offset_ms,
        duration_ms,
        commands_ms,
    }
}

fn run_current_command(current: CurrentCommand) -> AgentRunCurrentCommand {
    let CurrentCommand {
        label,
        started_at,
        running_ms,
        others,
    } = current;
    AgentRunCurrentCommand {
        label,
        started_at,
        running_ms,
        others,
    }
}

/// Show where an agent run's time goes.
///
/// Gives the time spent in commands and in the model, the agent's text updates and, for a
/// running run, the command running now. The numbers are those of the MCP server. No command
/// output is sent. The ID is the `child_run_id` of an agent step. A client can ask every few
/// seconds while the run is active: a repeated request reads only the end of the log.
#[utoipa::path(
    get,
    path = "/api/agent/runs/{id}/timeline",
    params(
        ("id" = String, Path, description = "Agent run ID"),
    ),
    responses(
        (status = 200, description = "The run's timeline. `log` tells a run whose log is missing from one that has just started", body = AgentRunTimeline),
        (status = 400, description = "The run's log file is outside conductor's log directory", body = ErrorResponse),
        (status = 404, description = "Agent run not found", body = ErrorResponse),
        (status = 500, description = "Internal error", body = ErrorResponse),
    ),
    tag = "agents",
)]
pub async fn get_agent_run_timeline(
    State(state): State<AppState>,
    Path(run_id): Path<String>,
) -> Result<Json<AgentRunTimeline>, ApiError> {
    let timeline =
        crate::timings::spawn_blocking(move || agent_run_timeline_at(&state, &run_id, Utc::now()))
            .await??;
    Ok(Json(timeline))
}

/// The timeline of agent run `run_id` at `now`, as [`get_agent_run_timeline`] sends it. Blocks:
/// it reads the database and the log.
fn agent_run_timeline_at(
    state: &AppState,
    run_id: &str,
    now: DateTime<Utc>,
) -> CoreResult<AgentRunTimeline> {
    // Its own connection, opened on the blocking thread: it never waits for the shared one.
    let run = {
        let conn = conductor_core::db::open_database(&state.db_path)?;
        AgentManager::new(&conn).get_run(run_id)?
    }
    .ok_or_else(|| ConductorError::AgentRunNotFound {
        id: run_id.to_string(),
    })?;
    Ok(run_timeline(&run, state.timelines.load(&run, now)?, now))
}

// ── Feedback (human-in-the-loop) ──────────────────────────────────────

/// List the questions an agent run has asked, with their answers.
///
/// An unknown run ID gives an empty list.
#[utoipa::path(
    get,
    path = "/api/agent/runs/{id}/feedback",
    params(
        ("id" = String, Path, description = "Agent run ID"),
    ),
    responses(
        (status = 200, description = "List of feedback requests for the run", body = Vec<FeedbackRequest>),
        (status = 500, description = "Internal error", body = ErrorResponse),
    ),
    tag = "agents",
)]
pub async fn get_agent_run_feedback_by_run_id(
    State(state): State<AppState>,
    Path(run_id): Path<String>,
) -> Result<Json<Vec<FeedbackRequest>>, ApiError> {
    let db = state.db.lock().await;
    let mgr = AgentManager::new(&db);
    let feedback = mgr.list_feedback_for_run(&run_id)?;
    Ok(Json(feedback))
}

#[derive(Deserialize, utoipa::ToSchema)]
pub struct SubmitFeedbackBody {
    pub response: String,
}

/// Answer an agent's pending question, which resumes the agent.
///
/// A Claude session's permission request is refused with a 409 `answered_in_session`, and
/// nothing changes: only the session answers it.
#[utoipa::path(
    post,
    path = "/api/worktrees/{id}/agent/feedback/{feedback_id}/respond",
    params(
        ("id" = String, Path, description = "Worktree ID"),
        ("feedback_id" = String, Path, description = "Feedback request ID"),
    ),
    request_body(content = SubmitFeedbackBody, description = "Feedback response"),
    responses(
        (status = 200, description = "Updated feedback request", body = FeedbackRequest),
        (status = 400, description = "The feedback request belongs to another worktree, or the body is not valid JSON", body = ErrorResponse),
        (status = 404, description = "Feedback request not found", body = ErrorResponse),
        (status = 409, description = "The request is a Claude session's permission request, which only the session answers: `answered_in_session`. Nothing was changed.", body = ErrorResponse),
        (status = 415, description = "The request has no JSON `Content-Type`", body = ErrorResponse),
        (status = 422, description = "The JSON body lacks a field, or has one of the wrong type", body = ErrorResponse),
        (status = 500, description = "The feedback request is no longer pending, or an internal error", body = ErrorResponse),
    ),
    tag = "agents",
)]
pub async fn submit_feedback(
    State(state): State<AppState>,
    RequestCaller(caller): RequestCaller,
    Path((worktree_id, feedback_id)): Path<(String, String)>,
    Json(body): Json<SubmitFeedbackBody>,
) -> Result<Json<FeedbackRequest>, ApiError> {
    let db = state.db.lock().await;
    let mgr = AgentManager::new(&db);

    // Verify the feedback belongs to this worktree
    verify_feedback_ownership(&mgr, &feedback_id, &worktree_id)?;

    let feedback = mgr.submit_feedback(&feedback_id, &body.response)?;
    // The answer itself isn't copied (#4536).
    let detail = format!("{} of agent run {}", feedback.id, feedback.run_id);
    let record = ActionRecord::default().with_detail(detail);
    crate::recorded::record_on(&db, &caller, QueueActionKind::AgentAnswer, record);

    state.events.emit(ConductorEvent::FeedbackSubmitted {
        run_id: feedback.run_id.clone(),
        worktree_id: worktree_id.clone(),
        feedback_id: feedback.id.clone(),
    });

    Ok(Json(feedback))
}

/// Verify that a feedback request belongs to the given worktree (via its run).
fn verify_feedback_ownership(
    mgr: &AgentManager,
    feedback_id: &str,
    worktree_id: &str,
) -> Result<(), ApiError> {
    let fb = mgr.get_feedback(feedback_id)?.ok_or_else(|| {
        ApiError::Core(ConductorError::FeedbackNotFound {
            id: feedback_id.to_string(),
        })
    })?;
    let run = mgr.get_run(&fb.run_id)?.ok_or_else(|| {
        ApiError::Core(ConductorError::AgentRunNotFound {
            id: fb.run_id.clone(),
        })
    })?;
    if run.worktree_id.as_deref() != Some(worktree_id) {
        return Err(ApiError::Core(ConductorError::Agent(
            "feedback request does not belong to this worktree".into(),
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use chrono::{DateTime, Duration, SecondsFormat, Utc};
    use conductor_core::agent::{load_timeline, AgentManager, StepStatus};
    use conductor_core::config::{agent_log_dir, agent_log_path};
    use conductor_core::test_helpers::{insert_test_agent_run, insert_test_plan_step, TestDb};
    use serde_json::{json, Value};
    use tower::ServiceExt;

    use crate::routes::api_router;
    use crate::state::AppState;
    use crate::test_helpers::{seeded_state, seeded_state_with_agent_run};

    async fn get_json(uri: &str, state: AppState) -> serde_json::Value {
        let response = api_router()
            .with_state(state)
            .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{uri}");
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    /// Runs made before 0.30.0 have a plan, which only the TUI shows (#3810).
    #[tokio::test]
    async fn agent_run_responses_have_no_plan() {
        let (_tmp, state) = seeded_state_with_agent_run();
        {
            let db = state.db.lock().await;
            insert_test_plan_step(&db, "ar1", 0, "Old step", StepStatus::Pending);
        }

        let list = get_json("/api/agent/runs", state.clone()).await;
        let one = get_json("/api/agent/runs/ar1", state).await;
        assert_eq!(list.as_array().unwrap().len(), 1, "{list}");
        for run in [&list[0], &one] {
            assert_eq!(run["id"], "ar1");
            assert!(run.get("plan").is_none(), "{run}");
        }
    }

    // ── GET /api/agent/runs paging (#4496) ──

    const STATUSES: [&str; 3] = ["completed", "failed", "running"];

    /// State with `n` agent runs on `w1`: `pg-000` and up, in turn completed, failed and
    /// running. Two runs in a row start at the same time, so the order also rests on its tie
    /// break. Returns their IDs newest first, as the list orders them.
    async fn state_with_runs(n: usize) -> (TestDb, AppState, Vec<(String, &'static str)>) {
        let (tmp, state) = seeded_state();
        let mut runs = Vec::new();
        {
            let mut db = state.db.lock().await;
            let tx = db.transaction().unwrap();
            for i in 0..n {
                let id = format!("pg-{i:03}");
                let status = STATUSES[i % STATUSES.len()];
                let started = format!("2025-01-01T{:02}:{:02}:00Z", (i / 2) / 60, (i / 2) % 60);
                tx.execute(
                    "INSERT INTO agent_runs (id, worktree_id, prompt, status, started_at) \
                     VALUES (?1, 'w1', 'p', ?2, ?3)",
                    rusqlite::params![id, status, started],
                )
                .unwrap();
                runs.push((id, status, started));
            }
            tx.commit().unwrap();
        }
        // Newest first; of two runs that start together, the one inserted first.
        runs.sort_by(|a, b| b.2.cmp(&a.2).then(a.0.cmp(&b.0)));
        let runs = runs
            .into_iter()
            .map(|(id, status, _)| (id, status))
            .collect();
        (tmp, state, runs)
    }

    fn ids(list: &Value) -> Vec<String> {
        list.as_array()
            .unwrap()
            .iter()
            .map(|run| run["id"].as_str().unwrap().to_string())
            .collect()
    }

    /// Every run of the list, read page by page with `limit` and `offset`.
    async fn all_pages(state: &AppState, query: &str, limit: usize) -> Vec<String> {
        let mut all = Vec::new();
        loop {
            let uri = format!("/api/agent/runs?{query}limit={limit}&offset={}", all.len());
            let page = ids(&get_json(&uri, state.clone()).await);
            let last = page.len() < limit;
            all.extend(page);
            if last {
                return all;
            }
        }
    }

    #[tokio::test]
    async fn agent_runs_without_limit_are_the_newest_50() {
        let (_tmp, state, runs) = state_with_runs(60).await;
        let list = get_json("/api/agent/runs", state).await;
        let expected: Vec<String> = runs.iter().take(50).map(|(id, _)| id.clone()).collect();
        assert_eq!(ids(&list), expected);
    }

    #[tokio::test]
    async fn agent_runs_page_through_all_runs_without_a_gap_or_a_repeat() {
        let (_tmp, state, runs) = state_with_runs(60).await;
        let all: Vec<String> = runs.iter().map(|(id, _)| id.clone()).collect();
        assert_eq!(all_pages(&state, "", 7).await, all);
        assert_eq!(all_pages(&state, "", 10).await, all);

        let completed: Vec<String> = runs
            .iter()
            .filter(|(_, status)| *status == "completed")
            .map(|(id, _)| id.clone())
            .collect();
        assert_eq!(completed.len(), 20);
        let paged = all_pages(&state, "status=completed&", 7).await;
        assert_eq!(paged, completed);
    }

    #[tokio::test]
    async fn agent_runs_limit_above_500_answers_500() {
        let (_tmp, state, runs) = state_with_runs(501).await;
        let list = get_json("/api/agent/runs?limit=1000", state).await;
        let expected: Vec<String> = runs.iter().take(500).map(|(id, _)| id.clone()).collect();
        assert_eq!(ids(&list), expected);
    }

    /// State with the run `id` (a ULID, as a log path needs), running since 2024. Each test
    /// uses its own ID, because all tests share one log directory.
    async fn state_with_run(id: &str) -> (TestDb, AppState) {
        let (tmp, state) = seeded_state();
        {
            let db = state.db.lock().await;
            insert_test_agent_run(&db, id, "w1");
        }
        (tmp, state)
    }

    async fn set_run(state: &AppState, id: &str, status: &str, started: &str, ended: Option<&str>) {
        let db = state.db.lock().await;
        let changed = db
            .execute(
                "UPDATE agent_runs SET status = ?2, started_at = ?3, ended_at = ?4 WHERE id = ?1",
                rusqlite::params![id, status, started, ended],
            )
            .unwrap();
        assert_eq!(changed, 1);
    }

    fn write_log(id: &str, log: &str) {
        std::fs::create_dir_all(agent_log_dir()).unwrap();
        std::fs::write(agent_log_path(id).unwrap(), log).unwrap();
    }

    fn stamp(at: DateTime<Utc>) -> String {
        at.to_rfc3339_opts(SecondsFormat::Millis, true)
    }

    fn line(at: DateTime<Utc>, kind: &str, block: Value) -> String {
        let event = json!({"type": kind, "timestamp": stamp(at), "message": {"content": [block]}});
        format!("{event}\n")
    }

    fn text(at: DateTime<Utc>, text: &str) -> String {
        line(at, "assistant", json!({"type": "text", "text": text}))
    }

    fn call(at: DateTime<Utc>, id: &str) -> String {
        let input = json!({"command": "x", "description": format!("run {id}")});
        let block = json!({"type": "tool_use", "id": id, "name": "Bash", "input": input});
        line(at, "assistant", block)
    }

    fn done(at: DateTime<Utc>, id: &str) -> String {
        let block = json!({"type": "tool_result", "tool_use_id": id, "content": "secret output"});
        line(at, "user", block)
    }

    async fn get_timeline(id: &str, state: &AppState) -> Value {
        get_json(&format!("/api/agent/runs/{id}/timeline"), state.clone()).await
    }

    /// The timeline of run `id` at `now`, as the route sends it: the route reads the real clock.
    fn timeline_at(id: &str, state: &AppState, now: DateTime<Utc>) -> Value {
        let timeline = super::agent_run_timeline_at(state, id, now).unwrap();
        serde_json::to_value(timeline).unwrap()
    }

    #[tokio::test]
    async fn timeline_of_a_running_run_counts_overlapping_calls_once() {
        let id = "01K0000000000000000000TMA1";
        let (_tmp, state) = state_with_run(id).await;
        let now = conductor_core::test_helpers::t0();
        let start = now - Duration::seconds(100);
        let at = |secs| start + Duration::seconds(secs);
        write_log(
            id,
            &[
                text(at(0), "Running the tests"),
                call(at(10), "a"),
                call(at(11), "b"),
                call(at(12), "c"),
                done(at(40), "a"),
                done(at(60), "c"),
            ]
            .concat(),
        );

        // The route answers for this run; its numbers are checked at a fixed time.
        let routed = get_timeline(id, &state).await;
        assert_eq!(
            (&routed["run_id"], &routed["log"]),
            (&json!(id), &json!("found"))
        );
        let body = timeline_at(id, &state, now);
        assert_eq!(body["run_id"], id);
        assert_eq!(body["status"], "running");
        assert_eq!(body["log"], "found");
        assert_eq!(body["started_at"], stamp(at(0)));
        let ms = |key: &str| body[key].as_i64().unwrap();
        assert_eq!(ms("total_ms"), 100_000, "{body}");
        // From the first call until now. The calls add up to 30 + 48 + 89 s or more.
        assert_eq!(ms("commands_ms"), ms("total_ms") - 10_000, "{body}");
        assert_eq!((ms("model_ms"), ms("idle_ms")), (10_000, 0));
        assert_eq!(body["latest_update"], "Running the tests");
        assert_eq!(body["latest_update_at"], stamp(at(0)));
        assert_eq!(body["current"]["label"], "[Bash] run b");
        assert_eq!(body["current"]["started_at"], stamp(at(11)));
        assert_eq!(body["current"]["others"], 0);
        assert_eq!(body["sections"].as_array().unwrap().len(), 1);
        assert_eq!(body["sections"][0]["duration_ms"], body["total_ms"]);
    }

    #[tokio::test]
    async fn timeline_of_a_finished_run_has_the_numbers_of_the_core_timeline() {
        let id = "01K0000000000000000000TMA2";
        let (_tmp, state) = state_with_run(id).await;
        let now = conductor_core::test_helpers::t0();
        let start = now - Duration::seconds(1000);
        let at = |secs| start + Duration::seconds(secs);
        write_log(
            id,
            &[
                text(at(0), "Looking around"),
                call(at(5), "a"),
                call(at(6), "b"),
                done(at(20), "b"),
                done(at(25), "a"),
                text(at(30), "Done"),
            ]
            .concat(),
        );
        set_run(&state, id, "completed", &stamp(at(0)), Some(&stamp(at(31)))).await;

        let routed = get_timeline(id, &state).await;
        assert_eq!(routed["status"], "completed", "{routed}");
        let body = timeline_at(id, &state, now);
        let core = {
            let db = state.db.lock().await;
            let run = AgentManager::new(&db).get_run(id).unwrap().unwrap();
            serde_json::to_value(load_timeline(&run, now).unwrap()).unwrap()
        };
        assert_eq!(body["status"], "completed");
        assert_eq!(body["commands_ms"], 20_000);
        for key in [
            "started_at",
            "total_ms",
            "commands_ms",
            "model_ms",
            "idle_ms",
            "commands_pct",
            "latest_update",
            "latest_update_at",
        ] {
            assert!(!body[key].is_null(), "{key}");
            assert_eq!(body[key], core[key], "{key}");
        }
        assert!(body["current"].is_null());

        let sections = body["sections"].as_array().unwrap();
        assert_eq!(sections.len(), 2);
        for (section, core) in sections.iter().zip(core["sections"].as_array().unwrap()) {
            assert!(section.get("commands").is_none(), "{section}");
            for (key, value) in section.as_object().unwrap() {
                assert_eq!(value, &core[key], "{key}");
            }
        }
        assert!(!body.to_string().contains("secret"), "{body}");
    }

    #[tokio::test]
    async fn timeline_tells_a_missing_log_from_a_run_that_just_started() {
        let id = "01K0000000000000000000TMA3";
        let (_tmp, state) = state_with_run(id).await;
        let at = conductor_core::test_helpers::t0();
        let now = stamp(at);
        let long_ago = "2024-01-01T00:00:00Z";
        for (status, started, ended, log) in [
            ("running", now.as_str(), None, "starting"),
            ("running", long_ago, None, "missing"),
            ("running", "not a time", None, "missing"),
            ("failed", now.as_str(), Some(now.as_str()), "missing"),
        ] {
            set_run(&state, id, status, started, ended).await;
            let body = timeline_at(id, &state, at);
            assert_eq!(body["log"], log, "{status} since {started}");
            assert_eq!(body["total_ms"], 0);
        }

        write_log(id, "");
        set_run(&state, id, "running", long_ago, None).await;
        let body = timeline_at(id, &state, at);
        assert_eq!(body["log"], "found");
        assert!(body["started_at"].is_null());
        assert_eq!(body["sections"], json!([]));
    }

    #[tokio::test]
    async fn repeated_timeline_request_does_not_read_the_start_of_the_log() {
        let id = "01K0000000000000000000TMA4";
        let (_tmp, state) = state_with_run(id).await;
        let now = conductor_core::test_helpers::t0();
        let start = now - Duration::seconds(100);
        let old = text(start, "Old");
        let middle = text(start + Duration::seconds(1), "Middle");
        write_log(id, &format!("{old}{middle}"));
        timeline_at(id, &state, now);

        // Whoever reads the first line again no longer finds its section.
        let junk = "x".repeat(old.len() - 1);
        let new = text(start + Duration::seconds(2), "New");
        write_log(id, &format!("{junk}\n{middle}{new}"));

        let body = timeline_at(id, &state, now);
        let headings: Vec<&str> = body["sections"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["heading"].as_str().unwrap())
            .collect();
        assert_eq!(headings, ["Old", "Middle", "New"]);
    }

    #[tokio::test]
    async fn timeline_of_an_unknown_run_is_404() {
        let (_tmp, state) = seeded_state();
        let response = api_router()
            .with_state(state)
            .oneshot(
                Request::builder()
                    .uri("/api/agent/runs/01K0000000000000000000TMA5/timeline")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }
}
