use std::collections::{BTreeMap, BTreeSet};

use utoipa::openapi::extensions::ExtensionsBuilder;
use utoipa::openapi::path::{Operation, PathItem};
use utoipa::openapi::schema::{
    AdditionalProperties, AnyOfBuilder, ArrayBuilder, ArrayItems, ObjectBuilder, Schema, Type,
};
use utoipa::openapi::security::{HttpAuthScheme, HttpBuilder, SecurityRequirement, SecurityScheme};
use utoipa::openapi::{Ref, RefOr};
use utoipa::{Modify, OpenApi, ToSchema};

use conductor_core::queue::ops::{queue_to_describe, ItemDetail};
use conductor_core::queue::pools::pools_to_describe;
use conductor_core::queue::runner::RunnerStatus;
use conductor_core::queue::step_pools::UnpooledStep;
use conductor_core::queue::watch::WatchModeStatus;
use conductor_core::queue::QueueStatusItem;
use conductor_core::waits::{ActionKind, Eligible, PersonRequestKind, ResourceWait, Wait};
use conductor_core::workflow::{
    ApiListedWorkflowRun, ApiWorkflowRun, BlockedOn, ConductorWorkflowRun,
    ListedConductorWorkflowRun, RunFigures, RunRefusal, RunReplacement, RunWaitsSoFar,
    UsageLimitState, WorkflowRunStatus, WorkflowRunStep, WorkflowStepStatus,
};
use conductor_core::worktree::{Worktree, WorktreeStatus};

use crate::api_docs::{LOCALHOST_ONLY, ROLE};
use crate::openapi_shapes::OwnShapes;

/// The introduction of the document: who may call the API, and what errors look like.
const DESCRIPTION: &str = "\
REST API for the Conductor multi-repo orchestration tool.

**Access.** By default the server listens on 127.0.0.1 only and has no login. Once the server \
has ever had a server key (`conductor server key create <name>`), a revoked one included, every \
route but `/health` needs `Authorization: Bearer <key>` with a key in use; a missing, unknown or \
revoked key gets 401 with an empty body. The server stores a server token (`conductor server \
token`, or `CONDUCTOR_SERVER_TOKEN`) as the key `server-token` when it starts. The server \
serves plain HTTP: off loopback, put a TLS terminator such as `tailscale serve` \
or Caddy in front of it.

**Roles.** A key has a role. A `person` key may call every route. A `machine` key may only read: \
any method but GET and HEAD gets a 403 with the code `role_not_allowed`. `x-role` names the role \
an operation needs: `machine` for one that either kind of key may call, `person` for one only a \
person key may. `GET /api/caller` says which key the caller holds.

**Localhost only.** Operations marked `x-localhost-only` refuse a request whose connection comes \
from another machine, but only while the server has never had a key. A proxy on this machine, \
such as `tailscale serve`, connects from localhost, so the requests it forwards are accepted. \
With a key, a request that brings a key in use may come from any machine.

**Host names.** Every route, `/health` included, answers only under this machine's names: its \
loopback names, the `CONDUCTOR_HOST` address when it is a single one, its Tailscale name and \
tailnet IPs (read when the server starts) unless `[server] tailscale_hosts = false`, and those in \
`[server] hosts` of conductor's config. Another `Host` gets a 403 with an `ErrorBody` whose code is \
`foreign_host`, whether or not the server has a key. A write (any method but GET, HEAD and \
OPTIONS) by a page of another origin gets a 403 with an `ErrorBody` whose code is \
`foreign_origin`, from every route.

**Errors.** Every error with a body is JSON with `code`, `message` and `ids`: decide by `code`, \
which is stable, show `message`, whose wording may change, and find what the error is about in \
`ids`. On conductor's own routes `ids` is empty, and the body also has `error`, the same text as \
`message`. `error` is deprecated: a later release removes it. An error that has no code of its \
own gets the code of its status: 400, 413, 415 and 422 `invalid_request`, 403 `forbidden`, 404 \
`not_found`, 405 `method_not_allowed`, 409 `conflict`, 500 `internal_error`, 501 \
`not_configured` and 502 `upstream_failed`. A path under `/api` that no route has is a 404 with \
the code `no_such_route`. A path, query string or body that can't be read keeps its status (400, \
413, 415 or 422), and a wrong method (405) its `Allow` header. The exceptions: a 401 has no \
body, and a wrong method on a route of runkon's, the pool routes (`/api/pools`) and those of the \
queue (`/api/queue`), has an empty body. runkon's routes answer an `ErrorBody`, which has no \
`error`. Nine queue routes are conductor's own and have an `ErrorResponse`: \
`/api/queue/milestone-report`, its old path `/api/queue/report` (deprecated), \
`/api/queue/trends`, `/api/queue/recap`, `/api/queue/watch-mode`, and `close-as-fixed`, \
`fix-from-note`, `use-finished-run` and `recheck` of an item.

**Values that may grow.** Every enum, text values included, may get more values in a later \
release: a client must accept a value, a `type` or `kind`, or a variant it doesn't know, and \
must not fail the whole answer for one. Each enum's description says so too. A tagged enum has \
a `discriminator` and a named schema for each variant. An optional field that is `null` when \
empty is an `anyOf` with `null`; one that is left out when empty is not in `required`.";

/// OpenAPI documentation for the Conductor REST API. Most schemas come from the paths' request
/// and response bodies; `components` lists the types that are flattened into those, and the
/// types they refer to.
#[derive(OpenApi)]
// No `version`: utoipa then uses this crate's, which is conductor's.
#[openapi(
    info(
        title = "Conductor API",
        description = DESCRIPTION
    ),
    // `OwnShapes` before runkon's routes are merged in: it shapes conductor's own schemas, and
    // runkon's are shaped already. `Roles` last: it marks every operation, also those the
    // others add.
    modifiers(&BearerAuth, &OwnShapes, &PoolRoutes, &QueueRoutes, &OldRoutes, &Roles),
    paths(
        // Health
        crate::routes::health::health,
        // SSE events
        crate::routes::events::event_stream,
        // Who is calling
        crate::routes::caller::get_caller,
        // Repos, and adding and removing them (#4586)
        crate::routes::repos::list_repos,
        crate::routes::repos::add_repo,
        crate::routes::repos::list_adding,
        crate::routes::repos::get_removal,
        crate::routes::repos::remove_repo,
        crate::routes::repos::github_owners,
        crate::routes::repos::github_repos,
        // Worktrees
        crate::routes::worktrees::list_worktrees,
        crate::routes::worktrees::get_worktree,
        // Agents
        crate::routes::agents::list_all_agent_runs,
        crate::routes::agents::get_agent_run_by_id,
        crate::routes::agents::get_agent_run_timeline,
        crate::routes::agents::get_agent_run_feedback_by_run_id,
        crate::routes::agents::submit_feedback,
        // Milestone queue; the others are runkon's, added below
        crate::routes::queue::get_queue_milestone_report,
        crate::routes::queue::get_queue_report,
        crate::routes::queue::get_queue_trends,
        crate::routes::queue::get_queue_recap,
        crate::routes::queue::close_queue_item_as_fixed,
        crate::routes::queue::fix_queue_item_from_note,
        crate::routes::queue::use_queue_item_finished_run,
        crate::routes::queue::recheck_queue_item,
        crate::routes::queue::put_watch_mode,
        // Which workflows use which pool; the pools themselves are runkon's, added below
        crate::pool_assignments::list_assignments,
        crate::pool_assignments::assign,
        crate::pool_assignments::unassign,
        // Open milestones
        crate::routes::milestones::list_milestones,
        crate::routes::milestones::get_milestone_ticket,
        // What a person is asked to answer
        crate::routes::needs_you::get_needs_you,
        // Whether conductor is idle
        crate::routes::idle::get_idle,
        // The devices that take Apple push
        crate::routes::push::register_device,
        crate::routes::push::remove_device,
        // A ticket sync now
        crate::routes::tickets::sync_tickets,
        crate::routes::tickets::get_ticket_flow,
        // Workflows
        crate::routes::workflows::list_all_workflow_runs_handler,
        crate::routes::workflows::get_workflow_run,
        crate::routes::workflows::get_workflow_steps,
        crate::routes::workflows::get_workflow_step_log,
        crate::routes::workflows::cancel_workflow,
        crate::routes::workflows::dismiss_workflow_run,
        crate::routes::workflows::pause_workflow_run,
        crate::routes::workflows::resume_workflow_endpoint,
        crate::routes::workflows::get_gate_plan,
        crate::routes::workflows::approve_gate,
        crate::routes::workflows::reject_gate,
        // What the requests cost (#4072)
        crate::timings::report::get_timings,
    ),
    components(schemas(
        ConductorWorkflowRun,
        // Named `WorkflowRun`: runkon 0.15's shape, with `blocked_on` (#3982).
        ApiWorkflowRun,
        // A run as the run list shows it (#4496). Named `ListedWorkflowRun`.
        ListedConductorWorkflowRun,
        ApiListedWorkflowRun,
        WorkflowRunStatus,
        BlockedOn,
        UsageLimitState,
        RunRefusal,
        // `replaced_by` of a run (#4799).
        RunReplacement,
        RunFigures,
        RunWaitsSoFar,
        // `releases_milestone` of a run and of `workflow_run_status_changed` (#4716).
        conductor_core::milestones::ReleasedMilestone,
        // `pull_request` of a run (#4794).
        conductor_core::workflow::RunPullRequest,
        WorkflowRunStep,
        WorkflowStepStatus,
        Worktree,
        WorktreeStatus,
        PersonRequestKind,
        Eligible,
        ActionKind,
        Wait,
        ResourceWait,
        // `unpooled` in `GET /api/pools`, which conductor adds to runkon's `PoolList`.
        UnpooledStep,
        // `command` on a pool holder that is a command (#4808), which conductor adds to runkon's
        // `HolderView`.
        conductor_core::queue::pool_commands::PoolCommand,
        // `runner_status` and an item's `detail`, which conductor adds to runkon's queue.
        RunnerStatus,
        conductor_core::queue::DiskHold,
        QueueStatusItem,
        // `watch_mode`, which conductor adds to runkon's queue (#3999).
        WatchModeStatus,
        // Whether an agent handles a request (#4473): `handling` in `GET /api/needs-you`.
        conductor_core::queue::watch::AgentHandling,
        conductor_core::queue::watch::HandlingReason,
        // Whether an agent may answer an item's request now (#4514): `agent_may` on a queue item
        // and its waiting gate.
        conductor_core::queue::watch::AgentMay,
        conductor_core::queue::watch::NotifyMode,
        crate::routes::workflows::ActiveStep,
        // `gate_approved_key` on a step, and `key` on a recap's action (#4536).
        conductor_core::queue::RecordedKey,
    ))
)]
pub struct ApiDoc;

