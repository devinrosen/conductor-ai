use std::convert::Infallible;

use axum::extract::State;
use axum::response::sse::{Event, KeepAlive, Sse};
use futures_util::Stream;
use tokio_stream::wrappers::BroadcastStream;
use tokio_stream::StreamExt;

use crate::state::AppState;

/// Stream live events, as server-sent events.
///
/// Each message has an event name and a JSON `data` line, `{"event": <name>, "data": {…}}`. The
/// names are `feedback_requested`, `feedback_submitted`, `workflow_run_status_changed`,
/// `workflow_step_status_changed`, `workflow_step_progress`, `workflow_gate_waiting`, `agent_step`,
/// `queue_changed`, `pools_changed`, `milestones_changed` and `idle_changed`.
///
/// `feedback_requested` and `workflow_gate_waiting` carry `kind`, the person request's kind as
/// `GET /api/needs-you` gives it, such as `merge_sign_off` (always `question` for feedback). A
/// gate that waits on a resource (`pr_checks`, `quality_gate`) has a `null` `kind`: nobody is
/// asked. Those events and `queue_changed` say when to fetch `/api/needs-you` again, and
/// `pools_changed` when to fetch `/api/pools` and `/api/pool-assignments` again.
///
/// `milestones_changed` says when to fetch `/api/milestones` again: a sync with GitHub found
/// something else than was stored, a repo's sync error appeared, changed or went away, or a repo
/// was synced for the first time.
///
/// `idle_changed` says when to fetch `/api/idle` again: an idle spell began or ended, in this
/// server or in another process. It has no details, and isn't sent when only the reason changes
/// inside a spell.
///
/// `workflow_step_progress` says that a running script step reported other progress: `run_id`,
/// `step_id`, `step_name`, `progress` (`doing`, and maybe `done` and `total`) and `last_output_at`.
/// A step sends at most one every 2 seconds, with the newest progress, so the last one before it
/// ends may be missing. New output without new progress sends none, and progress alone never sends
/// `queue_changed`.
///
/// A client that falls too far behind loses events and gets a `lagged` event with the data
/// `{"missed":true}`: fetch everything again. Events aren't replayed after a reconnect either.
#[utoipa::path(
    get,
    path = "/api/events",
    responses(
        (status = 200, description = "The event stream, which stays open", body = String, content_type = "text/event-stream"),
    ),
    tag = "events",
)]
pub async fn event_stream(
    State(state): State<AppState>,
) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let rx = state.events.subscribe();

    let stream = BroadcastStream::new(rx).filter_map(|result| match result {
        Ok(event) => {
            let data = serde_json::to_string(&event).unwrap_or_default();
            Some(Ok(Event::default().event(event.event_name()).data(data)))
        }
        Err(_) => {
            // Client fell behind the broadcast buffer. Send a hint so the
            // client knows to re-fetch all data, then continue the stream.
            Some(Ok(Event::default()
                .event("lagged")
                .data("{\"missed\":true}")))
        }
    });

    Sse::new(stream).keep_alive(KeepAlive::default())
}
