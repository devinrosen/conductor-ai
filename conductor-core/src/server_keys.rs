//! The API server's named keys (#4533, [design](../../docs/design/server-keys.md)).
//!
//! A key is [`KEY_PREFIX`] and 32 random bytes in hex, made for one device or machine and named
//! for it. A `person` key may do everything, a `machine` key only read. Only the key's SHA-256
//! digest ([`digest_of`]) is stored: the key itself is shown once, when it is made, and never
//! again. A revoked key keeps its row, and its name can be used for a new key.
//!
//! This module has all SQL on the `server_keys` table. The server doesn't check the keys yet.

use std::fmt;
use std::str::FromStr;

use chrono::{DateTime, SecondsFormat, Utc};
use rusqlite::{named_params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::db::query_collect;
use crate::error::{ConductorError, Result};
use crate::queue::watch::{authorize, AgentAction};
use crate::queue::Caller;

/// What every key starts with.
pub const KEY_PREFIX: &str = "cdk_";

/// What a key may do.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "lowercase")]
pub enum KeyRole {
    /// Everything: a person's device.
    Person,
    /// Only read: a machine's.
    Machine,
}

impl KeyRole {
    /// The role as it is stored and shown: `person` or `machine`.
    pub fn name(self) -> &'static str {
        match self {
            KeyRole::Person => "person",
            KeyRole::Machine => "machine",
        }
    }
}

impl fmt::Display for KeyRole {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

impl FromStr for KeyRole {
    type Err = ConductorError;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "person" => Ok(KeyRole::Person),
            "machine" => Ok(KeyRole::Machine),
            _ => Err(ConductorError::InvalidInput(format!(
                "unknown role `{s}`: give person or machine"
            ))),
        }
    }
}

/// A key as it is listed. It has no digest and no key, so nothing that shows one can leak either.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ServerKey {
    /// ULID. Tells apart two keys that had the same name.
    pub id: String,
    pub name: String,
    pub role: KeyRole,
    /// RFC 3339.
    pub created_at: String,
    /// RFC 3339; `None` when the key was never used.
    pub last_used_at: Option<String>,
    /// RFC 3339; `None` while the key is in use.
    pub revoked_at: Option<String>,
}

/// The keys as `conductor server key list --json` prints them: `{ "keys": [...] }`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct KeyList {
    pub keys: Vec<ServerKey>,
}

/// A key just made, with the key itself: the only time it is known.
pub struct CreatedKey {
    pub key: ServerKey,
    /// The key, to show once.
    pub secret: String,
}

impl fmt::Debug for CreatedKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CreatedKey")
            .field("key", &self.key)
            .field("secret", &"<redacted>")
            .finish()
    }
}