/// Registers the `bearerAuth` scheme and requires it on every operation that doesn't opt out
/// (`/health` does, with `security(())`). The server enforces it once it has had a server key.
struct BearerAuth;

impl Modify for BearerAuth {
    fn modify(&self, openapi: &mut utoipa::openapi::OpenApi) {
        let components = openapi.components.get_or_insert_with(Default::default);
        components.add_security_scheme(
            "bearerAuth",
            SecurityScheme::Http(HttpBuilder::new().scheme(HttpAuthScheme::Bearer).build()),
        );
        openapi.security = Some(vec![SecurityRequirement::new(
            "bearerAuth",
            Vec::<String>::new(),
        )]);
    }
}

/// Marks each operation but `/health`'s with the role it needs ([`ROLE`]): `machine` for a `get`,
/// which either kind of key may call, and `person` for any other method, whose 403 then lists
/// `role_not_allowed`. The rule is the key check's, in front of every route ([`crate::auth`]).
struct Roles;

/// The role an operation of `method` (in lower case) needs.
fn role_for(method: &str) -> conductor_core::server_keys::KeyRole {
    use conductor_core::server_keys::KeyRole;
    if method == "get" {
        KeyRole::Machine
    } else {
        KeyRole::Person
    }
}

/// What a 403 of a change says about a `machine` key.
const ROLE_REFUSAL: &str = "a `machine` key (`role_not_allowed`)";

impl Modify for Roles {
    fn modify(&self, openapi: &mut utoipa::openapi::OpenApi) {
        for (path, item) in openapi.paths.paths.iter_mut() {
            if path == "/health" {
                continue;
            }
            for (method, operation) in operations_of(item) {
                let role = role_for(method);
                let mark = ExtensionsBuilder::new().add(ROLE, role.name()).build();
                operation
                    .extensions
                    .get_or_insert_with(Default::default)
                    .merge(mark);
                if role == conductor_core::server_keys::KeyRole::Machine {
                    continue;
                }
                let responses = &mut operation.responses.responses;
                match responses.get_mut("403") {
                    Some(RefOr::T(forbidden)) => {
                        let said = forbidden.description.trim_end_matches('.');
                        forbidden.description = format!("{said}, or {ROLE_REFUSAL}");
                    }
                    Some(RefOr::Ref(_)) => {}
                    None => {
                        let forbidden = utoipa::openapi::ResponseBuilder::new()
                            .description(capitalized(ROLE_REFUSAL))
                            .content(
                                "application/json",
                                utoipa::openapi::ContentBuilder::new()
                                    .schema(Some(Ref::from_schema_name("ErrorResponse")))
                                    .build(),
                            )
                            .build();
                        responses.insert("403".to_string(), RefOr::T(forbidden));
                    }
                }
            }
        }
    }
}

