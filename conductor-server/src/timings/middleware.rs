//! The middleware that measures every request ([`measure`]), and the bodies that count what is
//! sent.

use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Instant;

use axum::body::{Body, Bytes};
use axum::extract::{MatchedPath, Request, State};
use axum::http::{header, HeaderMap, HeaderName};
use axum::middleware::Next;
use axum::response::Response;
use conductor_core::db::with_statement_sink;
use http_body::{Frame, SizeHint};

use super::stats::{count_events, Measured};
use super::{pattern, Counted, Timings, UNMATCHED};

fn header_text(headers: &HeaderMap, name: HeaderName) -> Option<String> {
    headers
        .get(name)
        .map(|value| String::from_utf8_lossy(value.as_bytes()).into_owned())
}

fn is_event_stream(headers: &HeaderMap) -> bool {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with("text/event-stream"))
}

/// Middleware: measure the request. Its route is the template it matched ([`UNMATCHED`] for
/// none), its time runs until the answer's body is sent or the client goes, and its statements are
/// those the handler ran ([`Counted`], [`super::spawn_blocking`]). A live-event stream counts
/// apart, in [`super::stats::LiveStats`].
/// The method a request counts under: the standard ones as they are, any other token (a client
/// may send any) as `OTHER`, so the per-route map can't grow with what clients send.
fn method_key(method: &axum::http::Method) -> String {
    use axum::http::Method;
    let standard = [
        Method::GET,
        Method::POST,
        Method::PUT,
        Method::PATCH,
        Method::DELETE,
        Method::HEAD,
        Method::OPTIONS,
    ];
    if standard.contains(method) {
        method.to_string()
    } else {
        "OTHER".to_string()
    }
}

pub async fn measure(
    State(timings): State<Arc<Timings>>,
    request: Request,
    next: Next,
) -> Response {
    let start = Instant::now();
    let method = method_key(request.method());
    let route = request
        .extensions()
        .get::<MatchedPath>()
        .map(|m| m.as_str().to_string())
        .unwrap_or_else(|| UNMATCHED.to_string());
    let client =
        pattern::client_from(header_text(request.headers(), header::USER_AGENT).as_deref());
    let page = pattern::page_from(header_text(request.headers(), header::REFERER).as_deref());
    let path = request
        .uri()
        .path_and_query()
        .map(|p| p.as_str().to_string())
        .unwrap_or_else(|| request.uri().path().to_string());
    let (client, page) = timings
        .lock()
        .pattern
        .note(client, page, &route, &path, start);

    let sink = Arc::new(AtomicU64::new(0));
    let response = Counted::new(next.run(request), Arc::clone(&sink)).await;
    let status = response.status().as_u16();
    let streams = is_event_stream(response.headers());
    let (parts, body) = response.into_parts();
    let body = if streams {
        {
            let mut inner = timings.lock();
            inner.live.open += 1;
            inner.live.connections_total += 1;
        }
        Body::new(LiveBody {
            inner: body,
            timings,
        })
    } else {
        Body::new(MeasuredBody {
            inner: body,
            bytes: 0,
            sink,
            pending: Some(Pending {
                timings,
                route,
                method,
                status,
                start,
                client,
                page,
            }),
        })
    };
    Response::from_parts(parts, body)
}

/// What is recorded once the body is done.
struct Pending {
    timings: Arc<Timings>,
    route: String,
    method: String,
    status: u16,
    start: Instant,
    client: String,
    page: Option<String>,
}

/// An answer's body that counts its bytes, and records the request when it ends or is dropped.
struct MeasuredBody {
    inner: Body,
    bytes: u64,
    sink: Arc<AtomicU64>,
    pending: Option<Pending>,
}

impl MeasuredBody {
    fn finish(&mut self) {
        let Some(p) = self.pending.take() else {
            return;
        };
        let elapsed = p.start.elapsed();
        let measured = Measured {
            route: p.route,
            method: p.method,
            status: p.status,
            time_us: elapsed.as_micros().min(u128::from(u64::MAX)) as u64,
            bytes: self.bytes,
            statements: self.sink.load(Ordering::Relaxed),
        };
        if p.timings.is_slow(elapsed) {
            tracing::warn!(
                route = %measured.route,
                method = %measured.method,
                status = measured.status,
                ms = elapsed.as_millis() as u64,
                bytes = measured.bytes,
                statements = measured.statements,
                client = %p.client,
                page = p.page.as_deref().unwrap_or(""),
                "slow request: {} {} took {} ms",
                measured.method,
                measured.route,
                elapsed.as_millis()
            );
        }
        p.timings.record(&measured);
    }
}

