//! `GET /api/caller`: which key the caller holds and its role, or that the server has no key.

use axum::{Extension, Json};
use conductor_core::server_keys::{Access, KeyRole};
use serde::Serialize;

use crate::error::{ApiError, ErrorResponse};

/// Who is calling, as the key check in front of every route found.
#[derive(Debug, Serialize, PartialEq, Eq, utoipa::ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CallerResponse {
    /// A key in use.
    Key {
        /// The key's id, the one in `conductor server key list`. An app tells keys apart by it:
        /// the name of a revoked key can be used again.
        id: String,
        /// The key's name, to show.
        name: String,
        /// What the key may do: `person` everything, `machine` only read.
        role: KeyRole,
    },
    /// The server has never had a key: answered only to its own machine, since it takes no
    /// changes and answers reads only from there.
    OpenServer,
}

impl CallerResponse {
    /// The answer for `caller`. `None` when the key check didn't let it in, or didn't run: then
    /// nothing says who is calling, and the server must not guess.
    fn of(caller: Option<&Access>) -> Option<Self> {
        match caller? {
            Access::Open => Some(CallerResponse::OpenServer),
            Access::Key(holder) => Some(CallerResponse::Key {
                id: holder.id.clone(),
                name: holder.name.clone(),
                role: holder.role,
            }),
            Access::Refused => None,
        }
    }
}

#[utoipa::path(
    get,
    path = "/api/caller",
    responses(
        (status = 200, description = "The key the request brings (`kind` is `key`, with its `id`, `name` and `role`), or `{\"kind\": \"open_server\"}` only to this machine, on a server that has never had a key (anyone else gets a 401 `server_has_no_key`)", body = CallerResponse),
        (status = 500, description = "The key check didn't run, so nothing says who is calling", body = ErrorResponse),
    ),
    tag = "server",
)]
/// Say which key the caller holds, and its role.
///
/// Either kind of key may call it. An app tells keys apart by `id`, the one in `conductor server
/// key list`, since the name of a revoked key can be used again; `name` is only shown. `role`
/// says what the key may do: `person` everything, `machine` only read.
pub async fn get_caller(
    caller: Option<Extension<Access>>,
) -> Result<Json<CallerResponse>, ApiError> {
    CallerResponse::of(caller.as_deref())
        .map(Json)
        .ok_or_else(|| ApiError::Internal("the server key check didn't run".into()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use conductor_core::server_keys::KeyHolder;

    #[test]
    fn a_key_of_either_role_answers_its_id_name_and_role() {
        for (role, name) in [(KeyRole::Person, "person"), (KeyRole::Machine, "machine")] {
            let holder = KeyHolder {
                id: "01MB0A7Q2M".into(),
                name: "iPhone".into(),
                role,
            };
            let answer = CallerResponse::of(Some(&Access::Key(holder))).unwrap();
            let expected = serde_json::json!({
                "kind": "key",
                "id": "01MB0A7Q2M",
                "name": "iPhone",
                "role": name,
            });
            assert_eq!(serde_json::to_value(answer).unwrap(), expected);
        }
    }

    #[test]
    fn a_server_without_a_key_answers_open_server() {
        let answer = CallerResponse::of(Some(&Access::Open)).unwrap();
        assert_eq!(
            serde_json::to_value(answer).unwrap(),
            serde_json::json!({"kind": "open_server"})
        );
    }

    #[test]
    fn no_check_or_a_refused_caller_is_never_open_server() {
        assert_eq!(CallerResponse::of(None), None);
        assert_eq!(CallerResponse::of(Some(&Access::Refused)), None);
    }
}
