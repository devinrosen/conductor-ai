//! `GET /api/debug/timings`: what the requests since the server started cost, and who asked.

use std::collections::BTreeMap;
use std::net::SocketAddr;

use axum::extract::{ConnectInfo, State};
use axum::{Extension, Json};
use conductor_core::server_keys::Access;
use serde::Serialize;
use utoipa::ToSchema;

use super::Timings;
use crate::error::ApiError;
use crate::routes::ensure_local_without_key;
use crate::state::AppState;

/// The report since the server started.
#[derive(Debug, Serialize, ToSchema)]
pub struct TimingsReport {
    /// When the server started (ISO 8601).
    pub since: String,
    pub uptime_seconds: u64,
    /// This machine's load average over the last minute, `null` where it can't be read.
    pub load_average_1m: Option<f64>,
    /// `[server] slow_request_ms`: a request this slow or slower is logged at `warn`.
    pub slow_request_ms: u64,
    /// Per route template and method, sorted by route then method. The live-event stream isn't
    /// here: see `live_events`.
    pub routes: Vec<RouteTimings>,
    pub live_events: LiveEvents,
    /// Requests per client, page and route, sorted by client, page, route.
    pub clients: Vec<ClientRequests>,
    /// The same client asking for the same path again within 5 seconds, per client and route.
    pub repeats: Vec<Repeats>,
}

/// The numbers of one route template and method. Times, sizes and statements are read from
/// histograms, at most 10% off; `count` and the largest values are exact.
#[derive(Debug, Serialize, ToSchema)]
pub struct RouteTimings {
    /// The route template, such as `/api/workflows/runs/{id}`, or `unmatched`.
    pub route: String,
    pub method: String,
    pub count: u64,
    /// Requests per status code.
    pub statuses: BTreeMap<String, u64>,
    pub median_ms: f64,
    /// The time the slowest 5% take or more.
    pub p95_ms: f64,
    pub max_ms: f64,
    pub median_bytes: f64,
    pub max_bytes: u64,
    /// SQLite statements per request. What runkon-http runs on threads of its own isn't counted,
    /// so for the routes it answers this is a lower bound.
    pub median_statements: f64,
    pub max_statements: u64,
}

/// The live-event stream, `/api/events`.
#[derive(Debug, Serialize, ToSchema)]
pub struct LiveEvents {
    /// Streams open now.
    pub open: u64,
    /// Streams opened since the server started.
    pub connections_total: u64,
    /// Events sent on all streams, keep-alives left out.
    pub events_sent: u64,
    /// Bytes sent on all streams, keep-alives included.
    pub bytes: u64,
}

/// The requests of one client from one page to one route.
#[derive(Debug, Serialize, ToSchema)]
pub struct ClientRequests {
    /// The first product of the `User-Agent`, `unknown` without one, `other` past 50 clients.
    pub client: String,
    /// The page of a `Referer` of `conductor://<page>`; `null` when no page asked, `other` past
    /// 100 pages.
    pub page: Option<String>,
    pub route: String,
    pub count: u64,
    /// `count` over the minutes since the server started, at least one.
    pub per_minute: f64,
}

