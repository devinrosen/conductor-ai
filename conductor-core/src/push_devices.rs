//! The iPhone app's devices that take Apple push from the API server (#4045).
//!
//! A device registers with `POST /api/push/devices`: its APNs token, the APNs environment it
//! belongs to, the kinds of push it wants and an optional `server_ref`, its own name for this
//! server, which every push to it repeats. Registering the same token again replaces its whole
//! entry. `push_devices` (migration 121) holds them; all SQL on the table is here.
//!
//! [`validate`] checks what a client sends against [`PUSH_KINDS`]. The store itself takes any
//! kind, so a new kind needs no change here beyond the list.

use chrono::{DateTime, SecondsFormat, Utc};
use rusqlite::{named_params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use crate::db::query_collect;
use crate::error::{ConductorError, Result};

/// The kinds of push a device can take: what needs the person, and idle spells.
pub const PUSH_KINDS: &[&str] = &[KIND_NEEDS_YOU, KIND_IDLE];
/// `needs_you.waiting` and `needs_you.done`.
pub const KIND_NEEDS_YOU: &str = "needs_you";
/// `conductor.idle` and `conductor.busy`.
pub const KIND_IDLE: &str = "idle";
/// The longest `server_ref`, in characters.
pub const SERVER_REF_MAX_CHARS: usize = 64;
/// The longest device token, in characters. APNs tokens are 64 hex characters today; Apple says
/// they may grow.
const TOKEN_MAX_CHARS: usize = 200;

/// The APNs environment a device token belongs to: a development build's tokens go to the
/// sandbox.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum PushEnvironment {
    Development,
    Production,
}

impl PushEnvironment {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Development => "development",
            Self::Production => "production",
        }
    }

    fn parse(s: &str) -> Option<Self> {
        match s {
            "development" => Some(Self::Development),
            "production" => Some(Self::Production),
            _ => None,
        }
    }
}

/// A registered device.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct PushDevice {
    /// The APNs device token, in lowercase hex.
    pub token: String,
    pub environment: PushEnvironment,
    /// The kinds of push it takes: `needs_you`, `idle`. Empty takes none.
    pub kinds: Vec<String>,
    /// The device's own name for this server, repeated as `server_ref` in every push to it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_ref: Option<String>,
    /// RFC 3339: when the token was first registered.
    pub created_at: String,
    /// RFC 3339: when it was last registered.
    pub updated_at: String,
}

impl PushDevice {
    /// Whether the device takes pushes of `kind`.
    pub fn takes(&self, kind: &str) -> bool {
        self.kinds.iter().any(|k| k == kind)
    }
}

/// The kinds a device takes when it names none: all of them.
pub fn default_kinds() -> Vec<String> {
    PUSH_KINDS.iter().map(|k| k.to_string()).collect()
}

/// The token as it is stored: trimmed, in lowercase.
pub fn normalize_token(token: &str) -> String {
    token.trim().to_ascii_lowercase()
}

/// Check what a client registers: a token of hex digits, only kinds of [`PUSH_KINDS`] (an unknown
/// one is named), and a `server_ref` of at most [`SERVER_REF_MAX_CHARS`] characters.
pub fn validate(token: &str, kinds: &[String], server_ref: Option<&str>) -> Result<()> {
    let token = normalize_token(token);
    if token.is_empty() {
        return Err(ConductorError::InvalidInput(
            "the device token is empty".into(),
        ));
    }
    if token.chars().count() > TOKEN_MAX_CHARS || !token.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(ConductorError::InvalidInput(format!(
            "the device token must be hex digits, at most {TOKEN_MAX_CHARS}"
        )));
    }
    if let Some(unknown) = kinds.iter().find(|k| !PUSH_KINDS.contains(&k.as_str())) {
        return Err(ConductorError::InvalidInput(format!(
            "unknown push kind `{unknown}`: the kinds are {}",
            PUSH_KINDS.join(", ")
        )));
    }
    if let Some(server_ref) = server_ref {
        let n = server_ref.chars().count();
        if n > SERVER_REF_MAX_CHARS {
            return Err(ConductorError::InvalidInput(format!(
                "server_ref is {n} characters: at most {SERVER_REF_MAX_CHARS}"
            )));
        }
    }
    Ok(())
}

