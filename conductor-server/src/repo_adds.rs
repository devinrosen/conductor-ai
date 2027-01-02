//! The repos being added over the API (#4586): `POST /api/repos` answers at once, and the clone
//! runs in the background, as it can take minutes. [`RepoAdds`] keeps what is being added, and
//! what failed since the server started, for `GET /api/repos/adding`.
//!
//! An entry goes when its repo is registered. A failed one stays until the same source is added
//! again or the server restarts.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use conductor_core::config::Config;
use conductor_core::repo::{AddRepoRequest, Repo};
use serde::Serialize;

use crate::error::{ApiError, ErrorResponse, REPO_BEING_ADDED};
use crate::events::ConductorEvent;
use crate::state::{on_database, AppState, DbWorkError};

/// A repo being added, or whose add failed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, utoipa::ToSchema)]
pub struct AddEntry {
    pub id: String,
    /// The source as it was given.
    pub source: String,
    pub slug: String,
    /// RFC 3339.
    pub started_at: String,
    pub state: AddState,
    /// The remote the repo is registered with, to tell a second add of it.
    #[serde(skip)]
    remote_url: String,
}

/// Where an add is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, utoipa::ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AddState {
    /// The clone runs, or the repo is being registered.
    Cloning,
    /// It failed, and registered nothing; `message` is git's or conductor's.
    Failed { message: String },
}

/// `GET /api/repos/adding`.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct AddingList {
    /// Oldest first.
    pub adding: Vec<AddEntry>,
}

/// Called before an add clones: lets a test hold an add while it runs.
pub type BeforeClone = Arc<dyn Fn() + Send + Sync>;

/// The adds of this server.
#[derive(Default)]
pub struct RepoAdds {
    entries: Mutex<Vec<AddEntry>>,
    before_clone: Option<BeforeClone>,
}

impl RepoAdds {
    /// Adds that call `hook` before they clone: for tests.
    pub fn with_before_clone(hook: BeforeClone) -> Self {
        RepoAdds {
            entries: Mutex::default(),
            before_clone: Some(hook),
        }
    }

    /// What is being added, and what failed.
    pub fn list(&self) -> Vec<AddEntry> {
        self.lock().clone()
    }

    /// Start an add of `slug` with `remote_url` from `source`. Refused with 409
    /// `repo_being_added` while the same name or remote is being added. A failed add of the same
    /// source goes.
    fn claim(&self, source: &str, slug: &str, remote_url: &str) -> Result<AddEntry, ApiError> {
        let mut entries = self.lock();
        let busy = entries.iter().find(|e| {
            e.state == AddState::Cloning
                && (e.slug == slug || conductor_core::repo::same_remote(&e.remote_url, remote_url))
        });
        if let Some(busy) = busy {
            return Err(ApiError::Conflict(Box::new(ErrorResponse::new(
                REPO_BEING_ADDED,
                format!(
                    "{} is being added already, from {}; wait for it",
                    busy.slug, busy.source
                ),
            ))));
        }
        entries.retain(|e| e.source != source);
        let entry = AddEntry {
            id: conductor_core::new_id(),
            source: source.to_string(),
            slug: slug.to_string(),
            started_at: chrono::Utc::now().to_rfc3339(),
            state: AddState::Cloning,
            remote_url: remote_url.to_string(),
        };
        entries.push(entry.clone());
        Ok(entry)
    }

    fn finish(&self, id: &str) {
        self.lock().retain(|e| e.id != id);
    }

    fn fail(&self, id: &str, message: String) {
        if let Some(entry) = self.lock().iter_mut().find(|e| e.id == id) {
            entry.state = AddState::Failed { message };
        }
    }

    fn lock(&self) -> MutexGuard<'_, Vec<AddEntry>> {
        self.entries.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Check `request` and start adding it in the background; the entry of `GET /api/repos/adding`.
/// The check answers 400 or 409 at once; the clone, the registration and the ticket sync that
/// follows each open their own connection, and never hold `AppState::db`.
pub async fn start(state: &AppState, request: AddRepoRequest) -> Result<AddEntry, ApiError> {
    // A clone, not the read guard: an add can take minutes.
    let config: Config = state.config.read().await.clone();
    let check = {
        let (config, request) = (config.clone(), request.clone());
        on_database(state.db_path.clone(), move |conn| {
            conductor_core::repo::check_add(conn, &config, &request)
        })
        .await?
    };
    let entry = state
        .repo_adds
        .claim(&request.source, &check.slug, &check.remote_url)?;
    state.events.emit(ConductorEvent::ReposChanged {});
    let (state, id) = (state.clone(), entry.id.clone());
    tokio::spawn(async move {
        match add(&state, config, request).await {
            Ok(repo) => {
                state.repo_adds.finish(&id);
                state.events.emit(ConductorEvent::ReposChanged {});
                let outcome = state.ticket_syncs.sync(&state, repo).await;
                for error in outcome
                    .sources
                    .iter()
                    .filter_map(|s| s.result.as_ref().err())
                {
                    tracing::warn!(
                        "the ticket sync of added repo {}: {error}",
                        outcome.repo_slug
                    );
                }
            }
            Err(message) => {
                tracing::warn!("adding a repo failed: {message}");
                state.repo_adds.fail(&id, message);
                state.events.emit(ConductorEvent::ReposChanged {});
            }
        }
    });
    Ok(entry)
}

/// The add itself, on a connection of its own; the registered repo, or what went wrong.
async fn add(state: &AppState, config: Config, request: AddRepoRequest) -> Result<Repo, String> {
    let hook = state.repo_adds.before_clone.clone();
    let added = on_database(state.db_path.clone(), move |conn| {
        // Made here: it isn't `Send`. A repo off GitHub never asks `gh`.
        let visibility = conductor_core::private_names::GhVisibility::default_cache();
        conductor_core::repo::add_repo(conn, &config, &request, &visibility, |_, _| {
            if let Some(hook) = &hook {
                hook();
            }
        })
    })
    .await;
    match added {
        Ok(added) => {
            if let Some(note) = &added.visibility_note {
                tracing::info!("added repo {}: {note}", added.repo.slug);
            }
            Ok(added.repo)
        }
        Err(DbWorkError::Core(e)) => Err(e.to_string()),
        Err(DbWorkError::Join(e)) => Err(format!("the add stopped: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_second_add_of_a_name_or_remote_is_refused_and_a_failed_one_is_replaced() {
        let adds = RepoAdds::default();
        let first = adds
            .claim(
                "https://github.com/acme/app",
                "app",
                "https://github.com/acme/app",
            )
            .unwrap();
        for (source, slug) in [
            ("git@github.com:acme/app.git", "other"),
            ("https://github.com/acme/else", "app"),
        ] {
            assert!(matches!(
                adds.claim(source, slug, source),
                Err(ApiError::Conflict(_))
            ));
        }
        adds.fail(&first.id, "git: no".into());
        assert_eq!(
            adds.list()[0].state,
            AddState::Failed {
                message: "git: no".into()
            }
        );
        let again = adds
            .claim(
                "https://github.com/acme/app",
                "app",
                "https://github.com/acme/app",
            )
            .unwrap();
        assert_eq!(adds.list(), std::slice::from_ref(&again));
        adds.finish(&again.id);
        assert!(adds.list().is_empty());
    }
}