impl http_body::Body for MeasuredBody {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, axum::Error>>> {
        let this = &mut *self;
        let sink = Arc::clone(&this.sink);
        let polled = with_statement_sink(&sink, || Pin::new(&mut this.inner).poll_frame(cx));
        match &polled {
            Poll::Ready(Some(Ok(frame))) => {
                if let Some(data) = frame.data_ref() {
                    this.bytes += data.len() as u64;
                }
            }
            Poll::Ready(Some(Err(_))) | Poll::Ready(None) => this.finish(),
            Poll::Pending => {}
        }
        polled
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

impl Drop for MeasuredBody {
    fn drop(&mut self) {
        self.finish();
    }
}

/// The live-event stream's body: counts its events and bytes, and the open streams.
struct LiveBody {
    inner: Body,
    timings: Arc<Timings>,
}

impl http_body::Body for LiveBody {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, axum::Error>>> {
        let polled = Pin::new(&mut self.inner).poll_frame(cx);
        if let Poll::Ready(Some(Ok(frame))) = &polled {
            if let Some(data) = frame.data_ref() {
                let events = count_events(data);
                let mut inner = self.timings.lock();
                inner.live.bytes += data.len() as u64;
                inner.live.events_sent += events;
            }
        }
        polled
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

impl Drop for LiveBody {
    fn drop(&mut self) {
        let mut inner = self.timings.lock();
        inner.live.open = inner.live.open.saturating_sub(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::timings::pattern::OTHER;
    use axum::http::StatusCode;
    use axum::response::sse::{Event, Sse};
    use axum::routing::get;
    use axum::{middleware, Router};
    use conductor_core::test_helpers::{create_test_conn, create_test_conn_fk_off};
    use std::convert::Infallible;
    use std::time::Duration;
    use tower::ServiceExt;

    fn select_count(conn: &rusqlite::Connection, n: usize) {
        for _ in 0..n {
            let _: i64 = conn
                .query_row("SELECT COUNT(*) FROM repos", [], |r| r.get(0))
                .unwrap();
        }
    }

    fn app(timings: &Arc<Timings>) -> Router {
        Router::new()
            .route("/items/{id}", get(|| async { "twelve bytes" }))
            .route(
                "/missing/{id}",
                get(|| async { (StatusCode::NOT_FOUND, "nope") }),
            )
            .route(
                "/work/{n}",
                get(
                    |axum::extract::Path(n): axum::extract::Path<usize>| async move {
                        // A connection that runs no statement of its own once its hook is on.
                        let conn = create_test_conn_fk_off();
                        select_count(&conn, n);
                        drop(conn);
                        tokio::task::yield_now().await;
                        crate::timings::spawn_blocking(move || {
                            select_count(&create_test_conn_fk_off(), n);
                        })
                        .await
                        .unwrap();
                        format!("{n}")
                    },
                ),
            )
            .route(
                "/events",
                get(|| async {
                    let stream = futures_util::stream::iter(vec![
                        Ok::<_, Infallible>(Event::default().event("one").data("{}")),
                        Ok(Event::default().event("two").data("{}")),
                    ]);
                    Sse::new(stream)
                }),
            )
            .layer(middleware::from_fn_with_state(Arc::clone(timings), measure))
    }

    async fn get_with(app: &Router, uri: &str, headers: &[(&str, &str)]) -> (StatusCode, Bytes) {
        let mut request = Request::get(uri);
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let response = app
            .clone()
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, bytes)
    }

    #[tokio::test]
    async fn requests_count_by_route_template_with_method_status_and_bytes() {
        let timings = Arc::new(Timings::default());
        let app = app(&timings);
        let (_, a) = get_with(&app, "/items/1", &[]).await;
        let (_, b) = get_with(&app, "/items/2", &[]).await;
        assert_eq!(a.len(), 12);
        assert_eq!(b.len(), 12);
        let items = timings.route("/items/{id}", "GET").unwrap();
        assert_eq!(items.count(), 2);
        assert_eq!(items.statuses[&200], 2);
        assert_eq!(items.bytes.max(), 12);
        assert_eq!(items.bytes.median(), 12.0);
        assert!(timings.route("/items/1", "GET").is_none());

        get_with(&app, "/missing/x", &[]).await;
        let missing = timings.route("/missing/{id}", "GET").unwrap();
        assert_eq!(missing.statuses[&404], 1);
        assert_eq!(missing.bytes.max(), 4);
    }

    #[tokio::test]
    async fn an_odd_method_counts_as_other() {
        let timings = Arc::new(Timings::default());
        let app = app(&timings);
        for m in ["FOO1", "FOO2", "TRACE"] {
            let request = Request::builder()
                .method(m)
                .uri("/items/1")
                .body(Body::empty())
                .unwrap();
            app.clone().oneshot(request).await.unwrap();
        }
        assert_eq!(timings.route("/items/{id}", "OTHER").unwrap().count(), 3);
        assert!(timings.route("/items/{id}", "FOO1").is_none());
    }

    #[tokio::test]
    async fn an_unmatched_request_counts_as_unmatched() {
        let timings = Arc::new(Timings::default());
        let app = app(&timings);
        let (status, _) = get_with(&app, "/no/such/route", &[]).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let unmatched = timings.route(UNMATCHED, "GET").unwrap();
        assert_eq!(unmatched.count(), 1);
        assert_eq!(unmatched.statuses[&404], 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn statements_on_the_worker_and_in_spawn_blocking_are_counted() {
        let timings = Arc::new(Timings::default());
        let app = app(&timings);
        get_with(&app, "/work/3", &[]).await;
        let work = timings.route("/work/{n}", "GET").unwrap();
        assert_eq!(work.statements.max(), 6);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn concurrent_requests_keep_their_own_counts() {
        let timings = Arc::new(Timings::default());
        let app = app(&timings);
        let mut tasks = Vec::new();
        for _ in 0..8 {
            for n in [1usize, 5] {
                let app = app.clone();
                tasks.push(tokio::spawn(async move {
                    get_with(&app, &format!("/work/{n}"), &[]).await;
                }));
            }
        }
        for task in tasks {
            task.await.unwrap();
        }
        // Statements other tasks run while one waits aren't counted for it: each request ran
        // `2n`, so the counts are exactly 2 and 10.
        let work = timings.route("/work/{n}", "GET").unwrap();
        assert_eq!(work.count(), 16);
        assert_eq!(work.statements.quantile(0.0), 2.0);
        assert_eq!(work.statements.max(), 10);
        assert_eq!(work.statements.median(), 2.0);
        assert_eq!(work.statements.quantile(0.51), 10.0);
    }

    #[tokio::test]
    async fn statements_outside_a_request_count_for_none() {
        let timings = Arc::new(Timings::default());
        let app = app(&timings);
        select_count(&create_test_conn(), 3);
        get_with(&app, "/items/1", &[]).await;
        let items = timings.route("/items/{id}", "GET").unwrap();
        assert_eq!(items.statements.max(), 0);
    }

    #[tokio::test]
    async fn the_live_event_stream_counts_apart() {
        let timings = Arc::new(Timings::default());
        let app = app(&timings);
        let response = app
            .clone()
            .oneshot(Request::get("/events").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(timings.live().open, 1);
        assert_eq!(timings.live().connections_total, 1);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let live = timings.live();
        assert_eq!(live.open, 0, "the stream closed when its body dropped");
        assert_eq!(live.events_sent, 2);
        assert_eq!(live.bytes, bytes.len() as u64);
        assert!(timings.route("/events", "GET").is_none());
    }

    #[tokio::test]
    async fn the_client_and_page_come_from_the_headers() {
        let timings = Arc::new(Timings::default());
        let app = app(&timings);
        get_with(
            &app,
            "/items/1",
            &[
                ("user-agent", "ConductorMac/1.4 (macOS)"),
                ("referer", "conductor://history/run/01ABC?x=1"),
            ],
        )
        .await;
        get_with(&app, "/items/2", &[]).await;
        get_with(&app, "/items/3", &[("referer", "https://example.com/now")]).await;
        let long = "x".repeat(300);
        get_with(&app, "/items/4", &[("user-agent", &long)]).await;
        get_with(&app, "/items/5", &[("user-agent", "we<ird>;app/1")]).await;
        let inner = timings.lock();
        let counts = &inner.pattern.counts;
        let route = "/items/{id}".to_string();
        assert_eq!(
            counts[&(
                "ConductorMac/1.4".into(),
                Some("history".into()),
                route.clone()
            )],
            1
        );
        assert_eq!(counts[&("unknown".into(), None, route.clone())], 2);
        assert_eq!(counts[&("x".repeat(64), None, route.clone())], 1);
        assert_eq!(counts[&("we_ird__app/1".into(), None, route.clone())], 1);
        assert!(!counts.keys().any(|(c, _, _)| c == OTHER));
    }

    #[tokio::test]
    async fn a_repeat_is_named_with_its_path() {
        let timings = Arc::new(Timings::default());
        let app = app(&timings);
        get_with(&app, "/items/1?x=1", &[("user-agent", "app/1")]).await;
        get_with(&app, "/items/1?x=1", &[("user-agent", "app/1")]).await;
        get_with(&app, "/items/2", &[("user-agent", "app/1")]).await;
        let inner = timings.lock();
        let repeats = &inner.pattern.repeats[&("app/1".to_string(), "/items/{id}".to_string())];
        assert_eq!(repeats.count, 1);
        assert_eq!(repeats.paths["/items/1?x=1"], 1);
    }

    #[test]
    fn a_request_at_the_threshold_or_above_is_slow() {
        let timings = Timings::new(500);
        assert_eq!(timings.slow_request_ms(), 500);
        assert!(!timings.is_slow(Duration::from_millis(499)));
        assert!(timings.is_slow(Duration::from_millis(500)));
        assert!(timings.is_slow(Duration::from_secs(3)));
        assert!(Timings::new(1).is_slow(Duration::from_millis(1)));
    }

    #[tokio::test]
    async fn a_slow_request_is_still_recorded() {
        let timings = Arc::new(Timings::new(1));
        let app = Router::new()
            .route(
                "/slow",
                get(|| async {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                    "done"
                }),
            )
            .layer(middleware::from_fn_with_state(
                Arc::clone(&timings),
                measure,
            ));
        get_with(&app, "/slow", &[]).await;
        let slow = timings.route("/slow", "GET").unwrap();
        assert!(slow.time_us.max() >= 5_000, "{}", slow.time_us.max());
    }
}