/// [`validate`], then [`store`].
pub fn register(
    conn: &Connection,
    token: &str,
    environment: PushEnvironment,
    kinds: &[String],
    server_ref: Option<&str>,
    now: DateTime<Utc>,
) -> Result<PushDevice> {
    validate(token, kinds, server_ref)?;
    store(conn, token, environment, kinds, server_ref, now)
}

/// Store the device `token`, replacing its whole entry when it is there already but keeping when
/// it was first registered. It takes any kind: [`register`] checks them.
pub fn store(
    conn: &Connection,
    token: &str,
    environment: PushEnvironment,
    kinds: &[String],
    server_ref: Option<&str>,
    now: DateTime<Utc>,
) -> Result<PushDevice> {
    let token = normalize_token(token);
    let mut unique: Vec<&String> = Vec::new();
    for kind in kinds {
        if !unique.contains(&kind) {
            unique.push(kind);
        }
    }
    let kinds_json = serde_json::to_string(&unique)
        .map_err(|e| ConductorError::InvalidInput(format!("the kinds of a device: {e}")))?;
    let now = now.to_rfc3339_opts(SecondsFormat::Secs, true);
    conn.execute(
        "INSERT INTO push_devices (token, environment, kinds, server_ref, created_at, updated_at) \
         VALUES (:token, :env, :kinds, :server_ref, :now, :now) \
         ON CONFLICT(token) DO UPDATE SET environment = excluded.environment, \
         kinds = excluded.kinds, server_ref = excluded.server_ref, \
         updated_at = excluded.updated_at",
        named_params! {
            ":token": token,
            ":env": environment.as_str(),
            ":kinds": kinds_json,
            ":server_ref": server_ref,
            ":now": now,
        },
    )?;
    get(conn, &token)?.ok_or_else(|| {
        ConductorError::InvalidInput("the device just registered can't be read back".into())
    })
}

/// Remove the device `token`. `true` when it was registered.
pub fn remove(conn: &Connection, token: &str) -> Result<bool> {
    let changed = conn.execute(
        "DELETE FROM push_devices WHERE token = :token",
        named_params! { ":token": normalize_token(token) },
    )?;
    Ok(changed > 0)
}

const SELECT: &str =
    "SELECT token, environment, kinds, server_ref, created_at, updated_at FROM push_devices";

fn device_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<PushDevice> {
    let token: String = r.get(0)?;
    let environment: String = r.get(1)?;
    let kinds: String = r.get(2)?;
    let mut unreadable = false;
    let environment = PushEnvironment::parse(&environment).unwrap_or_else(|| {
        tracing::warn!(
            "the environment {environment:?} of push device {}… can't be read: it takes nothing",
            token.chars().take(8).collect::<String>()
        );
        unreadable = true;
        PushEnvironment::Production
    });
    let kinds = if unreadable {
        // Not sent to the wrong host, which would answer BadDeviceToken and remove it.
        Vec::new()
    } else {
        serde_json::from_str(&kinds).unwrap_or_else(|e| {
            tracing::warn!("the kinds of a push device can't be read ({e}): it takes none");
            Vec::new()
        })
    };
    Ok(PushDevice {
        token,
        environment,
        kinds,
        server_ref: r.get(3)?,
        created_at: r.get(4)?,
        updated_at: r.get(5)?,
    })
}

/// The device `token`, if it is registered.
pub fn get(conn: &Connection, token: &str) -> Result<Option<PushDevice>> {
    Ok(conn
        .query_row(
            &format!("{SELECT} WHERE token = :token"),
            named_params! { ":token": normalize_token(token) },
            device_from_row,
        )
        .optional()?)
}

