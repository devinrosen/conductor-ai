//! Other conductor servers this machine reads (#4809).
//!
//! `conductor server remote add` keeps another server's address and a `machine` key of it, which
//! may only read, in a file of its own ([`store`]). `queue status` and `needs-you` with `--server`,
//! and `server` on their MCP tools, ask that server and show its answer in the form the local
//! command has ([`read_queue`], [`read_needs_you`]).
//!
//! The protection is the key's role: the other server refuses every change, whoever holds the key.
//! What this module adds keeps the key from leaking by accident and from going to the wrong place:
//! only a `machine` key is stored, it is sent only over HTTPS or to a loopback address, only to
//! the address it was added with, and only after what answers there says that it is conductor. No
//! message has the key, and [`RemoteKey`] can't be printed.

mod client;
mod store;
mod view;

use std::fmt;
use std::path::Path;

use chrono::{DateTime, Utc};
use rusqlite::Connection;
use serde::Serialize;
use url::{Host, Url};

use crate::error::{ConductorError, Result};
use crate::queue::watch::{authorize, AgentAction};
use crate::queue::Caller;
use crate::server_keys::{KeyRole, KEY_PREFIX};

use client::{CallError, Client};
pub use view::{
    read_needs_you, read_queue, RemoteNeedsYou, RemoteQueue, RemoteQueueText, RemoteSource,
    RemoteStatusRequest,
};

/// How many hex digits follow [`KEY_PREFIX`] in a key.
const KEY_HEX_DIGITS: usize = 64;

/// The longest name of a server. Shorter than a key, so a key pasted as the name is refused.
const NAME_MAX_CHARS: usize = 40;

/// Another server's key. It has no `Display` and no `Serialize`, and its `Debug` hides it: only
/// the file and the request header read its text.
#[derive(Clone, PartialEq, Eq)]
pub struct RemoteKey(String);

impl RemoteKey {
    /// The key in `text`, trimmed. Refused unless it has a key's form, so that something else
    /// pasted by mistake never leaves the machine. The refusal doesn't repeat it.
    fn parse(text: &str) -> Result<Self> {
        let text = text.trim();
        let formed = text.strip_prefix(KEY_PREFIX).is_some_and(|hex| {
            hex.len() == KEY_HEX_DIGITS && hex.chars().all(|c| c.is_ascii_hexdigit())
        });
        if text.is_empty() {
            return Err(ConductorError::InvalidInput(
                "no key was given. Make one on the other machine with `conductor server key \
                 create <name> --role machine`; nothing was stored"
                    .into(),
            ));
        }
        if !formed {
            return Err(ConductorError::InvalidInput(format!(
                "that isn't a server key: one is `{KEY_PREFIX}` and {KEY_HEX_DIGITS} hex digits, \
                 as `conductor server key create` prints it. Nothing was sent or stored"
            )));
        }
        Ok(RemoteKey(text.to_string()))
    }

    /// The key itself, for the request header and the file.
    fn reveal(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for RemoteKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("RemoteKey(hidden)")
    }
}

/// Another server as it is listed: never with its key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RemoteInfo {
    pub name: String,
    /// `https://host[:port]`, or `http` for a loopback address.
    pub url: String,
    /// The key's name on that server.
    pub key_name: String,
}

impl RemoteInfo {
    /// The command that revokes its key, to run on that server.
    pub fn revoke_command(&self) -> String {
        let key_name = crate::session::launch::shell_quote_if_needed(&self.key_name);
        format!("conductor server key revoke {key_name}")
    }
}

/// What `conductor server remote list --json` prints.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RemoteList {
    pub remotes: Vec<RemoteInfo>,
}

/// Another server with its key.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Remote {
    info: RemoteInfo,
    key: RemoteKey,
}

/// What `conductor server remote add` was given, without the key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AddRequest<'a> {
    pub name: &'a str,
    pub url: &'a str,
    /// Overwrite the server of that name when there is one.
    pub replace: bool,
}

/// A server [`add`] stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Added {
    pub remote: RemoteInfo,
    /// The conductor release that server runs.
    pub release: String,
}