/// The digest stored for `secret`: SHA-256 of the whole key, prefix included, in lowercase hex.
pub fn digest_of(secret: &str) -> String {
    Sha256::digest(secret.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// A new key: [`KEY_PREFIX`] and 32 random bytes in hex.
fn new_secret() -> Result<String> {
    Ok(format!("{KEY_PREFIX}{}", crate::server_token::generate()?))
}

fn stored(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Secs, true)
}

/// A name trimmed, or the error for an empty one.
fn checked_name(name: &str) -> Result<&str> {
    let name = name.trim();
    if name.is_empty() {
        return Err(ConductorError::InvalidInput("a key needs a name".into()));
    }
    Ok(name)
}

fn name_in_use(name: &str) -> ConductorError {
    ConductorError::InvalidInput(format!(
        "a key in use is named \"{name}\": revoke it first or pick another name"
    ))
}

fn is_unique_violation(e: &rusqlite::Error) -> bool {
    matches!(
        e,
        rusqlite::Error::SqliteFailure(f, _)
            if f.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_UNIQUE
    )
}

const COLUMNS: &str = "id, name, role, created_at, last_used_at, revoked_at";

fn from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<ServerKey> {
    let role: String = row.get(2)?;
    Ok(ServerKey {
        id: row.get(0)?,
        name: row.get(1)?,
        role: role.parse().map_err(|e: ConductorError| {
            rusqlite::Error::FromSqlConversionFailure(
                2,
                rusqlite::types::Type::Text,
                e.to_string().into(),
            )
        })?,
        created_at: row.get(3)?,
        last_used_at: row.get(4)?,
        revoked_at: row.get(5)?,
    })
}

/// Make a key named `name` (trimmed) with `role`. Only a person may: an agent is refused with
/// [`ConductorError::QueueAgentRefused`] before anything else is checked. Refused too: an empty
/// name, a name a key in use has, and a `machine` key while no key is in use.
pub fn create(
    conn: &Connection,
    name: &str,
    role: KeyRole,
    caller: &Caller,
    now: DateTime<Utc>,
) -> Result<CreatedKey> {
    authorize(conn, caller, None, &AgentAction::ServerKeyCreate, now)?;
    let name = checked_name(name)?;
    let tx = crate::db::immediate(conn)?;
    let any_in_use: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM server_keys WHERE revoked_at IS NULL)",
        [],
        |r| r.get(0),
    )?;
    if !any_in_use && role == KeyRole::Machine {
        return Err(ConductorError::InvalidInput(
            "the first key in use must be a person key: a machine key alone would lock the \
             apps out. Make a person key first"
                .into(),
        ));
    }
    let taken: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM server_keys WHERE name = :name AND revoked_at IS NULL)",
        named_params! { ":name": name },
        |r| r.get(0),
    )?;
    if taken {
        return Err(name_in_use(name));
    }
    let secret = new_secret()?;
    let key = ServerKey {
        id: ulid::Ulid::new().to_string(),
        name: name.to_string(),
        role,
        created_at: stored(now),
        last_used_at: None,
        revoked_at: None,
    };
    tx.execute(
        "INSERT INTO server_keys (id, name, role, digest, created_at)
         VALUES (:id, :name, :role, :digest, :created_at)",
        named_params! {
            ":id": key.id,
            ":name": key.name,
            ":role": role.name(),
            ":digest": digest_of(&secret),
            ":created_at": key.created_at,
        },
    )
    .map_err(|e| {
        if is_unique_violation(&e) {
            name_in_use(name)
        } else {
            e.into()
        }
    })?;
    tx.commit()?;
    Ok(CreatedKey { key, secret })
}

/// Every key, the revoked ones too, oldest first.
pub fn list(conn: &Connection) -> Result<Vec<ServerKey>> {
    query_collect(
        conn,
        &format!("SELECT {COLUMNS} FROM server_keys ORDER BY created_at, id"),
        [],
        from_row,
    )
}