/// Every registered device, by token.
pub fn list(conn: &Connection) -> Result<Vec<PushDevice>> {
    query_collect(
        conn,
        &format!("{SELECT} ORDER BY token"),
        [],
        device_from_row,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_helpers::{create_test_conn, t0};
    use chrono::Duration;

    const TOKEN: &str = "ABCDEF0123456789abcdef0123456789abcdef0123456789abcdef0123456789";

    fn kinds(k: &[&str]) -> Vec<String> {
        k.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn registering_again_replaces_every_column_and_keeps_created_at() {
        let conn = create_test_conn();
        let first = register(
            &conn,
            TOKEN,
            PushEnvironment::Development,
            &default_kinds(),
            Some("home"),
            t0(),
        )
        .unwrap();
        assert_eq!(first.token, TOKEN.to_ascii_lowercase());
        assert_eq!(first.kinds, kinds(&["needs_you", "idle"]));
        assert_eq!(first.server_ref.as_deref(), Some("home"));

        let later = t0() + Duration::hours(1);
        let second = register(
            &conn,
            TOKEN,
            PushEnvironment::Production,
            &kinds(&["idle"]),
            None,
            later,
        )
        .unwrap();
        assert_eq!(second.environment, PushEnvironment::Production);
        assert_eq!(second.kinds, kinds(&["idle"]));
        assert_eq!(second.server_ref, None);
        assert_eq!(second.created_at, first.created_at);
        assert_ne!(second.updated_at, first.updated_at);
        assert_eq!(list(&conn).unwrap(), vec![second]);
    }

    #[test]
    fn a_device_with_an_unreadable_environment_takes_nothing() {
        let conn = create_test_conn();
        register(
            &conn,
            TOKEN,
            PushEnvironment::Development,
            &kinds(&["idle"]),
            None,
            t0(),
        )
        .unwrap();
        // The table's CHECK refuses 'staging'; a row from a newer schema would get past it.
        conn.execute_batch(
            "PRAGMA ignore_check_constraints = ON; \
             UPDATE push_devices SET environment = 'staging'; \
             PRAGMA ignore_check_constraints = OFF;",
        )
        .unwrap();
        let device = list(&conn).unwrap().remove(0);
        assert!(!device.takes(KIND_IDLE));
        assert!(device.kinds.is_empty());
    }

    #[test]
    fn empty_kinds_are_stored_and_take_nothing() {
        let conn = create_test_conn();
        let device = register(&conn, TOKEN, PushEnvironment::Production, &[], None, t0()).unwrap();
        assert!(device.kinds.is_empty());
        assert!(!device.takes(KIND_IDLE));
        assert!(!device.takes(KIND_NEEDS_YOU));
    }

    #[test]
    fn an_unknown_kind_is_refused_by_its_name() {
        let conn = create_test_conn();
        let err = register(
            &conn,
            TOKEN,
            PushEnvironment::Production,
            &kinds(&["idle", "queue_done"]),
            None,
            t0(),
        )
        .unwrap_err();
        assert!(err.to_string().contains("`queue_done`"), "{err}");
        assert!(list(&conn).unwrap().is_empty());
    }

    #[test]
    fn a_long_server_ref_or_a_bad_token_is_refused() {
        let long = "x".repeat(SERVER_REF_MAX_CHARS + 1);
        assert!(validate(TOKEN, &[], Some(&long)).is_err());
        assert!(validate(TOKEN, &[], Some(&"x".repeat(SERVER_REF_MAX_CHARS))).is_ok());
        assert!(validate("", &[], None).is_err());
        assert!(validate("not-hex", &[], None).is_err());
    }

    #[test]
    fn the_store_takes_a_kind_validate_does_not_know() {
        let conn = create_test_conn();
        let device = store(
            &conn,
            TOKEN,
            PushEnvironment::Production,
            &kinds(&["queue_done", "queue_done"]),
            None,
            t0(),
        )
        .unwrap();
        assert_eq!(device.kinds, kinds(&["queue_done"]));
        assert!(device.takes("queue_done"));
    }

    #[test]
    fn remove_deletes_the_device_and_an_unknown_token_is_no_error() {
        let conn = create_test_conn();
        register(&conn, TOKEN, PushEnvironment::Production, &[], None, t0()).unwrap();
        assert!(remove(&conn, &TOKEN.to_ascii_uppercase()).unwrap());
        assert!(list(&conn).unwrap().is_empty());
        assert!(!remove(&conn, TOKEN).unwrap());
    }
}
