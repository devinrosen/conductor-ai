//! Who made a change over the API (#4536): every change that succeeded adds one row to
//! `queue_actions`, with the server key it came with, and a refused one adds none.
//!
//! The callers over the API are people. A request's key is the one the check in front of every
//! route put in its extensions ([`crate::auth`]); on a server without keys there is none, and the
//! row is written without one. A record that fails is logged and the change stands.

use std::path::PathBuf;

use axum::extract::FromRequestParts;
use axum::http::request::Parts;
use axum::http::Extensions;
use conductor_core::queue::{record_action, ActionRecord, Caller, QueueActionKind, RecordedKey};
use conductor_core::server_keys::Access;
use rusqlite::Connection;

/// The caller of a request whose access is `access`: a person, with the key when it came with one.
pub(crate) fn caller_of(access: Option<&Access>) -> Caller {
    match access {
        Some(Access::Key(holder)) => Caller::person().with_key(RecordedKey::from(holder)),
        _ => Caller::person(),
    }
}

/// The caller of a request with `extensions`.
pub(crate) fn caller_in(extensions: &Extensions) -> Caller {
    caller_of(extensions.get::<Access>())
}

/// The caller of the request, as a handler's argument: `RequestCaller(caller): RequestCaller`.
pub(crate) struct RequestCaller(pub Caller);

impl<S: Send + Sync> FromRequestParts<S> for RequestCaller {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Self::Rejection> {
        Ok(RequestCaller(caller_in(&parts.extensions)))
    }
}

/// Record `caller`'s change `kind` on `conn`, now.
pub(crate) fn record_on(
    conn: &Connection,
    caller: &Caller,
    kind: QueueActionKind,
    record: ActionRecord,
) {
    record_action(conn, caller, kind, record, chrono::Utc::now());
}

/// Record `caller`'s change `kind` on a connection of its own to `db_path`, off the async
/// threads. A failure is logged, never returned: the change has been made.
pub(crate) async fn record(
    db_path: PathBuf,
    caller: Caller,
    kind: QueueActionKind,
    record: ActionRecord,
) {
    record_with(db_path, kind, move |conn| {
        record_on(conn, &caller, kind, record)
    })
    .await;
}

/// Run `write`, which records a change `kind`, on a connection of its own to `db_path`, off the
/// async threads: the one place that opens it and logs a failure to.
pub(crate) async fn record_with(
    db_path: PathBuf,
    kind: QueueActionKind,
    write: impl FnOnce(&Connection) + Send + 'static,
) {
    let written = crate::state::on_database(db_path, move |conn| {
        write(conn);
        Ok(())
    })
    .await;
    if let Err(e) = written {
        tracing::warn!(
            kind = kind.name(),
            "recording who made a change over the API: {e}"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use conductor_core::server_keys::{KeyHolder, KeyRole};

    #[test]
    fn only_a_key_gives_the_caller_a_key() {
        let holder = KeyHolder {
            id: "01MB0A7Q2M".into(),
            name: "iPhone".into(),
            role: KeyRole::Person,
        };
        let keyed = caller_of(Some(&Access::Key(holder)));
        assert_eq!(
            keyed.key(),
            Some(&RecordedKey {
                id: "01MB0A7Q2M".into(),
                name: "iPhone".into(),
            })
        );
        assert!(!keyed.is_limited());
        assert_eq!(caller_of(Some(&Access::Open)).key(), None);
        assert_eq!(caller_of(None).key(), None);
    }
}