/// Store the server of `request` in `dir` (`~/.conductor`), with the key `read_key` gives. Only a
/// person may: an agent is refused with [`ConductorError::QueueAgentRefused`] before anything
/// else. The name, the address and an existing entry are checked before the key is asked for, and
/// the server says whose key it is before it is stored: anything but a `machine` key is refused.
pub fn add(
    conn: &Connection,
    dir: &Path,
    request: AddRequest<'_>,
    caller: &Caller,
    read_key: impl FnOnce() -> Result<String>,
    now: DateTime<Utc>,
) -> Result<Added> {
    add_with(conn, dir, request, caller, read_key, now, Client::default())
}

/// [`add`], asking through `client`.
fn add_with(
    conn: &Connection,
    dir: &Path,
    request: AddRequest<'_>,
    caller: &Caller,
    read_key: impl FnOnce() -> Result<String>,
    now: DateTime<Utc>,
    client: Client,
) -> Result<Added> {
    authorize(conn, caller, None, &AgentAction::ServerRemoteAdd, now)?;
    let name = checked_name(request.name)?;
    let url = checked_address(request.url)?;
    refuse_taken(&store::read(dir)?, name, request.replace)?;
    let key = RemoteKey::parse(&read_key()?)?;
    let (release, key_name) = ask_whose_key(client, name, &url, &key)?;

    let info = RemoteInfo {
        name: name.to_string(),
        url,
        key_name,
    };
    // Read again: another `add` may have stored a server while this one asked.
    let mut remotes = store::read(dir)?;
    refuse_taken(&remotes, name, request.replace)?;
    let remote = Remote {
        info: info.clone(),
        key,
    };
    match remotes.iter_mut().find(|r| r.info.name == name) {
        Some(old) => *old = remote,
        None => remotes.push(remote),
    }
    store::write(dir, &remotes)?;
    Ok(Added {
        remote: info,
        release,
    })
}

/// Forget the server `name`. Only a person may, as for [`add`]. Its key stays in use on that
/// server.
pub fn remove(
    conn: &Connection,
    dir: &Path,
    name: &str,
    caller: &Caller,
    now: DateTime<Utc>,
) -> Result<RemoteInfo> {
    authorize(conn, caller, None, &AgentAction::ServerRemoteRemove, now)?;
    let mut remotes = store::read(dir)?;
    let Some(at) = remotes.iter().position(|r| r.info.name == name) else {
        return Err(unknown_server(&remotes, name));
    };
    let removed = remotes.remove(at);
    store::write(dir, &remotes)?;
    Ok(removed.info)
}

/// The servers stored in `dir`, by name. It asks none of them.
pub fn list(dir: &Path) -> Result<RemoteList> {
    let mut remotes: Vec<RemoteInfo> = store::read(dir)?.into_iter().map(|r| r.info).collect();
    remotes.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(RemoteList { remotes })
}

/// The stored server `name`. Its address is checked again, so that one changed by hand in the
/// file never gets the key over plain HTTP.
fn find(dir: &Path, name: &str) -> Result<Remote> {
    let mut remotes = store::read(dir)?;
    let Some(at) = remotes.iter().position(|r| r.info.name == name) else {
        return Err(unknown_server(&remotes, name));
    };
    let mut remote = remotes.swap_remove(at);
    remote.info.url = checked_address(&remote.info.url)?;
    Ok(remote)
}

