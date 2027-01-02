//! `POST /api/tickets/sync` (#4404): sync the tickets of every repo, or of one, now, instead of
//! waiting for the server's timer. It goes through [`crate::ticket_sync::TicketSyncs`], so a repo
//! that is syncing already isn't synced twice: the request gets that sync's result.
//!
//! `GET /api/tickets/flow` (#4632): the GitHub tickets filed and closed per week, the pace and the
//! work left. A read, registered in [`crate::routes::api_router`].

use crate::recorded::RequestCaller;
use std::sync::Arc;

use axum::extract::{Query, State};
use axum::middleware;
use axum::routing::post;
use axum::{Json, Router};
use conductor_core::queue::{ActionRecord, QueueActionKind};
use conductor_core::repo::RepoManager;
use conductor_core::tickets::flow::DEFAULT_WEEKS;
use conductor_core::tickets::{ticket_flow, RepoSyncSummary, TicketFlow};
use serde::{Deserialize, Serialize};

use crate::auth::KeyCheck;
use crate::error::{ApiError, ErrorResponse};
use crate::error_shape::with_error_shape;
use crate::pools::WebAccess;
use crate::routes::queue::check;
use crate::state::{on_database, AppState};

/// The path of the sync.
#[cfg(test)]
pub(crate) const SYNC: &str = "/api/tickets/sync";

/// The sync, which needs a key in use once the server has had one (`keys`), by the rule of the
/// queue's changes.
pub fn router(keys: Arc<KeyCheck>) -> Router<AppState> {
    let access = Arc::new(WebAccess::new(keys));
    with_error_shape(sync_route().route_layer(middleware::from_fn_with_state(access, check)))
}

fn sync_route() -> Router<AppState> {
    Router::new().route("/api/tickets/sync", post(sync_tickets))
}

/// Which repo's tickets, and how many finished weeks.
#[derive(Debug, Deserialize, utoipa::IntoParams)]
#[serde(deny_unknown_fields)]
#[into_params(parameter_in = Query)]
pub struct TicketFlowQuery {
    /// The repo's slug. Without it, every registered repo, by slug.
    pub repo: Option<String>,
    /// How many finished weeks, newest first: from 1 to 52, 8 when left out. The week still going
    /// comes before them as one entry more.
    #[param(minimum = 1, maximum = 52)]
    pub weeks: Option<usize>,
}

#[utoipa::path(
    get,
    path = "/api/tickets/flow",
    params(TicketFlowQuery),
    responses(
        (status = 200, description = "Each repo's GitHub tickets open now by kind, the pace over the last 14 whole days, and the tickets filed, done and not planned in each week, the week still going first", body = TicketFlow),
        (status = 400, description = "`weeks` isn't from 1 to 52, or there is an unknown parameter", body = ErrorResponse),
        (status = 404, description = "No repo has this slug", body = ErrorResponse),
        (status = 500, description = "Internal error", body = ErrorResponse),
    ),
    tag = "tickets",
)]
/// How fast GitHub tickets are filed and closed, and how many days of work are open.
///
/// Weeks start on Monday at midnight in the server's time zone. The week still going comes first,
/// with the next Monday as its `ends_at`, then the finished weeks, newest first. Counting starts 26
/// weeks before a repo's first read of closed issues, and a week that begins before that is left
/// out, so there can be fewer weeks than asked for. `pace` covers the 14 whole days that end at
/// the last midnight, so today doesn't count; `days_left` is the open tickets divided by
/// `closed_per_day` before it is rounded, `null` when nothing was closed.
///
/// Only GitHub issues count, and no umbrella: one with the label `umbrella`, or that a stored
/// ticket names in its `Part k/M of #U` header. A repo whose closed issues were never read, a
/// Jira-only one included, has `synced_at`, `open` and `pace` `null` and no weeks. `none` counts
/// the tickets without a kind. Read from the database, which each ticket sync updates.
pub async fn get_ticket_flow(
    State(state): State<AppState>,
    Query(query): Query<TicketFlowQuery>,
) -> Result<Json<TicketFlow>, ApiError> {
    let config = state.config.read().await.clone();
    // Its own connection: the shared one can be locked by a background job that runs git or gh.
    let db_path = state.db_path.clone();
    let flow = crate::timings::spawn_blocking(move || -> Result<TicketFlow, ApiError> {
        let conn = conductor_core::db::open_database(&db_path)?;
        let weeks = query.weeks.unwrap_or(DEFAULT_WEEKS);
        Ok(ticket_flow(
            &conn,
            &config,
            query.repo.as_deref(),
            weeks,
            chrono::Utc::now(),
            &chrono::Local,
        )?)
    })
    .await??;
    Ok(Json(flow))
}

