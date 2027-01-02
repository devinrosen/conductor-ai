//! The registered repos: listing them, adding and removing one (#4586), and the GitHub repos that
//! can be added.

use axum::extract::rejection::JsonRejection;
use axum::extract::{ConnectInfo, Path, Query, State};
use axum::http::StatusCode;
use axum::{Extension, Json};
use conductor_core::github::DiscoveredRepo;
use conductor_core::queue::{ActionRecord, QueueActionKind};
use conductor_core::repo::{
    AddRepoRequest, AddRules, GithubOwners, RepoManager, RepoRemoval, RepoWithUse,
};
use conductor_core::server_keys::Access;
use serde::{Deserialize, Serialize};

use crate::error::{ApiError, ErrorResponse};
use crate::events::ConductorEvent;
use crate::recorded::RequestCaller;
use crate::repo_adds::{AddEntry, AddingList};
use crate::state::{on_database, AppState};

/// The most repos `GET /api/github/repos` answers with.
pub const GITHUB_REPOS_LIMIT: usize = 200;

/// List the registered repos.
#[utoipa::path(
    get,
    path = "/api/repos",
    responses(
        (status = 200, description = "List of registered repos, each with whether it has workflows and how many of its queue items aren't finished", body = Vec<RepoWithUse>),
        (status = 500, description = "Internal error", body = ErrorResponse),
    ),
    tag = "repos",
)]
pub async fn list_repos(State(state): State<AppState>) -> Result<Json<Vec<RepoWithUse>>, ApiError> {
    // Its own connection: the list reads each checkout's files.
    let config = state.config.read().await.clone();
    let repos = on_database(state.db_path.clone(), move |conn| {
        conductor_core::repo::list_with_use(conn, &config)
    })
    .await?;
    Ok(Json(repos))
}

/// The slug of the repo `id`, or a 404.
fn slug_of(conn: &rusqlite::Connection, id: &str) -> conductor_core::error::Result<String> {
    let config = conductor_core::config::Config::default();
    Ok(RepoManager::new(conn, &config).get_by_id(id)?.slug)
}

#[utoipa::path(
    get,
    path = "/api/repos/{id}/removal",
    params(("id" = String, Path, description = "The repo's id")),
    responses(
        (status = 200, description = "What removing the repo deletes, and what keeps it from being removed now", body = RepoRemoval),
        (status = 404, description = "No repo has this id (`not_found`)", body = ErrorResponse),
        (status = 500, description = "Internal error", body = ErrorResponse),
    ),
    tag = "repos",
)]
/// Show what removing a repo would delete, and what is in the way.
///
/// `deletes` counts the tickets, worktree records, and workflow and agent runs that go with the
/// repo; the folders on disk stay. `blockers` lists its queue items that aren't finished and its
/// runs that haven't ended, one at a gate or paused included: empty when it can be removed.
/// `private` is whether the repo is private on GitHub, as far as conductor knows already, `null`
/// when it doesn't (this never asks GitHub). A private repo's names stop being checked once it
/// is removed.
pub async fn get_removal(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<RepoRemoval>, ApiError> {
    let removal = on_database(state.db_path.clone(), move |conn| {
        let visibility = conductor_core::private_names::GhVisibility::default_cache();
        conductor_core::repo::removal(conn, &slug_of(conn, &id)?, &visibility)
    })
    .await?;
    Ok(Json(removal))
}

#[utoipa::path(
    delete,
    path = "/api/repos/{id}",
    params(("id" = String, Path, description = "The repo's id")),
    responses(
        (status = 200, description = "The repo is removed; `deletes` is what went with it. The folders on disk stay", body = RepoRemoval),
        (status = 400, description = "Without a server key, not called from localhost", body = ErrorResponse),
        (status = 404, description = "No repo has this id (`not_found`)", body = ErrorResponse),
        (status = 409, description = "The repo is in use (`repo_in_use`): `blockers` says by what. Nothing was changed", body = ErrorResponse),
        (status = 500, description = "Internal error", body = ErrorResponse),
    ),
    tag = "repos",
    extensions(("x-localhost-only" = json!(true))),
)]
/// Remove a repo, with its tickets, worktree records, and workflow and agent runs.
///
/// Refused with 409 `repo_in_use` while the repo has a queue item that isn't finished, or a
/// workflow or agent run that hasn't ended, one at a gate or paused included; there is no way to
/// force it. Its finished queue items go with it. Sends `repos_changed`.
///
/// Without a server key, only requests from localhost are accepted. With one, a key in use may
/// call it from any machine.
pub async fn remove_repo(
    ConnectInfo(peer): ConnectInfo<std::net::SocketAddr>,
    access: Option<Extension<Access>>,
    State(state): State<AppState>,
    RequestCaller(caller): RequestCaller,
    Path(id): Path<String>,
) -> Result<Json<RepoRemoval>, ApiError> {
    super::ensure_local_without_key(access.as_deref(), peer, "removing a repo")?;
    let removed = on_database(state.db_path.clone(), move |conn| {
        let visibility = conductor_core::private_names::GhVisibility::default_cache();
        let removed = conductor_core::repo::remove_repo(conn, &slug_of(conn, &id)?, &visibility)?;
        let record = ActionRecord {
            repo_id: Some(removed.repo_id.clone()),
            ..ActionRecord::default()
        }
        .with_detail(removed.slug.clone());
        crate::recorded::record_on(conn, &caller, QueueActionKind::RepoRemove, record);
        Ok(removed)
    })
    .await?;
    state.events.emit(ConductorEvent::ReposChanged {});
    Ok(Json(removed))
}