/// The repeats of one client on one route.
#[derive(Debug, Serialize, ToSchema)]
pub struct Repeats {
    pub client: String,
    pub route: String,
    /// Requests that repeated one of the client's within 5 seconds.
    pub count: u64,
    /// Up to 5 of the paths asked for again, with their queries.
    pub paths: Vec<RepeatedPath>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct RepeatedPath {
    pub path: String,
    pub count: u64,
}

/// The 1-minute load average, where the system has one.
pub fn load_average_1m() -> Option<f64> {
    #[cfg(unix)]
    {
        let mut loads = [0f64; 3];
        // SAFETY: getloadavg writes at most `nelem` doubles into the buffer it is given.
        let n = unsafe { libc::getloadavg(loads.as_mut_ptr(), 3) };
        if n >= 1 {
            return Some(loads[0]);
        }
        None
    }
    #[cfg(not(unix))]
    {
        None
    }
}

/// Microseconds as milliseconds, to the microsecond.
fn ms(us: f64) -> f64 {
    us.round() / 1000.0
}

impl Timings {
    /// The report as of now.
    pub fn report(&self) -> TimingsReport {
        let uptime = self.started().elapsed();
        let minutes = (uptime.as_secs_f64() / 60.0).max(1.0);
        let inner = self.lock();
        let routes = inner
            .routes
            .iter()
            .map(|((route, method), s)| RouteTimings {
                route: route.clone(),
                method: method.clone(),
                count: s.count(),
                statuses: s
                    .statuses
                    .iter()
                    .map(|(status, n)| (status.to_string(), *n))
                    .collect(),
                median_ms: ms(s.time_us.median()),
                p95_ms: ms(s.time_us.p95()),
                max_ms: ms(s.time_us.max() as f64),
                median_bytes: s.bytes.median(),
                max_bytes: s.bytes.max(),
                median_statements: s.statements.median(),
                max_statements: s.statements.max(),
            })
            .collect();
        let live = &inner.live;
        let live_events = LiveEvents {
            open: live.open,
            connections_total: live.connections_total,
            events_sent: live.events_sent,
            bytes: live.bytes,
        };
        let clients = inner
            .pattern
            .counts
            .iter()
            .map(|((client, page, route), count)| ClientRequests {
                client: client.clone(),
                page: page.clone(),
                route: route.clone(),
                count: *count,
                per_minute: ((*count as f64 / minutes) * 100.0).round() / 100.0,
            })
            .collect();
        let repeats = inner
            .pattern
            .repeats
            .iter()
            .map(|((client, route), r)| Repeats {
                client: client.clone(),
                route: route.clone(),
                count: r.count,
                paths: r
                    .paths
                    .iter()
                    .map(|(path, count)| RepeatedPath {
                        path: path.clone(),
                        count: *count,
                    })
                    .collect(),
            })
            .collect();
        TimingsReport {
            since: self.started_at().to_rfc3339(),
            uptime_seconds: uptime.as_secs(),
            load_average_1m: load_average_1m(),
            slow_request_ms: self.slow_request_ms(),
            routes,
            live_events,
            clients,
            repeats,
        }
    }
}

/// What the requests since the server started cost, per route, and who asked.
///
/// Per route template and method: the count, the median, slowest 5% and largest time, the median
/// and largest answer size and the SQLite statements per request. The live-event stream is
/// reported apart: how many are open, events and bytes sent. Then the requests per minute per
/// client (the first product of `User-Agent`), page (a `Referer` of `conductor://<page>`) and route,
/// and the repeats: the same client asking for the same path again within 5 seconds. Without a
/// server key, only requests from localhost are accepted; with one, a key in use may read it from
/// any machine.
#[utoipa::path(
    get,
    path = "/api/debug/timings",
    responses(
        (status = 200, description = "The timings since the server started", body = TimingsReport),
        (status = 400, description = "Without a server key, not called from localhost", body = crate::error::ErrorResponse),
    ),
    tag = "debug",
    extensions(("x-localhost-only" = json!(true))),
)]
pub async fn get_timings(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    caller: Option<Extension<Access>>,
    State(state): State<AppState>,
) -> Result<Json<TimingsReport>, ApiError> {
    ensure_local_without_key(caller.as_deref(), peer, "reading the timings")?;
    Ok(Json(state.timings.report()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::timings::stats::Measured;
    use std::time::Instant;

    #[test]
    fn the_report_has_every_measure_per_route_and_the_live_stream() {
        let timings = Timings::new(250);
        for (time_us, bytes, statements) in [(1_000, 100, 2), (2_000, 200, 4), (40_000, 300, 9)] {
            timings.record(&Measured {
                route: "/api/workflows/runs/{id}".into(),
                method: "GET".into(),
                status: 200,
                time_us,
                bytes,
                statements,
            });
        }
        {
            let mut inner = timings.lock();
            inner.live.open = 2;
            inner.live.connections_total = 3;
            inner.live.events_sent = 7;
            inner.live.bytes = 900;
            inner.pattern.note(
                "app/1".into(),
                Some("now".into()),
                "/api/needs-you",
                "/api/needs-you",
                Instant::now(),
            );
            inner.pattern.note(
                "app/1".into(),
                Some("now".into()),
                "/api/needs-you",
                "/api/needs-you",
                Instant::now(),
            );
        }
        let report = timings.report();
        assert_eq!(report.slow_request_ms, 250);
        assert_eq!(report.routes.len(), 1);
        let r = &report.routes[0];
        assert_eq!(r.route, "/api/workflows/runs/{id}");
        assert_eq!(r.count, 3);
        assert_eq!(r.statuses["200"], 3);
        assert!((r.median_ms - 2.0).abs() <= 0.2, "{}", r.median_ms);
        assert!((r.p95_ms - 40.0).abs() <= 4.0, "{}", r.p95_ms);
        assert_eq!(r.max_ms, 40.0);
        assert!((r.median_bytes - 200.0).abs() <= 20.0);
        assert_eq!(r.max_bytes, 300);
        assert_eq!(r.median_statements, 4.0);
        assert_eq!(r.max_statements, 9);
        assert_eq!(report.live_events.open, 2);
        assert_eq!(report.live_events.connections_total, 3);
        assert_eq!(report.live_events.events_sent, 7);
        assert_eq!(report.live_events.bytes, 900);
        assert_eq!(report.clients.len(), 1);
        assert_eq!(report.clients[0].client, "app/1");
        assert_eq!(report.clients[0].page.as_deref(), Some("now"));
        assert_eq!(report.clients[0].count, 2);
        // A server up for less than a minute counts as up for one.
        assert_eq!(report.clients[0].per_minute, 2.0);
        assert_eq!(report.repeats.len(), 1);
        assert_eq!(report.repeats[0].count, 1);
        assert_eq!(report.repeats[0].paths[0].path, "/api/needs-you");
    }
}