/// Which repo to sync.
#[derive(Debug, Default, Deserialize, utoipa::IntoParams)]
#[serde(deny_unknown_fields)]
#[into_params(parameter_in = Query)]
pub struct TicketSyncQuery {
    /// The repo's slug. Without it, every registered repo is synced.
    pub repo: Option<String>,
}

/// What the sync did, repo by repo.
#[derive(Debug, Serialize, Deserialize, utoipa::ToSchema)]
pub struct TicketSyncResponse {
    /// One per repo synced, in the order of `GET /api/repos`.
    pub repos: Vec<RepoSyncSummary>,
}

#[utoipa::path(
    post,
    path = "/api/tickets/sync",
    params(TicketSyncQuery),
    responses(
        (status = 200, description = "The sync of each repo: how many tickets were synced, added and marked closed, and `error` when a source failed. A failing repo doesn't stop the others", body = TicketSyncResponse),
        (status = 400, description = "There is an unknown parameter", body = ErrorResponse),
        (status = 403, description = "By a page of another origin, or under a `Host` the server doesn't answer for", body = ErrorResponse),
        (status = 404, description = "No repo has this slug", body = ErrorResponse),
        (status = 500, description = "Internal error: the repos couldn't be listed", body = ErrorResponse),
    ),
    tag = "tickets",
)]
/// Sync the tickets of every repo, or of one, now.
///
/// Answers when the sync is done, with each repo's counts. The repos are synced one after another,
/// as the server's timer syncs them. A repo that is being synced already, by the timer or another
/// request, isn't synced again: the request waits for that sync and gets its result. The sync goes
/// on when the client stops waiting; the same request again joins it while it runs, and starts a
/// new one once it has ended. A sync that added or closed a ticket emits `milestones_changed` on
/// `/api/events`. Takes no body. Same as `conductor tickets sync`.
pub async fn sync_tickets(
    State(state): State<AppState>,
    RequestCaller(caller): RequestCaller,
    Query(query): Query<TicketSyncQuery>,
) -> Result<Json<TicketSyncResponse>, ApiError> {
    let config = state.config.read().await.clone();
    // Its own connection: the shared one can be locked by a background job that runs git or gh.
    let asked = query.repo.clone();
    let repos = on_database(state.db_path.clone(), move |conn| {
        let manager = RepoManager::new(conn, &config);
        Ok(match &query.repo {
            Some(slug) => vec![manager.get_by_slug(slug)?],
            None => manager.list()?,
        })
    })
    .await?;
    let mut record = ActionRecord::default().with_detail(match &asked {
        Some(slug) => slug.clone(),
        None => "all repos".to_string(),
    });
    if asked.is_some() {
        record.repo_id = repos.first().map(|repo| repo.id.clone());
    }
    // A task of its own, so the repos after the one syncing are synced also when the client stops
    // waiting.
    let syncing = state.clone();
    let summaries = tokio::spawn(async move {
        let mut summaries = Vec::with_capacity(repos.len());
        for repo in repos {
            let outcome = syncing.ticket_syncs.sync(&syncing, repo).await;
            summaries.push(outcome.summary());
        }
        summaries
    })
    .await
    .map_err(|e| ApiError::Internal(format!("the ticket sync didn't finish: {e}")))?;
    let db_path = state.db_path.clone();
    crate::recorded::record(db_path, caller, QueueActionKind::TicketSync, record).await;
    Ok(Json(TicketSyncResponse { repos: summaries }))
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;
    use std::sync::Mutex;
    use std::time::Duration;

    use axum::body::Body;
    use axum::extract::ConnectInfo;
    use axum::http::Request;
    use conductor_core::test_helpers::{StubTicketFetch, TestDb};
    use http_body_util::BodyExt;
    use rusqlite::Connection;
    use serde_json::{json, Value};
    use tower::ServiceExt;

    use super::*;
    use crate::test_helpers::{empty_state, two_repos};

    const LOCALHOST: &str = "127.0.0.1:4000";

    /// A state over `repo-a` and `repo-b` whose syncs fetch with `fetch`.
    fn state_with(fetch: Arc<StubTicketFetch>) -> (TestDb, AppState) {
        let (db, state) = empty_state();
        let state = state.with_ticket_fetch(fetch);
        two_repos(&Connection::open(&state.db_path).unwrap());
        (db, state)
    }

    async fn post_sync(state: &AppState, query: &str, peer: &str) -> (u16, Value) {
        let mut request = Request::post(format!("{SYNC}{query}"))
            .body(Body::empty())
            .unwrap();
        let peer: SocketAddr = peer.parse().unwrap();
        request.extensions_mut().insert(ConnectInfo(peer));
        let keys = crate::auth::KeyCheck::open(&state.db_path).unwrap();
        let response = router(keys)
            .with_state(state.clone())
            .oneshot(request)
            .await
            .unwrap();
        let status = response.status().as_u16();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, body)
    }

    fn summary(repo: &str, repo_id: &str, synced: usize, error: Option<&str>) -> Value {
        json!({
            "repo": repo,
            "repo_id": repo_id,
            "synced": synced,
            "added": synced,
            "closed": 0,
            "error": error,
        })
    }

    #[tokio::test]
    async fn the_route_syncs_one_repo_or_all_with_their_counts() {
        let fetch = Arc::new(
            StubTicketFetch::default()
                .with_tickets("acme/a", &["1", "2"])
                .with_tickets("acme/b", &["5"]),
        );
        let (_db, state) = state_with(fetch.clone());

        let (status, one) = post_sync(&state, "?repo=repo-b", LOCALHOST).await;
        assert_eq!(status, 200, "{one}");
        assert_eq!(one, json!({"repos": [summary("repo-b", "rb", 1, None)]}));
        assert_eq!(fetch.fetches(), 1);

        let (status, all) = post_sync(&state, "", LOCALHOST).await;
        assert_eq!(status, 200, "{all}");
        let mut b_again = summary("repo-b", "rb", 1, None);
        b_again["added"] = 0.into();
        assert_eq!(
            all,
            json!({"repos": [summary("repo-a", "ra", 2, None), b_again]})
        );
        assert_eq!(fetch.fetches(), 3);
    }

    #[tokio::test]
    async fn a_failing_repo_has_its_error_beside_the_others_counts() {
        let fetch = Arc::new(
            StubTicketFetch::default()
                .failing("acme/a", "no access to acme/a")
                .with_tickets("acme/b", &["5", "6"]),
        );
        let (_db, state) = state_with(fetch);
        let (status, all) = post_sync(&state, "", LOCALHOST).await;
        assert_eq!(status, 200, "{all}");
        let failed = &all["repos"][0];
        assert_eq!(failed["repo"], "repo-a", "{all}");
        assert_eq!(failed["synced"], 0, "{all}");
        let error = failed["error"].as_str().unwrap();
        assert!(
            error.starts_with("github: ") && error.contains("no access to acme/a"),
            "{error}"
        );
        assert_eq!(all["repos"][1], summary("repo-b", "rb", 2, None));
    }

    #[tokio::test]
    async fn an_unknown_repo_or_parameter_is_refused() {
        let fetch = Arc::new(StubTicketFetch::default());
        let (_db, state) = state_with(fetch.clone());
        let (status, _) = post_sync(&state, "?repo=nope", LOCALHOST).await;
        assert_eq!(status, 404);
        let (status, _) = post_sync(&state, "?typo=1", LOCALHOST).await;
        assert_eq!(status, 400);
        assert_eq!(fetch.fetches(), 0);
    }

    /// On a server without a key, the key check in front of every route refuses the sync, a
    /// change, from anyone (#4538): here from another machine. The router alone lets an open
    /// caller through, so the check is put in front of it as the server does.
    #[tokio::test]
    async fn a_caller_from_another_machine_without_a_key_is_refused_and_nothing_is_fetched() {
        use crate::auth::{NO_KEY_MESSAGE, SERVER_HAS_NO_KEY};
        let fetch = Arc::new(StubTicketFetch::default().with_tickets("acme/a", &["1"]));
        let (_db, state) = state_with(fetch.clone());
        let mut request = Request::post(SYNC).body(Body::empty()).unwrap();
        let other: SocketAddr = "192.168.1.100:4000".parse().unwrap();
        request.extensions_mut().insert(ConnectInfo(other));
        let keys = crate::auth::KeyCheck::open(&state.db_path).unwrap();
        let response = crate::auth::with_auth(router(keys.clone()), keys)
            .with_state(state.clone())
            .oneshot(request)
            .await
            .unwrap();
        assert_eq!(response.status(), 401);
        assert_eq!(response.headers()["www-authenticate"], "Bearer");
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        let refused = crate::error::error_body(SERVER_HAS_NO_KEY, NO_KEY_MESSAGE);
        assert_eq!(body, refused);
        assert_eq!(fetch.fetches(), 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn two_requests_at_once_for_one_repo_fetch_once() {
        let (started_tx, started_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let (started_tx, release_rx) = (Mutex::new(started_tx), Mutex::new(release_rx));
        let fetch = Arc::new(
            StubTicketFetch::default()
                .with_tickets("acme/a", &["1"])
                .during_fetch(move |_| {
                    started_tx.lock().unwrap().send(()).unwrap();
                    release_rx.lock().unwrap().recv().unwrap();
                }),
        );
        let (_db, state) = state_with(fetch.clone());

        let first_state = state.clone();
        let first =
            tokio::spawn(async move { post_sync(&first_state, "?repo=repo-a", LOCALHOST).await });
        crate::timings::spawn_blocking(move || started_rx.recv().unwrap())
            .await
            .unwrap();
        let second_state = state.clone();
        let second =
            tokio::spawn(async move { post_sync(&second_state, "?repo=repo-a", LOCALHOST).await });
        // The first fetch is held open until the second request has joined it.
        while state.ticket_syncs.waiting("ra") < 2 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        release_tx.send(()).unwrap();

        let (first, second) = (first.await.unwrap(), second.await.unwrap());
        assert_eq!(first.0, 200, "{}", first.1);
        assert_eq!(first, second);
        assert_eq!(
            first.1,
            json!({"repos": [summary("repo-a", "ra", 1, None)]})
        );
        assert_eq!(fetch.fetches(), 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn no_database_connection_or_lock_is_held_during_a_fetch() {
        let (db, state) = empty_state();
        let path = db.path().to_path_buf();
        let probes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = probes.clone();
        let fetch = Arc::new(
            StubTicketFetch::default()
                .with_tickets("acme/a", &["1"])
                .with_tickets("acme/b", &["1"])
                .during_fetch(move |_| {
                    let other = Connection::open(&path).unwrap();
                    other.busy_timeout(Duration::ZERO).unwrap();
                    other
                        .execute_batch(
                            "BEGIN IMMEDIATE; UPDATE repos SET slug = slug WHERE id = 'ra'; COMMIT;",
                        )
                        .expect("another connection can take the write lock during a fetch");
                    counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }),
        );
        let state = state.with_ticket_fetch(fetch.clone());
        two_repos(&Connection::open(&state.db_path).unwrap());
        // The sync never takes the shared connection behind the API: it would wait for it forever.
        let _shared = state.db.lock().await;

        let (status, all) =
            tokio::time::timeout(Duration::from_secs(30), post_sync(&state, "", LOCALHOST))
                .await
                .expect("the sync doesn't wait for the shared connection");
        assert_eq!(status, 200, "{all}");
        assert_eq!(fetch.fetches(), 2);
        assert_eq!(probes.load(std::sync::atomic::Ordering::SeqCst), 2);
    }
}
