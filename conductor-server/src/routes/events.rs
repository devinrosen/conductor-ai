use std::convert::Infallible;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::time::Duration;

use axum::extract::State;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::Extension;
use conductor_core::server_keys::{self, Access, KeyHolder};
use futures_util::Stream;
use tokio_stream::wrappers::BroadcastStream;
use tokio_stream::StreamExt;

use crate::state::AppState;

/// Stream live events, as server-sent events.
///
/// Each message has an event name and a JSON `data` line, `{"event": <name>, "data": {…}}`. The
/// names are `feedback_requested`, `workflow_run_status_changed`, `workflow_step_status_changed`,
/// `workflow_step_progress`, `workflow_gate_waiting`, `agent_step`, `queue_changed`,
/// `pools_changed`, `milestones_changed`, `idle_changed`, `repos_changed` and
/// `worktrees_changed`.
///
/// `feedback_requested` and `workflow_gate_waiting` carry `kind`, the person request's kind as
/// `GET /api/needs-you` gives it, such as `merge_sign_off` (always `permission` for feedback: a
/// Claude session's permission request). A gate that waits on a resource (`pr_checks`,
/// `quality_gate`) has a `null` `kind`: nobody is asked. Those events and `queue_changed` say when to fetch `/api/needs-you` again, and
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
/// `repos_changed` says when to fetch `/api/repos` and `/api/repos/adding` again: a repo was
/// added or removed, or an add started or failed. It has no details.
///
/// `worktrees_changed` says when to fetch a repo's worktrees again: a worktree was created,
/// deleted or cleaned up, in this server or in another process. It has no details.
///
/// `workflow_run_status_changed` carries `run_id`, `worktree_id`, `status` and
/// `releases_milestone`, the milestone the run releases as the run's own field has it (`{repo,
/// number, title}`): `null` for every run but a top-level, non-dry `release` run whose repo has an
/// open milestone of its version.
///
/// `workflow_step_progress` says that a running script step reported other progress: `run_id`,
/// `step_id`, `step_name`, `progress` (`doing`, and maybe `done` and `total`) and `last_output_at`.
/// A step sends at most one every 2 seconds, with the newest progress, so the last one before it
/// ends may be missing. New output without new progress sends none, and progress alone never sends
/// `queue_changed`.
///
/// A client that falls too far behind loses events and gets a `lagged` event with the data
/// `{"missed":true}`: fetch everything again. Events aren't replayed after a reconnect either.
///
/// A stream opened with a key ends within a minute after that key is revoked; the next connection
/// gets the 401.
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
    access: Option<Extension<Access>>,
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

    // A stream opened with a key ends once the key is no longer in use. Without a key check in
    // front (no `Access`), or on a server that never had a key (`Access::Open`), nothing is
    // watched: a stream opened before the first key existed goes on, and the next connection
    // needs a key.
    let watch: Pin<Box<dyn Future<Output = ()> + Send>> = match access {
        Some(Extension(Access::Key(holder))) => Box::pin(until_not_in_use(
            state.db_path.clone(),
            holder,
            state.key_recheck,
        )),
        _ => Box::pin(std::future::pending()),
    };
    let stream = futures_util::StreamExt::take_until(stream, watch);

    Sse::new(stream).keep_alive(KeepAlive::default())
}

