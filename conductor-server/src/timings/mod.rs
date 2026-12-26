//! What every request costs (#4072): its time, the bytes of its answer and the SQLite statements
//! it ran, per route template, and who asked from which page. The middleware
//! ([`middleware::measure`]) measures, [`Timings`] keeps the numbers since the server started, and
//! `GET /api/debug/timings` ([`report`]) reports them.
//!
//! Statements are counted by `conductor_core::db::statements`: the middleware sets a counter for
//! the request each time it runs the handler ([`Counted`]), and [`spawn_blocking`] carries it into
//! blocking work. A request path must use [`spawn_blocking`], not `tokio::task::spawn_blocking`,
//! or its statements there aren't counted. What runkon-http runs on threads of its own can't be
//! seen, so the routes runkon answers alone show fewer statements than they run.

pub mod middleware;
pub mod pattern;
pub mod report;
pub mod stats;

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use conductor_core::db::{current_statement_sink, with_statement_sink};

use pattern::Pattern;
use stats::{LiveStats, Measured, RouteStats};

/// The route of a request no route matched.
pub const UNMATCHED: &str = "unmatched";

/// The numbers kept since the server started. Behind one mutex, held only to add or copy.
#[derive(Debug)]
pub struct Timings {
    started: Instant,
    started_at: DateTime<Utc>,
    slow: Duration,
    inner: Mutex<Inner>,
}

#[derive(Debug, Default)]
pub(crate) struct Inner {
    pub(crate) routes: BTreeMap<(String, String), RouteStats>,
    pub(crate) live: LiveStats,
    pub(crate) pattern: Pattern,
}

impl Default for Timings {
    fn default() -> Self {
        Self::new(conductor_core::config::DEFAULT_SLOW_REQUEST_MS)
    }
}

impl Timings {
    /// Timings from now, logging a request that takes `slow_request_ms` or more.
    pub fn new(slow_request_ms: u64) -> Self {
        Self {
            started: Instant::now(),
            started_at: Utc::now(),
            slow: Duration::from_millis(slow_request_ms),
            inner: Mutex::default(),
        }
    }

    pub fn slow_request_ms(&self) -> u64 {
        self.slow.as_millis() as u64
    }

    /// Whether a request that took `elapsed` is logged as slow.
    pub fn is_slow(&self, elapsed: Duration) -> bool {
        elapsed >= self.slow
    }

    pub fn started(&self) -> Instant {
        self.started
    }

    pub fn started_at(&self) -> DateTime<Utc> {
        self.started_at
    }

    pub(crate) fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        // A panic while held leaves only numbers behind: keep using them.
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn record(&self, m: &Measured) {
        self.lock()
            .routes
            .entry((m.route.clone(), m.method.clone()))
            .or_default()
            .record(m);
    }

    /// The numbers of `route` and `method`, for tests.
    pub fn route(&self, route: &str, method: &str) -> Option<RouteStats> {
        self.lock()
            .routes
            .get(&(route.to_string(), method.to_string()))
            .cloned()
    }

    /// The live-event stream's numbers.
    pub fn live(&self) -> LiveStats {
        self.lock().live.clone()
    }
}

/// A future that counts, in `sink`, the statements run on this thread while it is polled.
pub struct Counted<F> {
    inner: Pin<Box<F>>,
    sink: Arc<AtomicU64>,
}

impl<F: Future> Counted<F> {
    pub fn new(inner: F, sink: Arc<AtomicU64>) -> Self {
        Self {
            inner: Box::pin(inner),
            sink,
        }
    }
}

impl<F: Future> Future for Counted<F> {
    type Output = F::Output;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<F::Output> {
        let this = &mut *self;
        let sink = Arc::clone(&this.sink);
        with_statement_sink(&sink, || this.inner.as_mut().poll(cx))
    }
}

/// `tokio::task::spawn_blocking`, with the statements `f` runs counted for the request that
/// spawns it. Every request path uses this one.
pub fn spawn_blocking<F, R>(f: F) -> tokio::task::JoinHandle<R>
where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
{
    let sink = current_statement_sink();
    tokio::task::spawn_blocking(move || match sink {
        Some(sink) => with_statement_sink(&sink, f),
        None => f(),
    })
}
