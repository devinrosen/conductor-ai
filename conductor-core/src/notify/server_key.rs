//! `server_key.created`: a new `person` key on the API server, for `[[notify.hooks]]`.
//!
//! `conductor server key create` fires it once the key is stored and printed. A `machine` key
//! sends none, and neither does the server's takeover of the old token
//! ([`crate::server_keys::adopt_token`]), which never calls [`fire_server_key_created`]. The
//! event has the key's ID, name and role, never the key: the fire function takes a
//! [`ServerKey`], which has no key in it.
//!
//! It fires from a short-lived CLI process, so the hooks run on threads the caller waits for,
//! as for the worktree events. A failing hook is logged and never fails `create`.

use runkon_notify::{Event, Severity};

use crate::server_keys::{KeyRole, ServerKey};

use super::catalog::SERVER_KEY_CREATED;
use super::NotifyHooks;

pub(crate) fn server_key_created_event(key: &ServerKey) -> Event {
    let name = &key.name;
    Event {
        kind: SERVER_KEY_CREATED.into(),
        title: "New person key".into(),
        body: format!(
            "{name} can now change everything on this server. Not you? Run: conductor server key revoke \"{name}\""
        ),
        severity: Severity::Warning,
        fields: [
            ("key_id".to_string(), key.id.clone()),
            ("key_name".into(), key.name.clone()),
            ("key_role".into(), key.role.name().into()),
            ("timestamp".into(), key.created_at.clone()),
        ]
        .into_iter()
        .collect(),
    }
}

/// Fire `server_key.created` for `key`, just made, and wait for its hooks (bounded by their
/// timeouts). No-op for a `machine` key and when no hooks are configured. A failing hook is
/// only logged.
pub fn fire_server_key_created(
    conn: &rusqlite::Connection,
    hooks: NotifyHooks<'_>,
    key: &ServerKey,
) {
    if key.role != KeyRole::Person || hooks.is_empty() {
        return;
    }
    let context = format!("key {} ({})", key.name, key.id);
    super::wait::dispatch_and_wait(conn, hooks, &server_key_created_event(key), None, &context);
}