/// `text` with its first letter in upper case.
fn capitalized(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

/// Marks the routes kept under an old path as deprecated. Not with `#[deprecated]` on the handler,
/// which would warn at each use of it.
struct OldRoutes;

/// The routes kept under an old path, which a client should no longer call.
const DEPRECATED_PATHS: [&str; 1] = ["/api/queue/report"];

impl Modify for OldRoutes {
    fn modify(&self, openapi: &mut utoipa::openapi::OpenApi) {
        for path in DEPRECATED_PATHS {
            let Some(item) = openapi.paths.paths.get_mut(path) else {
                continue;
            };
            for (_, operation) in operations_of(item) {
                operation.deprecated = Some(utoipa::openapi::Deprecated::True);
            }
        }
    }
}

/// Adds runkon's description of the pool routes, as [`crate::pools::router`] serves them.
struct PoolRoutes;

/// The operations [`crate::pools::router`] mounts: the pools', with no queue or runs, so the
/// description has the pool routes only.
fn pool_routes() -> runkon_http::Ops {
    runkon_http::Ops::from(pools_to_describe())
}

impl Modify for PoolRoutes {
    fn modify(&self, openapi: &mut utoipa::openapi::OpenApi) {
        let mut pools = runkon_http::openapi::with_changes(&pool_routes());
        // Conductor has an event stream of its own, at the same path.
        pools.paths.paths.remove("/events");
        if let Some(components) = &mut pools.components {
            for name in ["Changes", "Topic"] {
                components.schemas.remove(name);
            }
        }
        let paths = std::mem::take(&mut pools.paths.paths);
        for (path, mut item) in paths {
            let reads = item.get.iter_mut().map(|operation| (operation, false));
            let changes = [&mut item.put, &mut item.delete]
                .into_iter()
                .flatten()
                .map(|operation| (operation, true));
            for (operation, localhost_only) in reads.chain(changes) {
                operation.tags = Some(vec!["pools".to_string()]);
                // The key check in front of every route answers first, with an empty body.
                operation.responses.responses.remove("401");
                if localhost_only {
                    let mark = ExtensionsBuilder::new().add(LOCALHOST_ONLY, true).build();
                    operation.extensions = Some(mark);
                }
            }
            pools.paths.paths.insert(format!("/api{path}"), item);
        }
        openapi.merge(pools);
        add_unpooled(openapi);
        add_item_id(openapi);
        add_command(openapi);
    }
}

/// `item_id` on runkon's `HolderView`, which [`crate::pools::router`] adds to the holders and
/// waiters of `GET /api/pools` that belong to a queue item (#4264).
fn add_item_id(openapi: &mut utoipa::openapi::OpenApi) {
    let holder = openapi
        .components
        .as_mut()
        .and_then(|components| components.schemas.get_mut("HolderView"));
    let Some(RefOr::T(Schema::Object(holder))) = holder else {
        return;
    };
    let item_id = ObjectBuilder::new()
        .schema_type(Type::String)
        .description(Some(
            "In `GET /api/pools` only: the queue item the holder belongs to, when it does: a \
             queue item holder's own item, or the item whose run (or the root of that run's \
             tree) holds or waits for the place, such as its `prepare-merge` run. A command \
             (`kind` `process`) belongs to the item of the run in its `command`, by the same \
             rule. Absent when it belongs to no queue item (#4264).",
        ))
        .build();
    holder
        .properties
        .insert("item_id".to_string(), RefOr::T(Schema::Object(item_id)));
}

/// `command` on runkon's `HolderView`, which [`crate::pools::router`] adds to the holders and
/// waiters of `GET /api/pools` that are a command of `queue pool run` (#4808).
fn add_command(openapi: &mut utoipa::openapi::OpenApi) {
    let holder = openapi
        .components
        .as_mut()
        .and_then(|components| components.schemas.get_mut("HolderView"));
    let Some(RefOr::T(Schema::Object(holder))) = holder else {
        return;
    };
    let command = AnyOfBuilder::new()
        .item(Ref::from_schema_name(
            conductor_core::queue::pool_commands::PoolCommand::name(),
        ))
        .item(ObjectBuilder::new().schema_type(Type::Null))
        .description(Some(
            "For a holder of `kind` `process` only, a command started with `conductor queue pool \
             run`: its program, what it is for, and the run and step that started it (#4808). \
             Its arguments never show. Null for a command that an older conductor started, \
             about which nothing is known. Absent for a run and a queue item. The same in \
             `GET /api/pools`, `conductor queue pool list --json` and the MCP tool \
             `conductor_queue_pool_list`.",
        ))
        .build();
    holder
        .properties
        .insert("command".to_string(), RefOr::T(Schema::AnyOf(command)));
}

/// `unpooled` in runkon's `PoolList`, as [`crate::pools::router`] adds it to `GET /api/pools`.
fn add_unpooled(openapi: &mut utoipa::openapi::OpenApi) {
    let list = openapi
        .components
        .as_mut()
        .and_then(|components| components.schemas.get_mut("PoolList"));
    let Some(RefOr::T(Schema::Object(list))) = list else {
        return;
    };
    let unpooled = ArrayBuilder::new()
        .items(Ref::from_schema_name("UnpooledStep"))
        .description(Some(
            "The running steps in no pool, also those of runs started outside the queue, \
             oldest first (#4189). A step that waits at a gate, for the usage limit or for a \
             merge ahead isn't running, and isn't listed.",
        ))
        .build();
    list.properties
        .insert("unpooled".to_string(), RefOr::T(Schema::Array(unpooled)));
    list.required.push("unpooled".to_string());
}

/// Adds runkon's description of the queue's routes, as [`crate::queue_routes::router`] serves them.
struct QueueRoutes;

/// The start of a reference to a schema.
const SCHEMAS: &str = "#/components/schemas/";

/// The operations [`crate::queue_routes::router`] mounts for a request, over an empty queue.
fn queue_operations() -> runkon_http::Ops {
    let queue = queue_to_describe().expect("an empty database in memory opens");
    runkon_http::Ops::from(pools_to_describe()).with_queue(queue)
}

/// What `GET` of [`crate::queue_routes::LIST`] does, beyond runkon's one line.
const LIST_DESCRIPTION: &str = "\
The queue's items in order, without the finished ones unless `items=all`, read from the database \
alone: a request never asks GitHub and changes nothing. The `queue_changed` event on \
`/api/events` says when to fetch it again. It isn't sent when only the progress of a \
`running_step` changed: `workflow_step_progress` has that.

Each item has runkon's own fields and, in `detail`, conductor's: those of `conductor queue status \
--json`. In `detail`, `stage` is from a closed set, and `display` (`label`, `detail`, `tone`, \
`icon`) says how to show an item whose `state` a client doesn't know. A client matches a run to \
its item through `active_run_id` and `run_ids`. `waiting_on[].reason` is `not_merged` for a \
blocker that is a synced ticket. For one that isn't, `ticket_id` is `null` and `reason` says in words what \
the last sync of the blocked ticket found. Readiness is what the queue runner or `conductor queue \
status` last stored.

An item has two waits. `detail.wait` is the one conductor shows. `wait` is runkon's, in its own \
terms: for up to one lease after the queue runner was killed, it and `runner.live` still count the \
runner as there. `detail.wait` and `runner_status.running` check its process.";

/// What the operation at `path`, as runkon names it, does in conductor beyond runkon's one line.
fn queue_description(method: &str, path: &str) -> Option<&'static str> {
    Some(match (method, path) {
        ("get", "/queue") => LIST_DESCRIPTION,
        ("get", "/queue/{item}") => "The item as the list has it, also once it is finished.",
        ("post", "/queue") => {
            "\
Each item is a ticket. One that conductor hasn't synced yet syncs its repo's tickets first, once \
for all the tickets of the repo, as `POST /api/tickets/sync` does. One still unknown then is \
refused with `invalid_request`, whose message says the repo was synced. Tickets conductor knows \
cause no sync. By default they go behind every item. A ticket that is in the queue already \
is left out and listed in `already_queued`. When one is refused, none is added: the code is `not_allowed` for an umbrella ticket (unless `force`), a ticket whose PR \
merged or whose finished item is still in the queue, and a base that doesn't fit the ticket's \
milestone. The check that a PR merged asks GitHub. Same as `conductor queue add`, which skips the \
tickets it refuses and adds the others."
        }
        ("post", "/queue/move") => {
            "\
`place` is `\"first\"`, `\"last\"`, `{\"before\": \"<item id>\"}`, `{\"after\": \"<item id>\"}` or \
`{\"before_unstarted\": {\"preparatory\": [\"check\"]}}`. The last one is what `conductor queue move \
--first` does: behind the items that started, and an item whose ticket is only being checked \
didn't start. `\"first\"` goes ahead of the started ones too. The order matters only for \
items that haven't started."
        }
        ("post", "/queue/remove") => {
            "\
Refused with `item_in_flight` while a run of the item, or the check of its ticket, hasn't ended: \
wait for it, or cancel it. Refused with `not_allowed` for an approved or prepared item whose merge \
may start, and for one whose run stopped at the usage limit and will be resumed. The answer has \
each item as it was. Same as `conductor queue remove`."
        }
        ("post", "/queue/{item}/retry") => {
            "\
Send the `option` of an entry of the item's `detail.retry.options`, or none for the first of \
`park.options`. An entry whose `option` is null has a route of its own: `close-as-fixed`, \
`fix-from-note` or `use-finished-run`. The queue runner picks the retry up; `runner_live` says \
whether one is there. `message` says for a person what the retry does and when the ticket starts, \
as `conductor queue retry` prints it. An item that waits for a sign-off offers no option. Without an \
option, a failed ticket run resumes from the recommended step, as `conductor queue retry` does; one \
that can't be resumed is refused with 409 `queue_retry_unavailable` and the reason, and nothing \
changes: send the `start_over` entry's option to start it over. So is one whose run completed \
after the item was parked: `use-finished-run` takes it on from that run's result. Conductor \
adds one field: `max_turns` (at least 1) gives the step a `resume_from` option names a limit of \
that many turns, for each of its attempts in that run, as `conductor queue retry --from-step \
<step> --max-turns N` does. It needs a `resume_from` option with a `step`, an agent step of the \
run; otherwise it is refused with 400 `invalid_request`, and nothing changes. A retry without it \
gives the run's steps their usual limits again."
        }
        ("post", "/queue/{item}/after") => {
            "\
Retry a failed item once `other` merged, with `option` as in a retry. An `other` that already \
merged is refused with `invalid_after` unless `accept_done` is set: the retry is then made at the \
runner's next poll. Same as `conductor queue retry --after`. With `phase` `merge` and no option, \
hold the merge of an item that didn't fail until `other` is done, as `conductor queue hold` does; \
any other `phase`, and an item that didn't fail without one, are refused with `not_allowed`."
        }
        ("delete", "/queue/{item}/after") => {
            "\
Release the hold on an item's merge, as `conductor queue hold --clear` does. A retry that waits \
for another item is refused with `not_allowed`: retry the item instead."
        }
        ("post", "/queue/{item}/fixing") => {
            "\
Same as `conductor queue fixing`: `note` is needed and has at most 200 characters, `until` is at \
most 24 hours ahead, and only a failed item is marked; anything else is refused with \
`not_allowed`."
        }
        ("delete", "/queue/{item}/fixing") => "Same as `conductor queue fixing --clear`.",
        ("put", "/queue/pause") => {
            "\
Nothing new starts, and the runs that are going finish. `reason` is needed and has at most 200 \
characters, and `until` is at most 30 days ahead; without it the pause lasts until it is cleared. \
`allow` says what still starts. `nothing`, the default, also keeps a run whose gate was answered \
from getting a place. `conductor queue pause` sends `started_runs`, and \
`started_runs_and_finish_phases` with `--let-merges-finish`. A pause replaces the one before. \
Conductor adds two fields: `in_flight` (true) also pauses the runs of the items under way at \
their next step, and `except` lists tickets (`12` or `repo#12`) that the pause leaves out. The \
answer then has `paused_runs`, `kept_runs` and `unknown_except`. Clearing the pause also resumes \
the runs that `in_flight` paused, and its answer lists them in `resumed_runs`."
        }
        _ => return None,
    })
}

/// The operations of `item`, each with its method in lower case.
fn operations_of(item: &mut PathItem) -> impl Iterator<Item = (&'static str, &mut Operation)> {
    [
        ("get", &mut item.get),
        ("post", &mut item.post),
        ("put", &mut item.put),
        ("delete", &mut item.delete),
    ]
    .into_iter()
    .filter_map(|(method, operation)| Some((method, operation.as_mut()?)))
}

impl Modify for QueueRoutes {
    fn modify(&self, openapi: &mut utoipa::openapi::OpenApi) {
        let mut runkon = runkon_http::openapi::with_changes(&queue_operations());
        let paths = std::mem::take(&mut runkon.paths.paths);
        for (path, mut item) in paths {
            // The pools' are described above, and the event stream is conductor's own.
            if path != "/queue" && !path.starts_with("/queue/") {
                continue;
            }
            for (method, operation) in operations_of(&mut item) {
                operation.tags = Some(vec!["queue".to_string()]);
                operation.description = queue_description(method, &path).map(str::to_string);
                // The key check in front of every route answers first, with an empty body.
                operation.responses.responses.remove("401");
                for parameter in operation.parameters.iter_mut().flatten() {
                    if parameter.name == "item" {
                        parameter.name = "item_id".to_string();
                    }
                }
                if method != "get" {
                    let mark = ExtensionsBuilder::new().add(LOCALHOST_ONLY, true).build();
                    operation.extensions = Some(mark);
                }
            }
            let path = format!("/api{}", path.replace("{item}", "{item_id}"));
            runkon.paths.paths.insert(path, item);
        }

        let own = openapi.components.get_or_insert_with(Default::default);
        if let Some(components) = &mut runkon.components {
            let schemas = &mut components.schemas;
            // The detail's schema is conductor's, and so are the ones it refers to.
            schemas.remove(&*ItemDetail::name());
            // Every other one is in the document already, or gets there under its own name, or
            // under another when conductor has a different one of that name.
            schemas.retain(|name, schema| own.schemas.get(name) != Some(&*schema));
            let renamed: BTreeMap<String, String> = schemas
                .keys()
                .filter(|name| own.schemas.contains_key(*name))
                .map(|name| (name.clone(), format!("Runkon{name}")))
                .collect();
            let mut rename = |name: &mut String| {
                if let Some(new) = renamed.get(name) {
                    *name = new.clone();
                }
            };
            *schemas = std::mem::take(schemas)
                .into_iter()
                .map(|(mut name, mut schema)| {
                    rename(&mut name);
                    each_reference(&mut schema, &mut rename);
                    (name, schema)
                })
                .collect();
            let paths = runkon.paths.paths.values_mut();
            for (_, operation) in paths.flat_map(operations_of) {
                each_reference_of(operation, &mut rename);
            }
            keep_reached(&mut runkon);
        }
        openapi.merge(runkon);
        add_queue_fields(openapi);
        add_retry_message(openapi);
    }
}