/// Ask the server at `url` which release it runs and whose `key` it is: the release and the key's
/// name, when it is a `machine` key.
fn ask_whose_key(
    client: Client,
    name: &str,
    url: &str,
    key: &RemoteKey,
) -> Result<(String, String)> {
    let refused = |why: String| ConductorError::InvalidInput(format!("{why} Nothing was stored"));
    let answer = match client.ask(url, key, "/api/caller") {
        Ok(answer) => answer,
        // The name the key has there isn't known, and the entry isn't stored yet.
        Err(CallError::KeyRefused) => {
            return Err(ConductorError::RemoteKeyRefused(format!(
                "{name} refused the key ({url}). Make a new one there with \"conductor server \
                 key create <name> --role machine\" and run this again. Nothing was stored"
            )))
        }
        Err(CallError::Status {
            code: 404,
            release: Some(release),
        }) => {
            return Err(refused(format!(
                "{name} runs conductor {release}, which can't say whose key this is: install \
                 0.50.0 or later there."
            )))
        }
        Err(e) => return Err(e.into_error(name, url)),
    };
    let text = |field: &str| answer.body[field].as_str();
    match (text("kind"), text("role"), text("name")) {
        (Some("open_server"), _, _) => Err(refused(format!(
            "{name} has no server key yet, so it checks no caller. Make two there: first a \
             person key for your own devices with `conductor server key create <name>`, then \
             one for this machine with `conductor server key create <name> --role machine`."
        ))),
        (Some("key"), Some(role), Some(key_name)) if role == KeyRole::Machine.name() => {
            Ok((answer.release, key_name.to_string()))
        }
        (Some("key"), Some(role), Some(key_name)) => Err(refused(format!(
            "the key \"{key_name}\" is a {role} key, which may do more than read. Make one that \
             may only read on {name} with `conductor server key create <name> --role machine`."
        ))),
        _ => Err(CallError::NotConductor(client::WRONG_SHAPE.to_string()).into_error(name, url)),
    }
}

/// Refuse the name of a stored server, unless `replace`.
fn refuse_taken(remotes: &[Remote], name: &str, replace: bool) -> Result<()> {
    match remotes.iter().find(|r| r.info.name == name) {
        Some(taken) if !replace => Err(ConductorError::InvalidInput(format!(
            "there is a server named {name} already ({}). Pass --replace to overwrite it, or \
             pick another name",
            taken.info.url
        ))),
        _ => Ok(()),
    }
}

/// The refusal of a name no stored server has, with the names there are.
fn unknown_server(remotes: &[Remote], name: &str) -> ConductorError {
    // One that can't be a name isn't repeated: it may be a key pasted in the wrong place.
    if let Err(e) = checked_name(name) {
        return e;
    }
    let mut names: Vec<&str> = remotes.iter().map(|r| r.info.name.as_str()).collect();
    names.sort_unstable();
    ConductorError::InvalidInput(if names.is_empty() {
        format!(
            "no server is named \"{name}\": none is connected. A person connects one with \
             `conductor server remote add <name> <url>`"
        )
    } else {
        format!(
            "no server is named \"{name}\"; the connected ones are {}",
            names.join(", ")
        )
    })
}

/// `name`, when it can name a server.
fn checked_name(name: &str) -> Result<&str> {
    let allowed = |c: char| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.');
    if name.is_empty() || name.chars().count() > NAME_MAX_CHARS || !name.chars().all(allowed) {
        return Err(ConductorError::InvalidInput(format!(
            "a server's name is 1 to {NAME_MAX_CHARS} letters, digits, `-`, `_` and `.`, such as \
             studio"
        )));
    }
    Ok(name)
}

/// `address` as `scheme://host[:port]`: HTTPS, or HTTP to a loopback address. The refusals don't
/// repeat an address, which may hold a password or a key pasted by mistake.
fn checked_address(address: &str) -> Result<String> {
    let refused = |why: &str| {
        ConductorError::InvalidInput(format!(
            "{why}. Give the server's address as https://host or https://host:port"
        ))
    };
    let url = Url::parse(address.trim()).map_err(|_| refused("the address isn't a URL"))?;
    let loopback = match url.host() {
        Some(Host::Domain(host)) => host == "localhost",
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        None => return Err(refused("the address has no host")),
    };
    match url.scheme() {
        "https" => {}
        "http" if loopback => {}
        "http" => {
            return Err(refused(
                "the key goes only over HTTPS, and plain http only to this machine itself \
                 (localhost, 127.0.0.1)",
            ))
        }
        _ => return Err(refused("the address is neither https nor http")),
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(refused("the address has a user name or password in it"));
    }
    if url.path() != "/" || url.query().is_some() || url.fragment().is_some() {
        return Err(refused("the address has more than a host and a port"));
    }
    Ok(url.origin().ascii_serialization())
}

#[cfg(test)]
mod tests;