/// Revoke the key in use named `name` (trimmed). The row stays, with `revoked_at` set, and the
/// name can be used again. Only a person may, as for [`create`]. Refused when no key in use has
/// the name.
pub fn revoke(
    conn: &Connection,
    name: &str,
    caller: &Caller,
    now: DateTime<Utc>,
) -> Result<ServerKey> {
    authorize(conn, caller, None, &AgentAction::ServerKeyRevoke, now)?;
    let name = name.trim();
    conn.query_row(
        &format!(
            "UPDATE server_keys SET revoked_at = :now
             WHERE name = :name AND revoked_at IS NULL
             RETURNING {COLUMNS}"
        ),
        named_params! { ":now": stored(now), ":name": name },
        from_row,
    )
    .optional()?
    .ok_or_else(|| {
        ConductorError::InvalidInput(format!(
            "no key in use is named \"{name}\": `conductor server key list` shows the keys"
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::queue::watch::RefusedBy;
    use crate::test_helpers::{create_test_conn, t0};

    fn person() -> Caller {
        Caller::person()
    }

    fn make(conn: &Connection, name: &str, role: KeyRole) -> Result<CreatedKey> {
        create(conn, name, role, &person(), t0())
    }

    fn invalid(r: Result<impl fmt::Debug>) -> String {
        match r {
            Err(ConductorError::InvalidInput(msg)) => msg,
            other => panic!("expected InvalidInput, got {other:?}"),
        }
    }

    fn count(conn: &Connection) -> i64 {
        conn.query_row("SELECT COUNT(*) FROM server_keys", [], |r| r.get(0))
            .unwrap()
    }

    #[test]
    fn create_stores_the_digest_and_not_the_key() {
        let conn = create_test_conn();
        let created = make(&conn, "iPhone", KeyRole::Person).unwrap();
        let hex = created
            .secret
            .strip_prefix(KEY_PREFIX)
            .expect("cdk_ prefix");
        assert_eq!(hex.len(), 64);
        assert!(hex
            .chars()
            .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c)));

        let digest: String = conn
            .query_row("SELECT digest FROM server_keys", [], |r| r.get(0))
            .unwrap();
        assert_eq!(digest, digest_of(&created.secret));
        assert_ne!(digest, created.secret);

        // No column of the row holds the key, or a part of it.
        let row: Vec<Option<String>> = conn
            .query_row(
                "SELECT id, name, role, digest, created_at, last_used_at, revoked_at
                 FROM server_keys",
                [],
                |r| (0..7).map(|i| r.get(i)).collect(),
            )
            .unwrap();
        for value in row.into_iter().flatten() {
            assert!(!value.contains(&created.secret), "{value}");
            assert!(!value.contains(hex), "{value}");
        }
        assert!(!format!("{created:?}").contains(&created.secret));
    }

    #[test]
    fn two_keys_differ() {
        let conn = create_test_conn();
        let a = make(&conn, "a", KeyRole::Person).unwrap();
        let b = make(&conn, "b", KeyRole::Person).unwrap();
        assert_ne!(a.secret, b.secret);
        assert_ne!(digest_of(&a.secret), digest_of(&b.secret));
        assert_ne!(a.key.id, b.key.id);
    }

    #[test]
    fn create_trims_the_name_and_writes_the_times() {
        let conn = create_test_conn();
        let created = make(&conn, "  iPhone  ", KeyRole::Person).unwrap();
        assert_eq!(created.key.name, "iPhone");
        assert_eq!(created.key.created_at, stored(t0()));
        assert!(created.key.created_at.ends_with('Z'));
        assert_eq!(list(&conn).unwrap(), vec![created.key]);
    }

    #[test]
    fn an_empty_name_is_refused() {
        let conn = create_test_conn();
        for name in ["", "   "] {
            let msg = invalid(make(&conn, name, KeyRole::Person));
            assert!(msg.contains("needs a name"), "{msg}");
        }
        assert_eq!(count(&conn), 0);
    }

    #[test]
    fn a_name_in_use_is_refused() {
        let conn = create_test_conn();
        make(&conn, "iPhone", KeyRole::Person).unwrap();
        let msg = invalid(make(&conn, "iPhone", KeyRole::Machine));
        assert!(msg.contains("a key in use is named \"iPhone\""), "{msg}");
        let msg = invalid(make(&conn, " iPhone ", KeyRole::Person));
        assert!(msg.contains("a key in use is named \"iPhone\""), "{msg}");
        assert_eq!(count(&conn), 1);
    }

    #[test]
    fn a_machine_key_first_is_refused() {
        let conn = create_test_conn();
        let msg = invalid(make(&conn, "Build PC", KeyRole::Machine));
        assert!(
            msg.contains("first key in use must be a person key"),
            "{msg}"
        );
        assert_eq!(count(&conn), 0);

        // Allowed once a person key is in use.
        make(&conn, "iPhone", KeyRole::Person).unwrap();
        make(&conn, "Build PC", KeyRole::Machine).unwrap();
    }

    #[test]
    fn a_machine_key_is_refused_once_every_key_is_revoked() {
        let conn = create_test_conn();
        make(&conn, "iPhone", KeyRole::Person).unwrap();
        revoke(&conn, "iPhone", &person(), t0()).unwrap();
        let msg = invalid(make(&conn, "Build PC", KeyRole::Machine));
        assert!(
            msg.contains("first key in use must be a person key"),
            "{msg}"
        );
    }

    #[test]
    fn an_unknown_role_is_refused() {
        let msg = invalid("robot".parse::<KeyRole>());
        assert!(msg.contains("robot"), "{msg}");
        assert!(msg.contains("person or machine"), "{msg}");
        assert_eq!("person".parse::<KeyRole>().unwrap(), KeyRole::Person);
        assert_eq!(" Machine ".parse::<KeyRole>().unwrap(), KeyRole::Machine);
    }

    #[test]
    fn revoking_an_unknown_name_is_refused() {
        let conn = create_test_conn();
        let msg = invalid(revoke(&conn, "nope", &person(), t0()));
        assert!(msg.contains("no key in use is named \"nope\""), "{msg}");
    }

    #[test]
    fn revoking_a_name_twice_is_refused() {
        let conn = create_test_conn();
        make(&conn, "iPhone", KeyRole::Person).unwrap();
        revoke(&conn, "iPhone", &person(), t0()).unwrap();
        let msg = invalid(revoke(&conn, "iPhone", &person(), t0()));
        assert!(msg.contains("no key in use is named \"iPhone\""), "{msg}");
    }

    #[test]
    fn a_revoked_key_keeps_its_row_and_frees_its_name() {
        let conn = create_test_conn();
        let first = make(&conn, "iPhone", KeyRole::Person).unwrap();
        let later = t0() + chrono::Duration::hours(1);
        let revoked = revoke(&conn, " iPhone ", &person(), later).unwrap();
        assert_eq!(revoked.id, first.key.id);
        assert_eq!(revoked.revoked_at.as_deref(), Some(stored(later).as_str()));
        assert_eq!(count(&conn), 1, "the row stays");

        let second = create(&conn, "iPhone", KeyRole::Person, &person(), later).unwrap();
        assert_ne!(second.key.id, first.key.id);
        let keys = list(&conn).unwrap();
        assert_eq!(keys.len(), 2);
        assert_eq!(keys[0].id, first.key.id);
        assert!(keys[0].revoked_at.is_some());
        assert_eq!(keys[1].id, second.key.id);
        assert_eq!(keys[1].revoked_at, None);
        assert!(keys.iter().all(|k| k.name == "iPhone"));
    }

    #[test]
    fn an_agent_may_not_create_or_revoke() {
        let conn = create_test_conn();
        let config = Config::default();
        make(&conn, "iPhone", KeyRole::Person).unwrap();
        for agent in [
            Caller::from_cli_env(None, Some("1"), &config),
            Caller::agent(&config),
        ] {
            for r in [
                create(&conn, "Laptop", KeyRole::Person, &agent, t0()).map(|c| c.key),
                revoke(&conn, "iPhone", &agent, t0()),
            ] {
                match r {
                    Err(ConductorError::QueueAgentRefused(refusal)) => {
                        assert_eq!(refusal.by, RefusedBy::Person);
                        assert!(refusal.action.starts_with("server key "), "{refusal:?}");
                    }
                    other => panic!("expected a refusal, got {other:?}"),
                }
            }
        }
        let keys = list(&conn).unwrap();
        assert_eq!(keys.len(), 1, "nothing was made");
        assert_eq!(keys[0].revoked_at, None, "nothing was revoked");
    }

    #[test]
    fn a_key_lists_with_the_six_fields_and_no_digest() {
        let conn = create_test_conn();
        let created = make(&conn, "iPhone", KeyRole::Person).unwrap();
        let json = serde_json::to_value(KeyList {
            keys: list(&conn).unwrap(),
        })
        .unwrap();
        let key = &json["keys"][0];
        let mut fields: Vec<&str> = key
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        fields.sort_unstable();
        assert_eq!(
            fields,
            [
                "created_at",
                "id",
                "last_used_at",
                "name",
                "revoked_at",
                "role"
            ]
        );
        assert_eq!(key["role"], "person");
        assert!(key["last_used_at"].is_null());
        assert!(key["revoked_at"].is_null());
        let text = json.to_string();
        assert!(!text.contains(&created.secret));
        assert!(!text.contains(&digest_of(&created.secret)));
        assert_eq!(
            serde_json::to_value(KeyList { keys: vec![] }).unwrap(),
            serde_json::json!({ "keys": [] })
        );
    }
}