/// Call `visit` with the name of each schema that `operation` refers to, which it may change.
fn each_reference_of(operation: &mut Operation, visit: &mut dyn FnMut(&mut String)) {
    let body = operation.request_body.iter_mut();
    for content in body.flat_map(|body| body.content.values_mut()) {
        if let Some(schema) = &mut content.schema {
            each_reference(schema, visit);
        }
    }
    for response in operation.responses.responses.values_mut() {
        let RefOr::T(response) = response else {
            continue;
        };
        for content in response.content.values_mut() {
            if let Some(schema) = &mut content.schema {
                each_reference(schema, visit);
            }
        }
    }
    for parameter in operation.parameters.iter_mut().flatten() {
        if let Some(schema) = &mut parameter.schema {
            each_reference(schema, visit);
        }
    }
}

/// Call `visit` with the name of each schema that `schema` refers to, which it may change: those
/// of its `$ref`s, and those a `discriminator`'s mapping leads to.
fn each_reference(schema: &mut RefOr<Schema>, visit: &mut dyn FnMut(&mut String)) {
    match schema {
        RefOr::Ref(reference) => {
            if let Some(name) = reference.ref_location.strip_prefix(SCHEMAS) {
                let mut name = name.to_string();
                visit(&mut name);
                reference.ref_location = format!("{SCHEMAS}{name}");
            }
        }
        RefOr::T(Schema::Array(array)) => {
            if let ArrayItems::RefOrSchema(items) = &mut array.items {
                each_reference(items, visit);
            }
        }
        RefOr::T(Schema::Object(object)) => {
            for property in object.properties.values_mut() {
                each_reference(property, visit);
            }
            if let Some(AdditionalProperties::RefOr(values)) =
                object.additional_properties.as_deref_mut()
            {
                each_reference(values, visit);
            }
        }
        RefOr::T(Schema::OneOf(one)) => {
            one.items.iter_mut().for_each(|s| each_reference(s, visit));
            // The mapping names the variants too, which a rename must reach.
            let mapping = one
                .discriminator
                .iter_mut()
                .flat_map(|d| d.mapping.values_mut());
            for target in mapping {
                if let Some(name) = target.strip_prefix(SCHEMAS) {
                    let mut name = name.to_string();
                    visit(&mut name);
                    *target = format!("{SCHEMAS}{name}");
                }
            }
        }
        RefOr::T(Schema::AllOf(all)) => {
            all.items.iter_mut().for_each(|s| each_reference(s, visit));
        }
        RefOr::T(Schema::AnyOf(any)) => {
            any.items.iter_mut().for_each(|s| each_reference(s, visit));
        }
        RefOr::T(_) => {}
    }
}

/// Leave out the schemas of `doc` that none of its operations refers to, directly or through
/// another: those of the routes that aren't served.
fn keep_reached(doc: &mut utoipa::openapi::OpenApi) {
    let Some(components) = &mut doc.components else {
        return;
    };
    let mut found = Vec::new();
    let mut note = |name: &mut String| found.push(name.clone());
    let paths = doc.paths.paths.values_mut();
    for (_, operation) in paths.flat_map(operations_of) {
        each_reference_of(operation, &mut note);
    }
    let mut reached = BTreeSet::new();
    while let Some(name) = found.pop() {
        if let Some(schema) = components.schemas.get_mut(&name) {
            if reached.insert(name) {
                each_reference(schema, &mut |name| found.push(name.clone()));
            }
        }
    }
    components.schemas.retain(|name, _| reached.contains(name));
}

/// What [`crate::queue_routes::router`] adds to runkon's queue, and that an item's `detail` may be
/// null.
fn add_queue_fields(openapi: &mut utoipa::openapi::OpenApi) {
    let Some(components) = &mut openapi.components else {
        return;
    };
    if let Some(RefOr::T(Schema::Object(queue))) = components.schemas.get_mut("QueueView") {
        let in_flight = ObjectBuilder::new()
            .schema_type(Type::Boolean)
            .description(Some(
                "Whether something of the queue is going: an item is running, preparing or \
                 merging, a ticket check is running, or an approved or prepared item can still \
                 merge. A paused queue has drained once it is false.",
            ))
            .build();
        queue.properties.insert(
            "runner_status".to_string(),
            Ref::from_schema_name(RunnerStatus::name()).into(),
        );
        queue
            .properties
            .insert("in_flight".to_string(), RefOr::T(Schema::Object(in_flight)));
        queue.properties.insert(
            "watch_mode".to_string(),
            Ref::from_schema_name(WatchModeStatus::name()).into(),
        );
        for field in ["runner_status", "in_flight", "watch_mode"] {
            queue.required.push(field.to_string());
        }
    }
    if let Some(RefOr::T(Schema::Object(item))) = components.schemas.get_mut("ItemView") {
        let detail = AnyOfBuilder::new()
            .item(Ref::from_schema_name(ItemDetail::name()))
            .item(ObjectBuilder::new().schema_type(Type::Null))
            .description(Some(
                "Conductor's fields of the item, as `conductor queue status --json` has them. \
                 Null for an item whose stored data can't be read.",
            ))
            .build();
        item.properties
            .insert("detail".to_string(), RefOr::T(Schema::AnyOf(detail)));
    }
}