/// Wait until the key of `holder` is no longer in use, checking every `every` on a read-only
/// connection of its own to `db_path`. A check that can't read the keys ends the wait too, as the
/// key check refuses a request it can't decide about; the client's next connection decides again.
/// Dropping the future (the client went away) stops the checks.
async fn until_not_in_use(db_path: PathBuf, holder: KeyHolder, every: Duration) {
    loop {
        tokio::time::sleep(every).await;
        let path = db_path.clone();
        let id = holder.id.clone();
        let read =
            crate::timings::spawn_blocking(
                move || match conductor_core::db::open_database_read_only(&path) {
                    Ok(Some(conn)) => server_keys::in_use(&conn, &id).map_err(|e| e.to_string()),
                    Ok(None) => Err("the database is gone".to_string()),
                    Err(e) => Err(e.to_string()),
                },
            )
            .await
            .unwrap_or_else(|e| Err(e.to_string()));
        match read {
            Ok(true) => {}
            Ok(false) => {
                tracing::info!(
                    key = %holder.name,
                    key_id = %holder.id,
                    "the key of a live event stream was revoked, so the stream ends"
                );
                return;
            }
            Err(e) => {
                tracing::warn!(
                    key = %holder.name,
                    key_id = %holder.id,
                    "reading the server keys for a live event stream failed, so the stream ends: {e}"
                );
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;
    use std::time::Instant;

    use axum::routing::get;
    use axum::Router;
    use conductor_core::test_helpers::{make_person_key, revoke_key};

    use super::*;
    use crate::auth::{with_auth, KeyCheck};
    use crate::events::ConductorEvent;

    /// The production interval keeps "within a minute": a check every 30 s, plus one read.
    #[test]
    fn the_recheck_interval_is_at_most_30_seconds() {
        assert!(crate::state::REVOKED_KEY_RECHECK <= Duration::from_secs(30));
        let (_db, state) = crate::test_helpers::empty_state();
        assert_eq!(state.key_recheck, crate::state::REVOKED_KEY_RECHECK);
    }

    /// Serve `/api/events` behind the key check, on a local port.
    async fn serve(state: AppState) -> SocketAddr {
        let keys = KeyCheck::open(&state.db_path).unwrap();
        let app = with_auth(
            Router::new()
                .route("/api/events", get(event_stream))
                .with_state(state),
            keys,
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        addr
    }

    async fn open(addr: SocketAddr, key: &str) -> reqwest::Response {
        reqwest::Client::new()
            .get(format!("http://{addr}/api/events"))
            .bearer_auth(key)
            .send()
            .await
            .unwrap()
    }

    /// Read `stream` until it ends, or panic after `limit`.
    async fn until_end(stream: &mut reqwest::Response, limit: Duration) {
        let deadline = Instant::now() + limit;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match tokio::time::timeout(left, stream.chunk()).await {
                Ok(Ok(Some(_))) => {}
                Ok(Ok(None)) | Ok(Err(_)) => return,
                Err(_) => panic!("the stream of a revoked key is still open after {limit:?}"),
            }
        }
    }

    /// Read `stream` until the event named `name`, or panic after 10 s.
    async fn until_event(stream: &mut reqwest::Response, name: &str) {
        let mut text = String::new();
        while !text.contains(&format!("event: {name}\n")) {
            let chunk = tokio::time::timeout(Duration::from_secs(10), stream.chunk())
                .await
                .unwrap_or_else(|_| panic!("no {name} on /api/events: {text:?}"))
                .unwrap()
                .unwrap_or_else(|| panic!("/api/events ended before {name}: {text:?}"));
            text.push_str(std::str::from_utf8(&chunk).unwrap());
        }
    }

    #[tokio::test]
    async fn a_revoked_keys_stream_ends_and_other_keys_streams_go_on() {
        let (db, state) = crate::test_helpers::empty_state();
        let a = make_person_key(db.path(), "A");
        let b = make_person_key(db.path(), "B");
        let state = state.with_key_recheck(Duration::from_millis(100));
        let events = state.events.clone();
        let addr = serve(state).await;

        let mut stream_a = open(addr, &a).await;
        let mut stream_b = open(addr, &b).await;
        assert_eq!(stream_a.status(), 200);
        assert_eq!(stream_b.status(), 200);

        // Both streams are live before the revoke, so the end below comes from it.
        tokio::time::sleep(Duration::from_millis(300)).await;
        events.emit(ConductorEvent::QueueChanged {});
        until_event(&mut stream_a, "queue_changed").await;
        until_event(&mut stream_b, "queue_changed").await;

        let revoked_at = Instant::now();
        revoke_key(db.path(), "A");
        until_end(&mut stream_a, Duration::from_secs(5)).await;
        assert!(revoked_at.elapsed() < Duration::from_secs(60));

        // B's stream goes on: an event sent after A's stream ended reaches it.
        events.emit(ConductorEvent::QueueChanged {});
        until_event(&mut stream_b, "queue_changed").await;

        // The next connection with A is refused.
        assert_eq!(open(addr, &a).await.status(), 401);
        assert_eq!(open(addr, &b).await.status(), 200);
    }
}
