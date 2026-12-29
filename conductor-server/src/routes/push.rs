//! The iPhone app's devices for Apple push (#4045): registering one, and removing it.
//!
//! Without `[notifications.apns]` nothing is pushed, and both routes answer 501, so the app falls
//! back to its local notifications.

use axum::extract::rejection::JsonRejection;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::{Extension, Json};
use conductor_core::error::{ConductorError, Result as CoreResult};
use conductor_core::push_devices::{self, PushDevice, PushEnvironment};
use conductor_core::queue::{ActionRecord, QueueActionKind};
use conductor_core::server_keys::Access;
use serde::Deserialize;

use crate::error::{ApiError, ErrorResponse};
use crate::state::AppState;

/// The device to register.
#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct RegisterDevice {
    /// The APNs device token, in hex.
    pub token: String,
    /// `development` for a development build, whose pushes go to the APNs sandbox; else
    /// `production`.
    pub environment: PushEnvironment,
    /// The kinds of push it takes: `needs_you` and `idle`. Both when left out; an empty list
    /// takes none.
    #[serde(default)]
    pub kinds: Option<Vec<String>>,
    /// The device's own name for this server, at most 64 characters, repeated as `server_ref` in
    /// every push to it.
    #[serde(default)]
    pub server_ref: Option<String>,
}

/// 501 unless `[notifications.apns]` is set.
async fn ensure_configured(state: &AppState) -> Result<(), ApiError> {
    if state.config.read().await.notifications.apns.is_some() {
        return Ok(());
    }
    Err(ApiError::NotImplemented(
        "Apple push isn't configured: set [notifications.apns] in config.toml".into(),
    ))
}

/// An invalid device is a 422, with what is wrong.
fn invalid_to_422(err: ConductorError) -> ApiError {
    match err {
        ConductorError::InvalidInput(msg) => ApiError::UnprocessableEntity(msg),
        other => ApiError::Core(other),
    }
}

#[utoipa::path(
    post,
    path = "/api/push/devices",
    request_body = RegisterDevice,
    responses(
        (status = 200, description = "The device as registered", body = PushDevice),
        (status = 422, description = "A body that can't be read, a token that isn't hex, an unknown kind (named) or a `server_ref` over 64 characters", body = ErrorResponse),
        (status = 501, description = "Apple push isn't configured (`[notifications.apns]`)", body = ErrorResponse),
        (status = 500, description = "Internal error", body = ErrorResponse),
    ),
    tag = "push",
)]
/// Register a device for Apple push.
///
/// The server sends the device an alert when an idle spell begins and a background push when it
/// ends (kind `idle`), and an alert for each request that needs the person and a background push
/// when it is done (kind `needs_you`). Registering the same token again replaces its whole entry:
/// environment, kinds and `server_ref`. Every push to the device carries its `server_ref` in the
/// custom data, so an app with several servers can say which one it is from.
pub async fn register_device(
    State(state): State<AppState>,
    access: Option<Extension<Access>>,
    body: Result<Json<RegisterDevice>, JsonRejection>,
) -> Result<Json<PushDevice>, ApiError> {
    let caller = crate::recorded::caller_of(access.as_deref());
    ensure_configured(&state).await?;
    let Json(body) = body.map_err(|e| ApiError::UnprocessableEntity(e.body_text()))?;
    let kinds = body.kinds.unwrap_or_else(push_devices::default_kinds);
    let db_path = state.db_path.clone();
    let device = crate::timings::spawn_blocking(move || -> CoreResult<PushDevice> {
        let conn = conductor_core::db::open_database(&db_path)?;
        let device = push_devices::register(
            &conn,
            &body.token,
            body.environment,
            &kinds,
            body.server_ref.as_deref(),
            chrono::Utc::now(),
        )?;
        // Never the token (#4536): the environment alone.
        let mut record = ActionRecord::default();
        if let Ok(serde_json::Value::String(environment)) = serde_json::to_value(body.environment)
        {
            record = record.with_detail(environment);
        }
        crate::recorded::record_on(&conn, &caller, QueueActionKind::PushDeviceAdd, record);
        Ok(device)
    })
    .await?
    .map_err(invalid_to_422)?;
    Ok(Json(device))
}

#[utoipa::path(
    delete,
    path = "/api/push/devices/{token}",
    params(("token" = String, Path, description = "The APNs device token")),
    responses(
        (status = 204, description = "The device is no longer registered, also when it wasn't"),
        (status = 501, description = "Apple push isn't configured (`[notifications.apns]`)", body = ErrorResponse),
        (status = 500, description = "Internal error", body = ErrorResponse),
    ),
    tag = "push",
)]
/// Remove a device: it gets no more pushes. A token that isn't registered is no error.
pub async fn remove_device(
    State(state): State<AppState>,
    access: Option<Extension<Access>>,
    Path(token): Path<String>,
) -> Result<StatusCode, ApiError> {
    let caller = crate::recorded::caller_of(access.as_deref());
    ensure_configured(&state).await?;
    let db_path = state.db_path.clone();
    crate::timings::spawn_blocking(move || -> CoreResult<bool> {
        let conn = conductor_core::db::open_database(&db_path)?;
        let removed = push_devices::remove(&conn, &token)?;
        // Never the token (#4536).
        let record = ActionRecord::default();
        crate::recorded::record_on(&conn, &caller, QueueActionKind::PushDeviceRemove, record);
        Ok(removed)
    })
    .await??;
    Ok(StatusCode::NO_CONTENT)
}