/// The `message` that [`crate::queue_routes::router`] adds to runkon's answer to a retry. The other
/// changes of an item answer without one, so the retry's answer gets a schema of its own.
fn add_retry_message(openapi: &mut utoipa::openapi::OpenApi) {
    let Some(components) = &mut openapi.components else {
        return;
    };
    let Some(RefOr::T(Schema::Object(changed))) = components.schemas.get("ItemChanged") else {
        return;
    };
    let mut retried = changed.clone();
    retried.description = Some(
        "The item after the retry, whether a runner is live to act on it, and what happens now."
            .to_string(),
    );
    let message = ObjectBuilder::new()
        .schema_type(Type::String)
        .description(Some(
            "What happens now, in words for a person, also when no queue runner is running",
        ))
        .build();
    retried
        .properties
        .insert("message".to_string(), RefOr::T(Schema::Object(message)));
    retried.required.push("message".to_string());
    let retried = RefOr::T(Schema::Object(retried));
    components
        .schemas
        .insert("ItemRetried".to_string(), retried);
    let retry = openapi.paths.paths.get_mut("/api/queue/{item_id}/retry");
    if let Some(operation) = retry.and_then(|path| path.post.as_mut()) {
        each_reference_of(operation, &mut |name| {
            if name == "ItemChanged" {
                *name = "ItemRetried".to_string();
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api_docs::operations;
    use crate::queue_routes;
    use serde_json::{json, Value};

    fn is_pool_path(path: &str) -> bool {
        path == "/api/pools" || path.starts_with("/api/pools/")
    }

    /// The queue's routes that are conductor's own.
    const OWN_QUEUE_PATHS: [&str; 9] = [
        "/api/queue/milestone-report",
        "/api/queue/report",
        "/api/queue/trends",
        "/api/queue/recap",
        "/api/queue/{item_id}/close-as-fixed",
        "/api/queue/{item_id}/fix-from-note",
        "/api/queue/{item_id}/use-finished-run",
        "/api/queue/{item_id}/recheck",
        "/api/queue/watch-mode",
    ];

    /// The queue's routes that are runkon's.
    fn is_runkon_queue_path(path: &str) -> bool {
        let of_queue = path == queue_routes::LIST || path.starts_with("/api/queue/");
        of_queue && !OWN_QUEUE_PATHS.contains(&path)
    }

    /// The fields every error body has.
    const ERROR_FIELDS: [&str; 3] = ["code", "message", "ids"];

    /// What the document leaves out about its operations, one line per problem. Every error with
    /// a body must be JSON, an `ErrorResponse` or runkon's `ErrorBody`, that requires
    /// [`ERROR_FIELDS`]: a new route's errors are checked as it is documented.
    fn problems(doc: &Value) -> Vec<String> {
        let mut out = Vec::new();
        for op in operations(doc) {
            let name = format!("{} {}", op.method, op.path);
            let mut problem = |text: String| out.push(format!("{name}: {text}"));

            let summary = op.value["summary"].as_str().unwrap_or_default().trim();
            if summary.is_empty() {
                problem("no summary: start the handler's doc comment with one".into());
            } else if summary.contains('\n') {
                problem("the summary (the doc comment's first paragraph) isn't one line".into());
            } else if summary.contains(op.path) {
                problem("the summary repeats the path: say what the route does".into());
            }

            let empty = serde_json::Map::new();
            let responses = op.value["responses"].as_object().unwrap_or(&empty);
            if !responses.keys().any(|status| status.starts_with('2')) {
                problem("no 2xx response".into());
            }
            for (status, response) in responses {
                // 204 and 304 never have a body.
                if status == "204" || status == "304" {
                    continue;
                }
                let content = response["content"].as_object().unwrap_or(&empty);
                if content.is_empty() {
                    problem(format!("{status} has no body described"));
                }
                for (content_type, media) in content {
                    let schema = &media["schema"];
                    if schema.as_object().is_none_or(|s| s.is_empty()) {
                        problem(format!("{status} {content_type} has no schema"));
                    }
                    let is_error = status.starts_with('4') || status.starts_with('5');
                    // runkon's routes have its error body.
                    let is_runkon = is_pool_path(op.path) || is_runkon_queue_path(op.path);
                    let error = if is_runkon {
                        "ErrorBody"
                    } else {
                        "ErrorResponse"
                    };
                    if !is_error {
                        continue;
                    }
                    if content_type != "application/json" {
                        problem(format!("{status} {content_type} isn't JSON"));
                        continue;
                    }
                    if schema["$ref"] != format!("#/components/schemas/{error}") {
                        problem(format!("{status} isn't an {error}"));
                    }
                    // Every error body has runkon's fields, which a client decides by.
                    let resolved = match schema["$ref"].as_str() {
                        Some(reference) => {
                            let name = reference.trim_start_matches("#/components/schemas/");
                            &doc["components"]["schemas"][name]
                        }
                        None => schema,
                    };
                    let required = resolved["required"].as_array();
                    let lacks: Vec<String> = ERROR_FIELDS
                        .iter()
                        .filter(|field| {
                            !required.is_some_and(|required| required.contains(&json!(field)))
                        })
                        .map(|field| format!("`{field}`"))
                        .collect();
                    if !lacks.is_empty() {
                        problem(format!(
                            "{status}'s body doesn't require {}",
                            lacks.join(", ")
                        ));
                    }
                }
            }
        }
        out
    }

    #[test]
    fn every_operation_is_fully_described() {
        let doc = serde_json::to_value(ApiDoc::openapi()).unwrap();
        assert!(operations(&doc).count() > 0);
        let problems = problems(&doc);
        assert!(problems.is_empty(), "{}", problems.join("\n"));
    }

    #[test]
    fn incomplete_operations_are_reported() {
        let text = json!({"schema": {"type": "string"}});
        let doc = json!({
            "components": {"schemas": {
                // An error body without `ids`.
                "ErrorResponse": {"type": "object", "required": ["code", "message"]},
            }},
            "paths": {
                "/bare": {"get": {"responses": {}}},
                "/echo": {"get": {
                    "summary": "GET /echo",
                    "responses": {"200": {"description": "ok"}, "204": {"description": "ok"}},
                }},
                "/long": {"post": {
                    "summary": "Two\nlines",
                    "responses": {
                        "200": {"content": {"application/json": {}}},
                        "400": {"content": {"text/plain": text}},
                        "404": {"content": {"application/json": text}},
                    },
                }},
                "/api/pools": {"get": {
                    "summary": "Pools",
                    "responses": {
                        "200": {"content": {"text/plain": text}},
                        "403": {"content": {"application/json": {
                            "schema": {"$ref": "#/components/schemas/ErrorResponse"},
                        }}},
                    },
                }},
            },
        });
        let expected = [
            "get /api/pools: 403 isn't an ErrorBody",
            "get /api/pools: 403's body doesn't require `ids`",
            "get /bare: no summary",
            "get /bare: no 2xx response",
            "get /echo: the summary repeats the path",
            "get /echo: 200 has no body described",
            "post /long: the summary (the doc comment's first paragraph) isn't one line",
            "post /long: 200 application/json has no schema",
            "post /long: 400 text/plain isn't JSON",
            "post /long: 404 isn't an ErrorResponse",
            "post /long: 404's body doesn't require `code`, `message`, `ids`",
        ];
        let problems = problems(&doc);
        assert_eq!(problems.len(), expected.len(), "{problems:#?}");
        for (problem, start) in problems.iter().zip(expected) {
            assert!(problem.starts_with(start), "{problem:?} isn't {start:?}");
        }
    }

    /// conductor's error body has runkon's fields, all required, and the old `error` beside them,
    /// deprecated.
    #[test]
    fn error_response_has_runkons_fields_and_a_deprecated_error() {
        let doc = serde_json::to_value(ApiDoc::openapi()).unwrap();
        let schema = &doc["components"]["schemas"]["ErrorResponse"];
        let required: BTreeSet<&str> = schema["required"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert_eq!(
            required,
            BTreeSet::from(["code", "message", "ids", "error"]),
            "{schema:#}"
        );
        assert_eq!(
            schema["properties"]["error"]["deprecated"], true,
            "{schema:#}"
        );
        assert_eq!(
            schema["properties"]["ids"]["items"]["$ref"], "#/components/schemas/RefusedId",
            "{schema:#}"
        );
        assert_ne!(schema["properties"]["code"]["deprecated"], true);
    }

    #[test]
    fn bearer_scheme_is_listed_and_health_is_open() {
        let doc = serde_json::to_value(ApiDoc::openapi()).unwrap();
        let scheme = &doc["components"]["securitySchemes"]["bearerAuth"];
        assert_eq!(scheme["type"], "http");
        assert_eq!(scheme["scheme"], "bearer");
        assert_eq!(doc["security"], json!([{"bearerAuth": []}]));
        assert_eq!(doc["paths"]["/health"]["get"]["security"], json!([{}]));
    }

    /// Tests that depend on the release's version: the release runs them after the version bump
    /// (docs/development.md, "Tests that depend on the version").
    mod release_version {
        use super::*;

        #[test]
        fn served_version_is_conductors() {
            assert_eq!(ApiDoc::openapi().info.version, env!("CARGO_PKG_VERSION"));
        }
    }

    /// The `(method, path)` pairs that the router in `source` serves. axum can't list them, so
    /// this reads the code, and fails on anything but plain `.route("<path>", get(handler))`
    /// calls: a route added in another way must not go unnoticed.
    fn routes_in(source: &str) -> Result<BTreeSet<(String, String)>, String> {
        let code: String = source
            .split("#[cfg(test)]")
            .next()
            .unwrap_or_default()
            .lines()
            .filter(|line| !line.trim_start().starts_with("//"))
            .flat_map(|line| line.chars().filter(|c| !c.is_whitespace()))
            .collect();
        let unexpected = |rest: &str| {
            let start: String = rest.chars().take(60).collect();
            format!("can't read the router at `{start}`: teach this test about it")
        };
        let (_, mut rest) = code
            .split_once("Router::new()")
            .ok_or_else(|| unexpected(&code))?;
        let mut routes = BTreeSet::new();
        while !rest.starts_with('}') {
            let (path, mut methods) = rest
                .strip_prefix(".route(\"")
                .and_then(|r| r.split_once("\","))
                .ok_or_else(|| unexpected(rest))?;
            loop {
                let (method, after) = methods
                    .split_once('(')
                    .filter(|(m, _)| ["get", "post", "put", "patch", "delete"].contains(m))
                    .ok_or_else(|| unexpected(methods))?;
                let (_, after) = after
                    .split_once(')')
                    .filter(|(handler, _)| !handler.contains('('))
                    .ok_or_else(|| unexpected(methods))?;
                routes.insert((method.to_string(), path.to_string()));
                match after.strip_prefix('.') {
                    Some(next) => methods = next,
                    None => {
                        rest = after
                            .strip_prefix(',')
                            .unwrap_or(after)
                            .strip_prefix(')')
                            .ok_or_else(|| unexpected(after))?;
                        break;
                    }
                }
            }
        }
        if rest.contains("Router::new()") {
            return Err(unexpected(rest));
        }
        Ok(routes)
    }

    #[test]
    fn every_route_is_documented() {
        let doc = serde_json::to_value(ApiDoc::openapi()).unwrap();
        let documented: BTreeSet<(String, String)> = operations(&doc)
            .map(|op| (op.method.to_string(), op.path.to_string()))
            .collect();
        let (pools, documented): (BTreeSet<_>, BTreeSet<_>) = documented
            .into_iter()
            .partition(|(_, path)| is_pool_path(path));
        let (queue, documented): (BTreeSet<_>, BTreeSet<_>) = documented
            .into_iter()
            .partition(|(_, path)| is_runkon_queue_path(path));
        let mut served = routes_in(include_str!("routes/mod.rs")).unwrap();
        served.extend(routes_in(include_str!("pool_assignments.rs")).unwrap());
        let (_, retries) = include_str!("routes/queue.rs")
            .split_once("fn retries()")
            .unwrap();
        served.extend(routes_in(&first_function(retries)).unwrap());
        let (_, sync) = include_str!("routes/tickets.rs")
            .split_once("fn sync_route()")
            .unwrap();
        served.extend(routes_in(&first_function(sync)).unwrap());
        assert_eq!(
            served, documented,
            "left: the routers in routes/mod.rs, routes/queue.rs, routes/tickets.rs and pool_assignments.rs, right: \
             the paths in openapi.rs"
        );

        // `pools::router` forwards every path under `/api/pools` to runkon's router, which is
        // made from the same table as this description.
        let runkon =
            serde_json::to_value(runkon_http::openapi::with_changes(&super::pool_routes()))
                .unwrap();
        let served: BTreeSet<(String, String)> = operations(&runkon)
            .filter(|op| op.path != "/events")
            .map(|op| (op.method.to_string(), format!("/api{}", op.path)))
            .collect();
        assert_eq!(served, pools, "left: runkon's routes, right: ours");

        // `queue_routes::router` does the same with every path under `/api/queue`.
        let runkon =
            serde_json::to_value(runkon_http::openapi::with_changes(&queue_operations())).unwrap();
        let served: BTreeSet<(String, String)> = operations(&runkon)
            .filter(|op| op.path.starts_with("/queue"))
            .map(|op| {
                let path = op.path.replace("{item}", "{item_id}");
                (op.method.to_string(), format!("/api{path}"))
            })
            .collect();
        assert!(served.len() > 2, "{served:?}");
        assert_eq!(served, queue, "left: runkon's queue routes, right: ours");
    }

    /// `source` up to the end of its first function.
    fn first_function(source: &str) -> String {
        let end = source.find("\n}\n").expect("a function ends");
        source[..end + 3].to_string()
    }

    #[test]
    fn queue_changes_are_marked_as_they_are_served() {
        let doc = serde_json::to_value(ApiDoc::openapi()).unwrap();
        let queue = operations(&doc)
            .filter(|op| op.path == queue_routes::LIST || op.path.starts_with("/api/queue/"));
        let mut changes = 0;
        for op in queue {
            let name = format!("{} {}", op.method, op.path);
            assert_eq!(op.value["tags"], json!(["queue"]), "{name}");
            assert!(op.value["responses"].get("401").is_none(), "{name}");
            assert_eq!(
                op.value[LOCALHOST_ONLY] == true,
                op.method != "get",
                "{name}"
            );
            changes += usize::from(op.method != "get");
        }
        assert_eq!(changes, 18);
    }

    /// `GET /api/pools` has conductor's `unpooled` beside runkon's `pools` (#4189).
    #[test]
    fn the_pool_list_has_the_unpooled_steps() {
        let doc = serde_json::to_value(ApiDoc::openapi()).unwrap();
        let schemas = &doc["components"]["schemas"];
        let list = &schemas["PoolList"];
        assert_eq!(
            list["properties"]["unpooled"]["items"]["$ref"],
            "#/components/schemas/UnpooledStep"
        );
        assert_eq!(list["required"], json!(["pools", "unpooled"]));
        let step = &schemas["UnpooledStep"]["properties"];
        for field in ["repo", "ticket", "workflow", "run_id", "step", "since"] {
            assert!(step.get(field).is_some(), "{field}");
        }
    }

    #[test]
    fn pool_routes_are_marked_as_they_are_served() {
        let doc = serde_json::to_value(ApiDoc::openapi()).unwrap();
        let pools = operations(&doc).filter(|op| is_pool_path(op.path));
        let mut changes = 0;
        for op in pools {
            let name = format!("{} {}", op.method, op.path);
            assert_eq!(op.value["tags"], json!(["pools"]), "{name}");
            assert!(op.value["responses"].get("401").is_none(), "{name}");
            assert_eq!(
                op.value[LOCALHOST_ONLY] == true,
                op.method != "get",
                "{name}"
            );
            changes += usize::from(op.method != "get");
        }
        assert_eq!(changes, 2);
        // The event stream is conductor's.
        let events = &doc["paths"]["/api/events"]["get"];
        assert_eq!(events["tags"], json!(["events"]));
    }

    #[test]
    fn route_scan_reads_chained_methods_and_refuses_the_rest() {
        let router = |calls: &str| format!("fn r() -> Router {{\n    Router::new(){calls}\n}}\n");
        let routes = routes_in(&router(
            "\n        // a comment\n        .route(\"/a\", get(x::a).post(x::b))\
             \n        .route(\n            \"/b/{id}\",\n            put(x::c),\n        )",
        ))
        .unwrap();
        let expected = [("get", "/a"), ("post", "/a"), ("put", "/b/{id}")]
            .map(|(method, path)| (method.to_string(), path.to_string()));
        assert_eq!(routes, BTreeSet::from(expected));
        for calls in [
            ".nest(\"/x\", other())",
            ".merge(other())",
            ".route(\"/a\", any(x::a))",
            ".route(\"/a\", get(x::a).layer(y))",
            ".route(PATH, get(x::a))",
        ] {
            assert!(routes_in(&router(calls)).is_err(), "{calls}");
        }
    }

    fn collect_refs(value: &Value, out: &mut Vec<String>) {
        match value {
            Value::Object(map) => {
                if let Some(Value::String(r)) = map.get("$ref") {
                    out.push(r.clone());
                }
                map.values().for_each(|v| collect_refs(v, out));
            }
            Value::Array(items) => items.iter().for_each(|v| collect_refs(v, out)),
            _ => {}
        }
    }

    #[test]
    fn every_schema_reference_resolves() {
        let doc = serde_json::to_value(ApiDoc::openapi()).unwrap();
        let mut refs = Vec::new();
        collect_refs(&doc, &mut refs);
        assert!(!refs.is_empty());
        for r in refs {
            let pointer = r.strip_prefix('#').expect("a local reference");
            assert!(doc.pointer(pointer).is_some(), "{r} does not resolve");
        }
    }

    #[test]
    fn run_list_documents_its_filters_and_header() {
        let doc = serde_json::to_value(ApiDoc::openapi()).unwrap();
        let get = &doc["paths"]["/api/workflows/runs"]["get"];
        for name in ["top_level_only", "ticket", "min_percentile"] {
            let param = get["parameters"]
                .as_array()
                .unwrap()
                .iter()
                .find(|p| p["name"] == name)
                .unwrap_or_else(|| panic!("{name} is not documented"));
            assert_eq!(param["in"], "query", "{name}");
            assert_ne!(param["required"], true, "{name} must be optional");
            assert!(param["description"].is_string(), "{name}");
        }
        let header = &get["responses"]["200"]["headers"]["X-Conductor-Filters"];
        assert!(header["description"].is_string(), "{get}");
    }

    #[test]
    fn queue_route_documents_its_fields() {
        let doc = serde_json::to_value(ApiDoc::openapi()).unwrap();
        let body = &doc["paths"]["/api/queue"]["get"]["responses"]["200"]["content"]
            ["application/json"]["schema"];
        assert_eq!(body["$ref"], "#/components/schemas/QueueView");
        let schemas = &doc["components"]["schemas"];
        let expected: [(&str, &[&str]); 23] = [
            (
                "QueueView",
                &[
                    "runner",
                    "busy",
                    "pause",
                    "items",
                    "runner_status",
                    "in_flight",
                    "watch_mode",
                ],
            ),
            (
                "ItemView",
                &["id", "label", "link", "phase", "wait", "detail"],
            ),
            (
                "LivePoolSize",
                &["pool", "capacity", "default_capacity", "until"],
            ),
            ("PoolProcess", &["pool", "label", "has_place", "since"]),
            (
                "RunnerStatus",
                &[
                    "running",
                    "admission_hold_until",
                    "admission_message",
                    "pause",
                    "pools_set_live",
                    "pool_processes",
                    "disk_hold",
                ],
            ),
            (
                "DiskHold",
                &["path", "free_gb", "free_bytes", "min_free_gb", "since"],
            ),
            (
                "QueuePause",
                &[
                    "reason",
                    "since",
                    "until",
                    "until_conductor",
                    "let_merges_finish",
                ],
            ),
            (
                "QueueRelease",
                &[
                    "repo",
                    "version",
                    "state",
                    "shipped",
                    "ready",
                    "open_issues",
                    "not_queued",
                    "waiting",
                    "queued",
                ],
            ),
            ("QueuedRelease", &["id", "added_at", "state"]),
            ("QueuedReleaseStateFailed", &["kind", "run_id", "reason"]),
            (
                "AddRequest",
                &[
                    "repo",
                    "ticket",
                    "base",
                    "workflow",
                    "milestone",
                    "force",
                    "force_base",
                    "check",
                ],
            ),
            (
                "QueueStatusItem",
                &[
                    "state",
                    "stage",
                    "display",
                    "active_run_id",
                    "run_ids",
                    "needs_person",
                    "person_request",
                    "wait",
                    "position",
                    "parked_reason",
                    "workflow_run_id",
                    "waiting_on",
                    "blocker_warnings",
                    "retry",
                    "waiting_after",
                    "being_fixed",
                    "check",
                    "run_status",
                    "running_step",
                    "delayed_step",
                ],
            ),
            (
                "QueueStatusRunningStep",
                &[
                    "run_id",
                    "workflow",
                    "step_id",
                    "step_name",
                    "role",
                    "started_at",
                    "progress",
                    "last_output_at",
                ],
            ),
            (
                "QueueStatusDelay",
                &[
                    "level",
                    "run_id",
                    "step_id",
                    "step_name",
                    "elapsed_secs",
                    "limit_secs",
                    "limit_source",
                    "last_change_secs",
                    "description",
                ],
            ),
            (
                "ItemCheck",
                &[
                    "state",
                    "note",
                    "run_id",
                    "verdict",
                    "questions",
                    "checked_at",
                    "settling_until",
                ],
            ),
            (
                "QueueStatusAfter",
                &[
                    "item_id",
                    "repo",
                    "ticket",
                    "state",
                    "action",
                    "from_step",
                    "hold",
                ],
            ),
            ("QueueDisplay", &["label", "detail", "tone", "icon"]),
            ("BeingFixed", &["note", "since", "until"]),
            ("QueueStatusBlocker", &["repo", "ticket", "reason"]),
            ("RetryPlan", &["options"]),
            (
                "RetryOption",
                &["action", "from_step", "description", "option"],
            ),
            (
                "QueueRetryResponse",
                &[
                    "status",
                    "item_id",
                    "action",
                    "issue_closed",
                    "unparked",
                    "runner_running",
                    "message",
                ],
            ),
            (
                "QueueRecheckResponse",
                &["status", "item_id", "runner_running", "message"],
            ),
        ];
        for (schema, fields) in expected {
            let properties = &schemas[schema]["properties"];
            for field in fields {
                assert!(properties.get(field).is_some(), "{schema}.{field}");
            }
        }
    }

    /// The queue's routes have runkon's schemas, beside conductor's of the same name.
    #[test]
    fn the_queue_routes_keep_runkons_schemas_apart() {
        let doc = serde_json::to_value(ApiDoc::openapi()).unwrap();
        for (path, parameter, served) in [
            (queue_routes::LIST, "items", &["get", "post"][..]),
            (queue_routes::ITEM, "item_id", &["get"]),
        ] {
            let methods: Vec<&String> = doc["paths"][path].as_object().unwrap().keys().collect();
            assert_eq!(methods, served, "{path}");
            let get = &doc["paths"][path]["get"];
            assert_eq!(get["tags"], json!(["queue"]), "{path}");
            assert!(get["responses"].get("401").is_none(), "{path}");
            assert_eq!(get["parameters"][0]["name"], parameter, "{path}");
        }

        let schemas = &doc["components"]["schemas"];
        let item = &schemas["ItemView"]["properties"];
        let refs = |value: &Value| {
            let mut out = Vec::new();
            collect_refs(value, &mut out);
            out
        };
        // runkon's wait on the item, and conductor's in its detail.
        assert_eq!(refs(&item["wait"]), ["#/components/schemas/RunkonWait"]);
        assert!(schemas["RunkonWait"].to_string().contains("runner_stopped"));
        assert_eq!(
            refs(&item["detail"]),
            ["#/components/schemas/QueueStatusItem"]
        );
        let detail = &schemas["QueueStatusItem"]["properties"];
        assert_eq!(refs(&detail["wait"]), ["#/components/schemas/Wait"]);
        assert_eq!(
            refs(&schemas["QueueView"]["properties"]["runner_status"]),
            ["#/components/schemas/RunnerStatus"]
        );

        // The option a retry takes is runkon's, also where conductor's own option names it.
        assert_eq!(
            refs(&schemas["RetryItem"]),
            ["#/components/schemas/RunkonRetryOption"]
        );
        assert_eq!(
            refs(&schemas["RetryOption"]["properties"]["option"]),
            ["#/components/schemas/RunkonRetryOption"]
        );
        let options = schemas["RunkonRetryOption"].to_string();
        assert!(options.contains("resume_from"), "{options}");

        // A ticket to add is conductor's.
        let body = &doc["paths"][queue_routes::LIST]["post"]["requestBody"];
        assert_eq!(refs(body), ["#/components/schemas/AddItems"]);
        assert_eq!(
            refs(&schemas["AddItems"]["properties"]["items"]),
            ["#/components/schemas/AddRequest"]
        );

        // Those of the routes that aren't served are left out.
        for name in ["NoAdd", "Changes"] {
            assert!(schemas.get(name).is_none(), "{name}");
        }
    }

    /// Only the retry's answer has a `message` (#4362).
    #[test]
    fn the_retry_route_documents_its_message() {
        let doc = serde_json::to_value(ApiDoc::openapi()).unwrap();
        let answer = |change: &str| {
            let post = &doc["paths"][format!("/api/queue/{{item_id}}/{change}")]["post"];
            post["responses"]["200"]["content"]["application/json"]["schema"]["$ref"].clone()
        };
        assert_eq!(answer("retry"), "#/components/schemas/ItemRetried");
        assert_eq!(answer("after"), "#/components/schemas/ItemChanged");

        let schemas = &doc["components"]["schemas"];
        let retried = &schemas["ItemRetried"];
        assert_eq!(retried["properties"]["message"]["type"], "string");
        for field in ["item", "runner_live", "message"] {
            assert!(retried["properties"].get(field).is_some(), "{field}");
            let required = retried["required"].as_array().unwrap();
            assert!(required.contains(&json!(field)), "{field}: {retried}");
        }
        let changed = &schemas["ItemChanged"]["properties"];
        assert!(changed.get("message").is_none(), "{changed}");
    }

    #[test]
    fn queue_report_route_documents_its_fields() {
        let doc = serde_json::to_value(ApiDoc::openapi()).unwrap();
        for path in ["/api/queue/milestone-report", "/api/queue/report"] {
            let get = &doc["paths"][path]["get"];
            let body = &get["responses"]["200"]["content"]["application/json"]["schema"];
            assert_eq!(body["$ref"], "#/components/schemas/QueueReport", "{path}");
            for param in ["milestone", "repo"] {
                let documented = get["parameters"].as_array().unwrap().iter();
                let mut required =
                    documented.filter(|p| p["name"] == param && p["required"] == true);
                assert!(required.next().is_some(), "{path} {param}: {get}");
            }
        }
        let schemas = &doc["components"]["schemas"];
        let expected: [(&str, &[&str]); 5] = [
            (
                "QueueReport",
                &[
                    "milestone",
                    "repo",
                    "wall_ms",
                    "running_ms",
                    "waits_ms",
                    "pool_waits_recorded",
                    "pool_waits",
                    "active_ms",
                    "idle",
                    "tickets",
                    "chain",
                ],
            ),
            (
                "ReportWaits",
                &["gate", "pool", "external", "usage", "stopped"],
            ),
            ("IdleStretch", &["from", "to", "label", "item"]),
            (
                "TicketTimes",
                &[
                    "ticket",
                    "queued_at",
                    "started_at",
                    "merged_at",
                    "working_ms",
                    "pool_waits",
                ],
            ),
            ("PoolWaitTimes", &["pool", "waited_ms", "longest_ms"]),
        ];
        for (schema, fields) in expected {
            let properties = &schemas[schema]["properties"];
            for field in fields {
                assert!(properties.get(field).is_some(), "{schema}.{field}");
            }
        }
        assert_eq!(
            schemas["PoolWaitsRecorded"]["enum"],
            serde_json::json!(["all", "some", "none"])
        );
    }

    #[test]
    fn queue_trends_route_documents_its_fields() {
        let doc = serde_json::to_value(ApiDoc::openapi()).unwrap();
        let get = &doc["paths"]["/api/queue/trends"]["get"];
        let body = &get["responses"]["200"]["content"]["application/json"]["schema"];
        assert_eq!(body["$ref"], "#/components/schemas/QueueTrends");
        let params = get["parameters"].as_array().unwrap();
        for param in ["repo", "limit"] {
            let documented = params.iter().find(|p| p["name"] == param);
            let documented = documented.unwrap_or_else(|| panic!("{param}: {get}"));
            assert_ne!(documented["required"], true, "{param} is optional");
        }
        for status in ["400", "404"] {
            assert!(get["responses"].get(status).is_some(), "{status}: {get}");
        }
        let schemas = &doc["components"]["schemas"];
        let expected: [(&str, &[&str]); 8] = [
            ("QueueTrends", &["repos"]),
            ("RepoTrends", &["repo", "milestones", "failures"]),
            (
                "MilestoneTrends",
                &[
                    "milestone",
                    "first_queued_at",
                    "last_merged_at",
                    "wall_ms",
                    "pool_waits_recorded",
                    "chain",
                    "merged_tickets",
                    "totals",
                    "tickets",
                ],
            ),
            (
                "MilestoneTotals",
                &["cost_usd", "parts_ms", "steps_ms", "pool_waits"],
            ),
            (
                "TicketTrends",
                &[
                    "ticket",
                    "title",
                    "url",
                    "cost_usd",
                    "run_ids",
                    "parts_ms",
                    "pool_waits",
                ],
            ),
            (
                "TimeParts",
                &["agent", "tests", "ci", "pool", "person", "other"],
            ),
            (
                "StepFailures",
                &["step", "count", "last_at", "last_error", "occurrences"],
            ),
            ("FailureOccurrence", &["run_id", "ticket", "at"]),
        ];
        for (schema, fields) in expected {
            let properties = &schemas[schema]["properties"];
            for field in fields {
                assert!(properties.get(field).is_some(), "{schema}.{field}");
            }
        }
    }

    #[test]
    fn ticket_flow_route_documents_its_fields() {
        let doc = serde_json::to_value(ApiDoc::openapi()).unwrap();
        let get = &doc["paths"]["/api/tickets/flow"]["get"];
        let body = &get["responses"]["200"]["content"]["application/json"]["schema"];
        assert_eq!(body["$ref"], "#/components/schemas/TicketFlow");
        let params = get["parameters"].as_array().unwrap();
        for param in ["repo", "weeks"] {
            let documented = params.iter().find(|p| p["name"] == param);
            let documented = documented.unwrap_or_else(|| panic!("{param}: {get}"));
            assert_ne!(documented["required"], true, "{param} is optional");
        }
        for status in ["400", "404"] {
            assert!(get["responses"].get(status).is_some(), "{status}: {get}");
        }
        let schemas = &doc["components"]["schemas"];
        let expected: [(&str, &[&str]); 5] = [
            ("TicketFlow", &["repos"]),
            ("RepoFlow", &["repo", "synced_at", "open", "pace", "weeks"]),
            ("KindCounts", &["bug", "feature", "upkeep", "none"]),
            (
                "Pace",
                &["days", "filed_per_day", "closed_per_day", "days_left"],
            ),
            (
                "FlowWeek",
                &["starts_at", "ends_at", "filed", "done", "not_planned"],
            ),
        ];
        for (schema, fields) in expected {
            let properties = &schemas[schema]["properties"];
            for field in fields {
                assert!(properties.get(field).is_some(), "{schema}.{field}");
            }
        }
        let kind = &schemas["TicketTrends"]["properties"]["kind"];
        assert!(!kind.is_null(), "{}", schemas["TicketTrends"]);
    }

    #[test]
    fn the_old_report_path_is_deprecated_and_the_new_one_is_not() {
        let doc = serde_json::to_value(ApiDoc::openapi()).unwrap();
        let paths = &doc["paths"];
        assert_eq!(paths["/api/queue/report"]["get"]["deprecated"], true);
        for path in ["/api/queue/milestone-report", "/api/queue/recap"] {
            let deprecated = &paths[path]["get"]["deprecated"];
            assert!(deprecated.is_null() || *deprecated == false, "{path}");
        }
    }

    #[test]
    fn queue_recap_route_documents_its_fields() {
        let doc = serde_json::to_value(ApiDoc::openapi()).unwrap();
        let get = &doc["paths"]["/api/queue/recap"]["get"];
        let body = &get["responses"]["200"]["content"]["application/json"]["schema"];
        assert_eq!(body["$ref"], "#/components/schemas/QueueRecap");
        let params = get["parameters"].as_array().unwrap();
        for param in ["since", "repo"] {
            let documented = params.iter().find(|p| p["name"] == param);
            let documented = documented.unwrap_or_else(|| panic!("{param}: {get}"));
            assert_ne!(documented["required"], true, "{param} is optional");
        }
        let schemas = &doc["components"]["schemas"];
        let expected: [(&str, &[&str]); 6] = [
            (
                "QueueRecap",
                &[
                    "since",
                    "until",
                    "repo",
                    "merged",
                    "waiting",
                    "agent_actions",
                    "not_recorded",
                    "events",
                    "totals",
                ],
            ),
            (
                "RecapMerge",
                &["item_id", "ticket", "pr_number", "merged_at", "cost_usd"],
            ),
            (
                "RecapWaiting",
                &["item_id", "ticket", "kind", "reason", "since"],
            ),
            (
                "RecapAction",
                &["at", "kind", "actor", "ticket", "step_name", "note"],
            ),
            ("RecapEvent", &["at", "kind", "repo", "ticket", "detail"]),
            ("RecapTotals", &["cost_usd", "run_ms", "merged"]),
        ];
        for (schema, fields) in expected {
            let properties = &schemas[schema]["properties"];
            for field in fields {
                assert!(properties.get(field).is_some(), "{schema}.{field}");
            }
        }
        assert_eq!(
            schemas["RecapActor"]["enum"],
            serde_json::json!(["agent", "not_recorded"])
        );
    }

    #[test]
    fn pool_holders_document_their_queue_item() {
        let doc = serde_json::to_value(ApiDoc::openapi()).unwrap();
        let schemas = &doc["components"]["schemas"];
        assert_eq!(
            schemas["HolderView"]["properties"]["item_id"]["type"], "string",
            "{}",
            schemas["HolderView"]
        );
        for schema in ["QueueStage", "DisplayTone", "DisplayIcon"] {
            assert!(schemas.get(schema).is_some(), "{schema} has no schema");
        }
    }

    #[test]
    fn pool_holders_document_their_command() {
        let doc = serde_json::to_value(ApiDoc::openapi()).unwrap();
        let schemas = &doc["components"]["schemas"];
        let command = &schemas["HolderView"]["properties"]["command"];
        let shapes = command["anyOf"].as_array().expect("command is an anyOf");
        assert_eq!(
            shapes[0]["$ref"], "#/components/schemas/PoolCommand",
            "{command}"
        );
        assert_eq!(shapes[1]["type"], "null", "{command}");
        assert!(command["description"].as_str().unwrap().contains("process"));
        for field in ["program", "purpose", "run_id", "step"] {
            assert!(
                schemas["PoolCommand"]["properties"].get(field).is_some(),
                "PoolCommand.{field}"
            );
        }
    }

    #[test]
    fn agent_may_is_documented_on_items_and_gates() {
        let doc = serde_json::to_value(ApiDoc::openapi()).unwrap();
        let schemas = &doc["components"]["schemas"];
        for field in ["allowed", "kinds", "reason"] {
            assert!(
                schemas["AgentMay"]["properties"].get(field).is_some(),
                "AgentMay.{field}"
            );
        }
        for schema in ["QueueStatusItem", "QueueStatusGate"] {
            assert!(
                schemas[schema]["properties"].get("agent_may").is_some(),
                "{schema}.agent_may"
            );
        }
    }

    #[test]
    fn needs_you_route_documents_its_fields() {
        let doc = serde_json::to_value(ApiDoc::openapi()).unwrap();
        let body = &doc["paths"]["/api/needs-you"]["get"]["responses"]["200"]["content"]
            ["application/json"]["schema"];
        assert_eq!(body["$ref"], "#/components/schemas/NeedsYou");
        let schemas = &doc["components"]["schemas"];
        let expected: [(&str, &[&str]); 6] = [
            ("NeedsYou", &["requests"]),
            ("NeedsYouEntry", &["request", "about", "handling"]),
            (
                "AgentHandling",
                &["in_agent_hands", "until", "left_by_agent", "reason"],
            ),
            (
                "RequestAbout",
                &[
                    "repo",
                    "ticket",
                    "title",
                    "url",
                    "workflow",
                    "run_id",
                    "pr_number",
                    "run_error",
                ],
            ),
            ("Claim", &["by", "note", "since", "until"]),
            ("RequestGate", &["run_id", "step_id"]),
        ];
        for (schema, fields) in expected {
            let properties = &schemas[schema]["properties"];
            for field in fields {
                assert!(properties.get(field).is_some(), "{schema}.{field}");
            }
        }
        for schema in [
            "PersonRequest",
            "PersonRequestKind",
            "Subject",
            "ActionKind",
            "Eligible",
            "HandlingReason",
        ] {
            assert!(schemas.get(schema).is_some(), "{schema} has no schema");
        }
        // `kind` is flattened into the request, so its own fields sit in an `allOf` part.
        let request = schemas["PersonRequest"].to_string();
        assert!(
            request.contains("\"who\"") && request.contains("#/components/schemas/Eligible"),
            "PersonRequest has no who: {request}"
        );
    }

    #[test]
    fn idle_route_documents_its_fields() {
        let doc = serde_json::to_value(ApiDoc::openapi()).unwrap();
        let body = &doc["paths"]["/api/idle"]["get"]["responses"]["200"]["content"]
            ["application/json"]["schema"];
        assert_eq!(body["$ref"], "#/components/schemas/IdleStatus");
        let schemas = &doc["components"]["schemas"];
        let properties = &schemas["IdleStatus"]["properties"];
        for field in ["idle", "since", "reason", "title", "body", "url", "details"] {
            assert!(properties.get(field).is_some(), "IdleStatus.{field}");
        }
        assert_eq!(
            schemas["IdleReason"]["enum"],
            serde_json::json!([
                "needs_you",
                "queue_done",
                "usage_limit",
                "runner_stopped",
                "nothing_to_do"
            ])
        );
        let events = doc["paths"]["/api/events"]["get"]["description"].to_string();
        assert!(events.contains("idle_changed"), "{events}");
    }

    #[test]
    fn queue_items_and_runs_document_their_wait() {
        let doc = serde_json::to_value(ApiDoc::openapi()).unwrap();
        let schemas = &doc["components"]["schemas"];
        for schema in ["Wait", "ResourceWait"] {
            assert!(schemas.get(schema).is_some(), "{schema} has no schema");
        }
        for schema in [
            "QueueStatusItem",
            "WorkflowRunDetail",
            "WorkflowRunResponse",
        ] {
            let text = schemas[schema].to_string();
            assert!(text.contains("\"wait\""), "{schema} has no wait: {text}");
        }
    }

    /// The run list's runs have no definition and name the inputs left out; the detail's run
    /// keeps its definition (#4496).
    #[test]
    fn listed_run_schema_leaves_out_the_definition() {
        let doc = serde_json::to_value(ApiDoc::openapi()).unwrap();
        let schemas = &doc["components"]["schemas"];
        let response = schemas["WorkflowRunResponse"].to_string();
        assert!(
            response.contains("#/components/schemas/ListedConductorWorkflowRun"),
            "{response}"
        );
        assert!(
            !response.contains("#/components/schemas/ConductorWorkflowRun\""),
            "{response}"
        );
        let listed = schemas["ListedConductorWorkflowRun"].to_string();
        assert!(
            listed.contains("#/components/schemas/ListedWorkflowRun"),
            "{listed}"
        );
        assert!(
            !listed.contains("#/components/schemas/WorkflowRun\""),
            "{listed}"
        );
        let properties = &schemas["ListedWorkflowRun"]["properties"];
        assert!(properties.get("inputs_left_out").is_some(), "{properties}");
        assert!(properties.get("inputs").is_some(), "{properties}");
        assert!(
            properties.get("definition_snapshot").is_none(),
            "{properties}"
        );
        let full = &schemas["WorkflowRun"]["properties"];
        assert!(full.get("definition_snapshot").is_some(), "{full}");
        assert!(full.get("inputs_left_out").is_none(), "{full}");
    }

    #[test]
    fn agent_run_schema_has_no_plan() {
        let doc = serde_json::to_value(ApiDoc::openapi()).unwrap();
        let schemas = &doc["components"]["schemas"];
        let properties = &schemas["AgentRun"]["properties"];
        assert!(properties.get("id").is_some(), "{properties}");
        assert!(properties.get("plan").is_none(), "{properties}");
        assert!(schemas.get("PlanStep").is_none());
    }
}
