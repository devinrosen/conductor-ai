//! The file with the other servers and their keys: `~/.conductor/server-remotes.json`, mode 0600,
//! apart from `config.toml`, which people copy and show.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::{Remote, RemoteInfo, RemoteKey};
use crate::error::{ConductorError, Result};
use crate::private_file;

const FILE_NAME: &str = "server-remotes.json";

/// What the errors call the file.
const WHAT: &str = "the file of other servers";

/// The file as it is written. With [`StoredRemote`] the only types that serialize a key; they
/// derive no `Debug`.
#[derive(Serialize, Deserialize)]
struct Stored {
    remotes: Vec<StoredRemote>,
}

#[derive(Serialize, Deserialize)]
struct StoredRemote {
    name: String,
    url: String,
    key_name: String,
    key: String,
}

pub(super) fn path_in(dir: &Path) -> PathBuf {
    dir.join(FILE_NAME)
}

/// The servers stored in `dir`; none when there is no file. A file that others can read is
/// refused, and so is one that can't be understood, whose error never quotes it.
pub(super) fn read(dir: &Path) -> Result<Vec<Remote>> {
    let path = path_in(dir);
    let text = match private_file::read(&path, WHAT) {
        Ok(text) => text,
        Err(ConductorError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Vec::new())
        }
        Err(e) => return Err(e),
    };
    let unreadable = |why: &str| {
        ConductorError::Config(format!(
            "{WHAT} {} {why}. Repair it, or delete it and connect the servers again with \
             `conductor server remote add`",
            path.display()
        ))
    };
    // serde's message can quote a value, so only its place is told.
    let stored: Stored = serde_json::from_str(&text)
        .map_err(|e| unreadable(&format!("can't be read at line {}", e.line())))?;
    stored
        .remotes
        .into_iter()
        .map(|r| {
            let key = RemoteKey::parse(&r.key)
                .map_err(|_| unreadable("has an entry whose key isn't a server key"))?;
            Ok(Remote {
                info: RemoteInfo {
                    name: r.name,
                    url: r.url,
                    key_name: r.key_name,
                },
                key,
            })
        })
        .collect()
}

/// Put `remotes` in the file in `dir`, in place of what it has.
pub(super) fn write(dir: &Path, remotes: &[Remote]) -> Result<()> {
    std::fs::create_dir_all(dir).map_err(private_file::io_context("create the folder", dir))?;
    let stored = Stored {
        remotes: remotes
            .iter()
            .map(|r| StoredRemote {
                name: r.info.name.clone(),
                url: r.info.url.clone(),
                key_name: r.info.key_name.clone(),
                key: r.key.reveal().to_string(),
            })
            .collect(),
    };
    let text = serde_json::to_string_pretty(&stored)
        .map_err(|_| ConductorError::Config(format!("{WHAT} can't be written as JSON")))?;
    private_file::replace(&path_in(dir), &format!("{text}\n"), WHAT)
}