/// A repo to add.
#[derive(Debug, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct AddRepoBody {
    /// A clone URL, `https://` (without a user name or password), `ssh://` or `user@host:path`,
    /// or an absolute folder on the server's machine: a checkout is registered where it is, a
    /// bare repo is cloned.
    pub source: String,
    /// The repo's name; from the source when left out or `null`.
    #[serde(default)]
    pub slug: Option<String>,
}

#[utoipa::path(
    post,
    path = "/api/repos",
    request_body = AddRepoBody,
    responses(
        (status = 202, description = "The add started; the entry of `GET /api/repos/adding`", body = AddEntry),
        (status = 400, description = "A source that isn't taken, or a name that isn't valid, and why (`invalid_request`); or, without a server key, not called from localhost", body = ErrorResponse),
        (status = 409, description = "The name or the remote is registered (`repo_already_registered`, with `repo_id`), or being added (`repo_being_added`). Nothing was changed", body = ErrorResponse),
        (status = 422, description = "A body that can't be read", body = ErrorResponse),
        (status = 500, description = "Internal error", body = ErrorResponse),
    ),
    tag = "repos",
    extensions(("x-localhost-only" = json!(true))),
)]
/// Add a repo.
///
/// The source and the name are checked at once. Then the answer is 202, and the repo is cloned
/// into `<workspace_root>/<slug>/main` in the background, as it can take minutes; git never waits
/// for a password. Once it is registered, its tickets are synced. `GET /api/repos/adding` shows
/// the add until the repo is registered, and a failed one with git's message;
/// `repos_changed` says when it changed. A failed clone registers nothing, and removes only the
/// folders it made.
///
/// Without a server key, only requests from localhost are accepted. With one, a key in use may
/// call it from any machine.
pub async fn add_repo(
    ConnectInfo(peer): ConnectInfo<std::net::SocketAddr>,
    access: Option<Extension<Access>>,
    State(state): State<AppState>,
    RequestCaller(caller): RequestCaller,
    body: Result<Json<AddRepoBody>, JsonRejection>,
) -> Result<(StatusCode, Json<AddEntry>), ApiError> {
    super::ensure_local_without_key(access.as_deref(), peer, "adding a repo")?;
    let Json(body) = body.map_err(|e| ApiError::UnprocessableEntity(e.body_text()))?;
    let request = AddRepoRequest {
        source: body.source,
        slug: body.slug,
        local_path: None,
        workspace_dir: None,
        rules: AddRules::Api,
    };
    let entry = crate::repo_adds::start(&state, request).await?;
    let detail = format!("{} from {}", entry.slug, entry.source);
    crate::recorded::record(
        state.db_path.clone(),
        caller,
        QueueActionKind::RepoAdd,
        ActionRecord::default().with_detail(detail),
    )
    .await;
    Ok((StatusCode::ACCEPTED, Json(entry)))
}

