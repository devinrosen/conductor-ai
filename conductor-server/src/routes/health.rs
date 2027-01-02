use axum::Json;
use serde::Serialize;

/// The level of the API, which the iPhone app compares against the minimum it needs.
///
/// Bump it by one in the same PR as any change the app must know about: a new route it
/// depends on, or a changed or removed response field or shape. An additive change the
/// app can ignore needs no bump. The level only ever increases.
///
/// Level 2 has the pool routes and `pools_changed` (#4038). In level 3 a pool's `capacity` can be
/// `null`: the `external` pool has no limit (#4274). Level 4 has runkon's routes that change the
/// queue in place of conductor's `retry`, `move`, `pause` and `resume` (#4148). Level 5 has the
/// milestone routes and `milestones_changed` (#4323). Level 6 has the routes that add and remove
/// repos and `repos_changed` (#4586). Level 7 has the routes that delete worktrees and
/// `worktrees_changed` (#4827).
pub const API_LEVEL: u32 = 7;

#[derive(Serialize, utoipa::ToSchema)]
pub struct HealthResponse {
    /// Always `"ok"`.
    pub status: &'static str,
    /// The short git SHA of the build, kept for existing readers. It is not the release
    /// version: read `release` for that.
    pub version: &'static str,
    /// The commit time of the build (ISO 8601).
    pub built_at: &'static str,
    /// The conductor release version, for example `0.34.2`.
    pub release: &'static str,
    /// The API level, which the app compares against the minimum it needs. It increases
    /// with each change the app must know about.
    pub api: u32,
}

/// Check that the server is up, and which build it is.
#[utoipa::path(
    get,
    path = "/health",
    responses(
        (status = 200, description = "Service is healthy", body = HealthResponse),
    ),
    tag = "health",
    security(()),
)]
pub async fn health() -> Json<HealthResponse> {
    let info = conductor_core::build_info::get();
    Json(HealthResponse {
        status: "ok",
        version: info.git_sha,
        built_at: info.commit_time,
        release: env!("CARGO_PKG_VERSION"),
        api: API_LEVEL,
    })
}