#[utoipa::path(
    get,
    path = "/api/repos/adding",
    responses(
        (status = 200, description = "The repos being added, and the adds that failed since the server started", body = AddingList),
    ),
    tag = "repos",
)]
/// List the repos being added, and the adds that failed.
///
/// An entry goes when its repo is registered. A failed one stays, with git's message, until the
/// same source is added again or the server restarts.
pub async fn list_adding(State(state): State<AppState>) -> Json<AddingList> {
    Json(AddingList {
        adding: state.repo_adds.list(),
    })
}

#[utoipa::path(
    get,
    path = "/api/github/owners",
    responses(
        (status = 200, description = "The account `gh` uses on this machine, and its organisations", body = GithubOwners),
        (status = 502, description = "`gh` failed, with its message (`upstream_failed`)", body = ErrorResponse),
    ),
    tag = "repos",
)]
/// Show the GitHub account `gh` uses on the server's machine, and its organisations.
pub async fn github_owners(State(state): State<AppState>) -> Result<Json<GithubOwners>, ApiError> {
    let github = state.github.clone();
    let owners = crate::timings::spawn_blocking(move || github.owners())
        .await?
        .map_err(upstream)?;
    Ok(Json(owners))
}

/// Whose repos to list.
#[derive(Debug, Deserialize, utoipa::IntoParams)]
#[serde(deny_unknown_fields)]
#[into_params(parameter_in = Query)]
pub struct GithubReposQuery {
    /// An account or organisation; the account `gh` uses when left out.
    pub owner: Option<String>,
}

/// A GitHub repo, with whether it is registered.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct GithubRepo {
    /// `owner/name`.
    pub full_name: String,
    pub name: String,
    pub description: Option<String>,
    pub clone_url: String,
    pub ssh_url: String,
    pub default_branch: String,
    pub private: bool,
    /// The registered repo with this remote; `null` when it isn't registered.
    pub registered_repo_id: Option<String>,
}

/// `GET /api/github/repos`.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct GithubRepoList {
    /// At most 200.
    pub repos: Vec<GithubRepo>,
    /// GitHub has more than these.
    pub more: bool,
}

#[utoipa::path(
    get,
    path = "/api/github/repos",
    params(GithubReposQuery),
    responses(
        (status = 200, description = "The owner's repos, at most 200, each with whether it is registered", body = GithubRepoList),
        (status = 400, description = "An unknown parameter", body = ErrorResponse),
        (status = 502, description = "`gh` failed, with its message (`upstream_failed`)", body = ErrorResponse),
        (status = 500, description = "Internal error", body = ErrorResponse),
    ),
    tag = "repos",
)]
/// List an owner's GitHub repos, each with the registered repo it is, if any.
pub async fn github_repos(
    State(state): State<AppState>,
    Query(query): Query<GithubReposQuery>,
) -> Result<Json<GithubRepoList>, ApiError> {
    let github = state.github.clone();
    let owner = query.owner.filter(|o| !o.is_empty());
    let mut found = crate::timings::spawn_blocking(move || {
        github.repos(owner.as_deref(), GITHUB_REPOS_LIMIT + 1)
    })
    .await?
    .map_err(upstream)?;
    let more = found.len() > GITHUB_REPOS_LIMIT;
    found.truncate(GITHUB_REPOS_LIMIT);
    let config = state.config.read().await.clone();
    let registered = on_database(state.db_path.clone(), move |conn| {
        RepoManager::new(conn, &config).list()
    })
    .await?;
    let repos = found
        .into_iter()
        .map(|r: DiscoveredRepo| GithubRepo {
            registered_repo_id: conductor_core::repo::registered_id_for(
                &registered,
                &r.clone_url,
                &r.ssh_url,
            ),
            full_name: r.full_name,
            name: r.name,
            description: Some(r.description).filter(|d| !d.is_empty()),
            clone_url: r.clone_url,
            ssh_url: r.ssh_url,
            default_branch: r.default_branch,
            private: r.private,
        })
        .collect();
    Ok(Json(GithubRepoList { repos, more }))
}

/// A failure of `gh` is a 502 with its message.
fn upstream(e: conductor_core::error::ConductorError) -> ApiError {
    ApiError::Upstream(e.into_lookup_message())
}
