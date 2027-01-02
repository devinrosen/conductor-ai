//! Whether an agent may take an action (#3999): what the watch mode in force allows, made
//! stricter by the `[queue.agent]` of the repo's registered checkout. A person is never limited.

use std::collections::BTreeSet;

use chrono::{DateTime, Utc};
use rusqlite::{named_params, Connection, OptionalExtension};

use super::modes::{current_mode, GateKind, Limits};
use crate::error::{ConductorError, Result};
use crate::pipeline::AgentPolicy;
use crate::queue::actor::{stored_time, Caller};
use crate::queue::QueueItem;
pub use crate::refusals::{AgentRefusal, RefusedBy};
use crate::waits::gate_kind::GateAsk;

/// An action an agent's call is checked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentAction {
    /// `queue recheck`.
    Recheck,
    /// `queue retry`, with any action or option.
    Retry,
    /// `queue fixing`, setting a mark; `marks` is how many an agent set on the item since it was
    /// queued.
    Fixing { marks: u32 },
    /// `queue approve` of an item that waits for a sign-off: a review withheld because the PR
    /// changes the pipeline.
    SignOff,
    /// `queue approve` of a ticket held as not ready, or held only by blockers that aren't synced
    /// tickets: it starts anyway.
    StartAnyway,
    /// A gate's approval or rejection, with what it asks: the kinds an agent's answer has to
    /// give, or why only a person answers it.
    Gate(GateAsk),
    /// `queue watch-mode <mode>`.
    SetMode,
    /// `queue branch-suites --accept` (#4491): lifting the hold of a base branch whose device
    /// suites failed, without a pass. Only a person decides that.
    BranchSuitesAccept,
    /// `server key create` (#4533): making a key for the API server. Only a person does that.
    ServerKeyCreate,
    /// `server key revoke` (#4533): revoking a key of the API server. Only a person does that.
    ServerKeyRevoke,
    /// `server remote add` (#4809): storing another server's address and key. Only a person does
    /// that.
    ServerRemoteAdd,
    /// `server remote remove` (#4809). Only a person does that.
    ServerRemoteRemove,
    /// `queue approve`, `queue recheck` or `queue retry` of a ticket held before it starts
    /// (#4600): `triage` when it has the label `needs-triage`, else its author isn't trusted.
    /// Only a person reads such a ticket and starts it.
    StartHeldTicket { triage: bool },
}

impl AgentAction {
    /// The command, for the message.
    fn command(&self) -> &'static str {
        match self {
            AgentAction::Recheck => "queue recheck",
            AgentAction::Retry => "queue retry",
            AgentAction::Fixing { .. } => "queue fixing",
            AgentAction::SignOff => "queue approve (a sign-off)",
            AgentAction::StartAnyway => "queue approve (starting a held ticket anyway)",
            AgentAction::Gate(_) => "answering a gate",
            AgentAction::SetMode => "queue watch-mode",
            AgentAction::BranchSuitesAccept => "queue branch-suites --accept",
            AgentAction::ServerKeyCreate => "server key create",
            AgentAction::ServerKeyRevoke => "server key revoke",
            AgentAction::ServerRemoteAdd => "server remote add",
            AgentAction::ServerRemoteRemove => "server remote remove",
            AgentAction::StartHeldTicket { .. } => "queue approve (a ticket held before it starts)",
        }
    }

    /// The kinds of gate it asks for, when it is a gate's answer an agent may give.
    fn gate_kinds(&self) -> Option<BTreeSet<GateKind>> {
        match self {
            AgentAction::SignOff => Some([GateKind::Pipeline].into_iter().collect()),
            AgentAction::Gate(ask) => ask.reasons(),
            _ => None,
        }
    }

    /// A gate's answer that has to give `kinds`.
    pub fn gate(kinds: impl IntoIterator<Item = GateKind>) -> Self {
        AgentAction::Gate(GateAsk::of(kinds))
    }

    /// The kinds of gate it asks for, as `agent_may` shows them: a gate's, those a gate only a
    /// person answers asks for too, `pipeline` for a sign-off, and none for the rest.
    pub fn kinds(&self) -> Vec<GateKind> {
        match self {
            AgentAction::SignOff => vec![GateKind::Pipeline],
            AgentAction::Gate(ask) => ask.kinds.iter().copied().collect(),
            _ => Vec::new(),
        }
    }

    /// Whether the action is one only a person takes, whatever the mode and the policy say.
    /// Exhaustive, so a new action has to say which it is.
    fn is_person_only(&self) -> bool {
        match self {
            AgentAction::StartAnyway
            | AgentAction::SetMode
            | AgentAction::BranchSuitesAccept
            | AgentAction::ServerKeyCreate
            | AgentAction::ServerKeyRevoke
            | AgentAction::ServerRemoteAdd
            | AgentAction::ServerRemoteRemove
            | AgentAction::StartHeldTicket { .. } => true,
            AgentAction::Recheck
            | AgentAction::Retry
            | AgentAction::Fixing { .. }
            | AgentAction::SignOff
            | AgentAction::Gate(_) => false,
        }
    }

    /// Whether only a person may take it, whatever the mode and the policy say.
    fn is_persons(&self) -> bool {
        self.is_person_only() || matches!(self, AgentAction::Gate(ask) if ask.is_persons())
    }

    /// The key that refuses it under `limits`, or `None` when they allow it.
    fn refused_by(&self, limits: &Limits) -> Option<String> {
        match self {
            AgentAction::Recheck => (!limits.answer_holds).then(|| "answer_holds".to_string()),
            AgentAction::Retry => (!limits.retry).then(|| "retry".to_string()),
            AgentAction::Fixing { marks } => match &limits.fixes {
                Some(fixes) if *marks < fixes.attempts() => None,
                _ => Some("fixes".to_string()),
            },
            AgentAction::SignOff | AgentAction::Gate(_) => {
                let kinds = self.gate_kinds().unwrap_or_default();
                let missing: Vec<&str> = kinds
                    .iter()
                    .filter(|k| !limits.answer_gates.contains(k))
                    .map(|k| k.name())
                    .collect();
                (!missing.is_empty() || kinds.is_empty()).then(|| "answer_gates".to_string())
            }
            // The person-only actions (see `is_person_only`). Named, not `_`, so a new action
            // has to get a limit decision here instead of being allowed by default.
            AgentAction::StartAnyway
            | AgentAction::SetMode
            | AgentAction::BranchSuitesAccept
            | AgentAction::ServerKeyCreate
            | AgentAction::ServerKeyRevoke
            | AgentAction::ServerRemoteAdd
            | AgentAction::ServerRemoteRemove
            | AgentAction::StartHeldTicket { .. } => Some("person".to_string()),
        }
    }

    /// What the key needs, in words: "`retry`", "`answer_gates` to have plan, pipeline".
    fn needs(&self, key: &str) -> String {
        match self.gate_kinds() {
            Some(kinds) if key == "answer_gates" => {
                let names: Vec<&str> = kinds.iter().map(|k| k.name()).collect();
                format!("`answer_gates` to have {}", names.join(", "))
            }
            _ if key == "fixes" => match self {
                AgentAction::Fixing { marks } if *marks > 0 => {
                    format!("an attempt left in `fixes` (an agent marked it {marks} times already)")
                }
                _ => "`fixes` to allow a fix".to_string(),
            },
            _ => format!("`{key}`"),
        }
    }
}

/// A refusal's text: the part every one shares, then `tail`.
fn refusal_text(command: &str, needs: &str, mode: &str, tail: &str) -> String {
    format!("refused for an agent: `{command}` needs {needs}, which watch mode `{mode}` {tail}")
}

/// The refusal of an agent's `server remote add` and `server remote remove` (#4809).
const CONNECTS_A_SERVER: &str = "Only a person may connect a server. Run it in your own terminal.";

/// Decide `action` for an agent under the mode `mode` (`limits`) and the repo's `policy`. On
/// success, the limits in force: the stricter of both.
pub fn decide(
    action: &AgentAction,
    mode: &str,
    limits: &Limits,
    repo: Option<&str>,
    policy: &AgentPolicy,
) -> std::result::Result<Limits, Box<AgentRefusal>> {
    let command = action.command();
    let repo_name = repo.unwrap_or("the run's repo");
    let refusal = |key: String, by: RefusedBy, message: String| {
        Box::new(AgentRefusal {
            action: command.to_string(),
            key,
            mode: mode.to_string(),
            by,
            repo: repo.map(str::to_string),
            message,
        })
    };
    if action.is_persons() {
        // One refusal for every person-only action; only its words differ. The interface's own
        // words (#4600) are shown as they are by `agent_may.reason`.
        let message = match action {
            AgentAction::StartHeldTicket { triage } => {
                crate::queue::start_hold::agent_refusal(*triage).to_string()
            }
            AgentAction::ServerRemoteAdd | AgentAction::ServerRemoteRemove => {
                CONNECTS_A_SERVER.to_string()
            }
            _ => {
                let what = match action {
                    AgentAction::Gate(GateAsk {
                        kinds,
                        persons: Some(why),
                    }) => {
                        let also = if kinds.is_empty() {
                            String::new()
                        } else {
                            let names: Vec<&str> = kinds.iter().map(|k| k.name()).collect();
                            format!(" (it also asks for {})", names.join(", "))
                        };
                        format!("this gate is a person's: {}{also}", why.phrase())
                    }
                    AgentAction::Gate(_) => {
                        "this gate is a person's (a release's gate, a criterion only a person can \
                         check, an entry an agent says needs a person, a gate that only asks for a \
                         confirmation, or one whose kind isn't plan, review_stop, pipeline or \
                         removed_tests)"
                            .to_string()
                    }
                    _ => format!("`{command}` is a person's"),
                };
                format!(
                    "refused for an agent: {what}, in every watch mode (now `{mode}`); a person \
                     has to do it"
                )
            }
        };
        return Err(refusal("person".to_string(), RefusedBy::Person, message));
    }
    let policy_limits = match policy {
        AgentPolicy::Table(table) => Ok(table.over_off()),
        AgentPolicy::Missing => Err(format!(
            "{repo_name} has no `[queue.agent]` in the `.conductor/pipeline.toml` of its \
             registered checkout, so agents may do nothing there"
        )),
        AgentPolicy::Unreadable(e) => Err(format!(
            "the `[queue.agent]` of {repo_name} can't be read ({e}), so agents may do nothing there"
        )),
    };
    let policy_key = match &policy_limits {
        Ok(policy) => action.refused_by(policy),
        // Without a policy the repo allows what `off` does: nothing.
        Err(_) => action.refused_by(&Limits::off()),
    };
    let ask = "A person can do it, or set another mode with `conductor queue watch-mode`.";
    if let Some(key) = action.refused_by(limits) {
        let needs = action.needs(&key);
        let too = match (&policy_limits, &policy_key) {
            (Err(why), _) => format!("; besides, {why}"),
            (Ok(_), Some(_)) => format!(", nor does the `[queue.agent]` of {repo_name}"),
            (Ok(_), None) => String::new(),
        };
        return Err(refusal(
            key,
            RefusedBy::Mode,
            refusal_text(
                command,
                &needs,
                mode,
                &format!("doesn't allow (the mode refuses it){too}. {ask}"),
            ),
        ));
    }
    match (policy_limits, policy_key) {
        (Err(why), key) => {
            let key = key.unwrap_or_default();
            let needs = action.needs(&key);
            Err(refusal(
                key,
                RefusedBy::Policy,
                refusal_text(
                    command,
                    &needs,
                    mode,
                    &format!(
                        "allows, but {why} (the repo's policy refuses it). A person can do it."
                    ),
                ),
            ))
        }
        (Ok(_), Some(key)) => {
            let needs = action.needs(&key);
            Err(refusal(
                key,
                RefusedBy::Policy,
                refusal_text(
                    command,
                    &needs,
                    mode,
                    &format!(
                        "allows but the `[queue.agent]` of {repo_name} doesn't (the repo's \
                         policy refuses it). A person can do it, or the policy can allow it in \
                         the repo's `.conductor/pipeline.toml`."
                    ),
                ),
            ))
        }
        (Ok(policy), None) => Ok(limits.stricter(&policy)),
    }
}

/// Check `action` for `caller` on the repo `repo_id` at `now`. `Ok(None)` for a caller who isn't
/// limited (a person); else the limits in force, or [`ConductorError::QueueAgentRefused`].
pub fn authorize(
    conn: &Connection,
    caller: &Caller,
    repo_id: Option<&str>,
    action: &AgentAction,
    now: DateTime<Utc>,
) -> Result<Option<Limits>> {
    let Some(modes) = caller.modes() else {
        return Ok(None);
    };
    let mode = current_mode(conn, modes, now)?;
    let (slug, policy) = match repo_id {
        Some(repo_id) => repo_policy(conn, repo_id)?,
        None => (None, AgentPolicy::Missing),
    };
    decide(action, &mode.mode, &mode.limits, slug.as_deref(), &policy)
        .map(Some)
        .map_err(ConductorError::QueueAgentRefused)
}

/// The slug of the repo `repo_id` and the `[queue.agent]` of its registered checkout. A repo that
/// isn't registered has no policy.
pub(crate) fn repo_policy(
    conn: &Connection,
    repo_id: &str,
) -> Result<(Option<String>, AgentPolicy)> {
    let repo: Option<(String, String)> = conn
        .query_row(
            "SELECT slug, local_path FROM repos WHERE id = :id",
            named_params! { ":id": repo_id },
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    Ok(match repo {
        Some((slug, local_path)) => (
            Some(slug),
            cached_agent_policy(std::path::Path::new(&local_path)),
        ),
        None => (None, AgentPolicy::Missing),
    })
}

/// What a read of a repo's `pipeline.toml` was made from: when it was changed, and its size.
type FileStamp = Option<(std::time::SystemTime, u64)>;

/// [`crate::pipeline::read_agent_policy`], read again only when the file changed (its time or
/// size), so a notifier's poll and every API request don't parse each repo's file each time.
fn cached_agent_policy(repo_root: &std::path::Path) -> AgentPolicy {
    use std::collections::HashMap;
    use std::path::PathBuf;
    use std::sync::{Mutex, OnceLock};

    static CACHE: OnceLock<Mutex<HashMap<PathBuf, (FileStamp, AgentPolicy)>>> = OnceLock::new();
    let stamp: FileStamp = std::fs::metadata(crate::pipeline::pin_path(repo_root))
        .and_then(|meta| meta.modified().map(|at| (at, meta.len())))
        .ok();
    let cache = CACHE.get_or_init(Default::default);
    if let Some((cached, policy)) = cache
        .lock()
        .ok()
        .and_then(|cache| cache.get(repo_root).cloned())
    {
        if cached == stamp {
            return policy;
        }
    }
    let policy = crate::pipeline::read_agent_policy(repo_root);
    if let Ok(mut cache) = cache.lock() {
        cache.insert(repo_root.to_path_buf(), (stamp, policy.clone()));
    }
    policy
}

/// The `queue_actions` detail of a `queue fixing` mark set by a limited caller, so that it counts
/// as an agent's mark when it was recorded as a person's (`CLAUDECODE=1 --actor person`).
pub(crate) const LIMITED_DETAIL: &str = "limited";

/// How many `queue fixing` marks an agent set on `item` since it was queued.
pub(crate) fn agent_fix_marks(conn: &Connection, item: &QueueItem) -> Result<u32> {
    let since = DateTime::parse_from_rfc3339(&item.created_at)
        .map(|at| stored_time(at.with_timezone(&Utc)))
        .unwrap_or_default();
    let count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM queue_actions \
         WHERE at >= :since AND kind = 'fixing' AND item_id = :item \
           AND (actor = 'agent' OR detail = :limited)",
        named_params! {
            ":since": since,
            ":item": item.id,
            ":limited": LIMITED_DETAIL,
        },
        |r| r.get(0),
    )?;
    Ok(u32::try_from(count).unwrap_or(u32::MAX))
}

// ---------------------------------------------------------------------------------------
// An agent's retry of an item stopped at its turn limit (#4089)
// ---------------------------------------------------------------------------------------

/// The `queue_actions` detail word of a limited caller's retry of an item stopped at its turn
/// limit, which counts against the one such retry an agent may make of an item.
pub(crate) const TURN_LIMIT_DETAIL: &str = "turn_limit";

/// A queue item parked as failed because an agent step of its run stopped at its turn limit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TurnLimitPark {
    /// The step, with the child workflows it ran in.
    pub(crate) step: String,
    /// What changed in the worktree between its last two stops; `None` when it isn't known.
    pub(crate) diff: Option<crate::workflow::turn_limit::TreeDiff>,
}

impl TurnLimitPark {
    /// The worktree is known to have changed between the two stops.
    fn changed(&self) -> bool {
        self.diff.as_ref().is_some_and(|d| !d.is_empty())
    }
}

/// `item`'s park, when its run failed because an agent step stopped at its turn limit: parked as
/// failed (or being fixed) by its run, whose deepest failed step has a turn-limit cause.
pub(crate) fn turn_limit_park(
    conn: &Connection,
    item: &QueueItem,
) -> Result<Option<TurnLimitPark>> {
    use crate::queue::parking::{park_kind, ParkKind};
    use crate::queue::ParkedFrom;

    if !matches!(
        park_kind(item),
        Some(ParkKind::Failed | ParkKind::BeingFixed)
    ) || item.parked_from.unwrap_or(ParkedFrom::Run) != ParkedFrom::Run
    {
        return Ok(None);
    }
    let Some(run) = item.workflow_run_id.as_deref() else {
        return Ok(None);
    };
    let Some((step, path)) = crate::workflow::deepest_failed_step(conn, run, 0) else {
        return Ok(None);
    };
    if crate::workflow::turn_limit::turn_limit_cause(&step).is_none() {
        return Ok(None);
    }
    let stop = crate::workflow::turn_limit::stop_for_step(conn, &step.id)?;
    let name = path
        .iter()
        .fold(step.step_name.clone(), |acc, w| format!("{acc} (in {w})"));
    Ok(Some(TurnLimitPark {
        step: name,
        diff: stop.and_then(|s| s.diff),
    }))
}

/// How many times a limited caller retried `item` while it was parked at its turn limit, since it
/// was queued.
pub(crate) fn agent_turn_limit_retries(conn: &Connection, item: &QueueItem) -> Result<u32> {
    let since = DateTime::parse_from_rfc3339(&item.created_at)
        .map(|at| stored_time(at.with_timezone(&Utc)))
        .unwrap_or_default();
    let count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM queue_actions \
         WHERE at >= :since AND kind = 'retry' AND item_id = :item \
           AND (' ' || detail || ' ') LIKE :marked",
        named_params! {
            ":since": since,
            ":item": item.id,
            ":marked": format!("% {TURN_LIMIT_DETAIL} %"),
        },
        |r| r.get(0),
    )?;
    Ok(u32::try_from(count).unwrap_or(u32::MAX))
}

/// The recorded cost of `item`'s runs and the cap in force on its repo under `limits`, when the
/// cost is over the cap. No cap is never over.
fn over_cost_cap(
    conn: &Connection,
    item: &QueueItem,
    limits: &Limits,
) -> Result<Option<(f64, f64)>> {
    let Some(cap) = super::cost_cap::repo_cap(conn, limits, &item.repo_id)? else {
        return Ok(None);
    };
    let costs = crate::queue::cost::run_costs(conn, &item.run_ids())?;
    let cost = crate::workflow::run_stats::round_cost(costs.values().sum());
    Ok((cost > cap).then_some((cost, cap)))
}

/// Why an agent may not retry `item` under the watch mode `mode` (`limits`) of the repo `repo`,
/// when it is parked at its turn limit (#4089). An agent may make one such retry of an item, when
/// the worktree changed between the two stops and the item is under its cost cap; the mode and
/// the policy must allow `retry`, which [`decide`] checks. `Ok(None)` when it may, and for an item
/// that isn't parked at its turn limit.
pub(crate) fn turn_limit_refusal(
    conn: &Connection,
    item: &QueueItem,
    mode: &str,
    limits: &Limits,
    repo: Option<&str>,
) -> Result<Option<AgentRefusal>> {
    let Some(park) = turn_limit_park(conn, item)? else {
        return Ok(None);
    };
    let why = if agent_turn_limit_retries(conn, item)? > 0 {
        Some(
            "an agent retries an item stopped at its turn limit once, and one did already"
                .to_string(),
        )
    } else if !park.changed() {
        Some(match park.diff {
            Some(_) => "nothing changed in the worktree between the two stops".to_string(),
            None => "it isn't known whether the worktree changed between the two stops".to_string(),
        })
    } else {
        over_cost_cap(conn, item, limits)?
            .map(|(cost, cap)| format!("the item's cost ${cost:.2} is over its cap of ${cap:.2}"))
    };
    Ok(why.map(|why| AgentRefusal {
        action: AgentAction::Retry.command().to_string(),
        key: "retry".to_string(),
        mode: mode.to_string(),
        by: RefusedBy::Person,
        repo: repo.map(str::to_string),
        message: format!(
            "refused for an agent: {} stopped at its turn limit at step {}, and {why} (watch mode \
             `{mode}`). A person has to retry it, with `--max-turns` for more turns, or remove it.",
            item.label(),
            park.step
        ),
    }))
}

/// [`turn_limit_refusal`] for an agent's `action` that policy and mode `allowed` already: it
/// applies to a retry only, so `Ok(None)` for any other action, one that is refused, and one of a
/// person. The one guard each place that asks it shares (#4089).
pub(crate) fn turn_limit_retry_refusal(
    conn: &Connection,
    item: &QueueItem,
    action: Option<&AgentAction>,
    allowed: bool,
    mode: &str,
    limits: &Limits,
    repo: Option<&str>,
) -> Result<Option<AgentRefusal>> {
    if !allowed || action != Some(&AgentAction::Retry) {
        return Ok(None);
    }
    turn_limit_refusal(conn, item, mode, limits, repo)
}

/// Check a retry of `item` by `caller` at `now` against the rule for an item parked at its turn
/// limit ([`turn_limit_refusal`]). `Ok(true)` when a limited caller retries such an item, so the
/// retry is recorded as that one retry; `Ok(false)` for a person and for any other item; or
/// [`ConductorError::QueueAgentRefused`].
pub(crate) fn check_turn_limit_retry(
    conn: &Connection,
    caller: &Caller,
    item: &QueueItem,
    now: DateTime<Utc>,
) -> Result<bool> {
    let Some(modes) = caller.modes() else {
        return Ok(false);
    };
    if turn_limit_park(conn, item)?.is_none() {
        return Ok(false);
    }
    let mode = current_mode(conn, modes, now)?;
    let (slug, _) = repo_policy(conn, &item.repo_id)?;
    let refused = turn_limit_retry_refusal(
        conn,
        item,
        Some(&AgentAction::Retry),
        true,
        &mode.mode,
        &mode.limits,
        slug.as_deref(),
    )?;
    match refused {
        Some(refusal) => Err(ConductorError::QueueAgentRefused(Box::new(refusal))),
        None => Ok(true),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::queue::watch::ModeOverride;

    fn night_policy() -> AgentPolicy {
        AgentPolicy::Table(ModeOverride {
            answer_holds: Some(true),
            answer_gates: Some(GateKind::ALL.to_vec()),
            retry: Some(true),
            fixes: Some(Some(fixes(1, 1))),
            cost_cap_usd: Some(20.0),
        })
    }

    fn fixes(attempts: u32, hours: u64) -> crate::queue::watch::Fixes {
        crate::queue::watch::Fixes::new(attempts, std::time::Duration::from_secs(hours * 3600))
            .unwrap()
    }

    fn gate(kinds: &[GateKind]) -> AgentAction {
        AgentAction::gate(kinds.iter().copied())
    }

    fn every_agent_action() -> Vec<AgentAction> {
        vec![
            AgentAction::Recheck,
            AgentAction::Retry,
            AgentAction::Fixing { marks: 0 },
            AgentAction::SignOff,
            gate(&[GateKind::Plan]),
        ]
    }

    #[test]
    fn accepting_failed_branch_suites_is_a_persons_in_every_mode() {
        for (mode, limits) in [("off", Limits::off()), ("night", Limits::night())] {
            let r = decide(
                &AgentAction::BranchSuitesAccept,
                mode,
                &limits,
                Some("r"),
                &night_policy(),
            )
            .unwrap_err();
            assert_eq!(
                (r.by, r.key.as_str()),
                (RefusedBy::Person, "person"),
                "{mode}"
            );
            assert!(
                r.message
                    .contains("`queue branch-suites --accept` is a person's"),
                "{}",
                r.message
            );
        }
    }

    #[test]
    fn night_with_nights_policy_allows_every_agent_action() {
        for action in every_agent_action() {
            let limits = decide(
                &action,
                "night",
                &Limits::night(),
                Some("r"),
                &night_policy(),
            )
            .unwrap_or_else(|r| panic!("{action:?}: {}", r.message));
            assert_eq!(limits, Limits::night());
        }
    }

    #[test]
    fn without_a_policy_every_agent_action_is_refused_by_the_policy() {
        for policy in [AgentPolicy::Missing, AgentPolicy::Unreadable("bad".into())] {
            for action in every_agent_action() {
                let r = decide(&action, "night", &Limits::night(), Some("r"), &policy).unwrap_err();
                assert_eq!(r.by, RefusedBy::Policy, "{action:?}");
                assert!(r.message.contains("`[queue.agent]`"), "{}", r.message);
                assert!(r.message.contains(&format!("`{}`", r.key)) || r.key == "answer_gates");
                assert!(r.message.contains("night"), "{}", r.message);
            }
        }
    }

    #[test]
    fn the_mode_refuses_first_and_names_its_key() {
        let cases = [
            (AgentAction::Recheck, "answer_holds"),
            (AgentAction::Retry, "retry"),
            (AgentAction::Fixing { marks: 0 }, "fixes"),
            (AgentAction::SignOff, "answer_gates"),
            (gate(&[GateKind::Plan]), "answer_gates"),
        ];
        for (action, key) in cases {
            let r = decide(&action, "off", &Limits::off(), Some("r"), &night_policy()).unwrap_err();
            assert_eq!((r.by, r.key.as_str()), (RefusedBy::Mode, key), "{action:?}");
            assert!(r.message.contains("watch mode `off`"), "{}", r.message);
            assert!(r.message.contains(key), "{}", r.message);
        }
    }

    #[test]
    fn the_stricter_of_mode_and_policy_applies_for_each_key() {
        let policy = |over: ModeOverride| AgentPolicy::Table(over);
        let refused = |action: AgentAction, over: ModeOverride| {
            let r =
                decide(&action, "night", &Limits::night(), Some("r"), &policy(over)).unwrap_err();
            (r.by, r.key)
        };
        // A policy as wide as `night`, except for the keys the case sets.
        let all = |over: ModeOverride| ModeOverride {
            answer_holds: over.answer_holds.or(Some(true)),
            answer_gates: over.answer_gates.or(Some(GateKind::ALL.to_vec())),
            retry: over.retry.or(Some(true)),
            fixes: over.fixes.or(Some(Some(fixes(1, 1)))),
            cost_cap_usd: over.cost_cap_usd,
        };
        let policy_key = |key: &str| (RefusedBy::Policy, key.to_string());
        assert_eq!(
            refused(
                AgentAction::Recheck,
                all(ModeOverride {
                    answer_holds: Some(false),
                    ..Default::default()
                })
            ),
            policy_key("answer_holds")
        );
        assert_eq!(
            refused(
                AgentAction::Retry,
                all(ModeOverride {
                    retry: Some(false),
                    ..Default::default()
                })
            ),
            policy_key("retry")
        );
        assert_eq!(
            refused(
                AgentAction::Fixing { marks: 0 },
                all(ModeOverride {
                    fixes: Some(None),
                    ..Default::default()
                })
            ),
            policy_key("fixes")
        );
        let only_plan = all(ModeOverride {
            answer_gates: Some(vec![GateKind::Plan]),
            ..Default::default()
        });
        assert_eq!(
            refused(AgentAction::SignOff, only_plan.clone()),
            policy_key("answer_gates")
        );
        // A gate that asks for several reasons needs all of them.
        assert_eq!(
            refused(
                gate(&[GateKind::Plan, GateKind::RemovedTests]),
                only_plan.clone()
            ),
            policy_key("answer_gates")
        );
        assert!(decide(
            &gate(&[GateKind::Plan]),
            "night",
            &Limits::night(),
            None,
            &policy(only_plan)
        )
        .is_ok());
        // The lower numbers and the lower cap are the ones in force.
        let lower = all(ModeOverride {
            fixes: Some(Some(fixes(5, 3))),
            cost_cap_usd: Some(4.0),
            ..Default::default()
        });
        let limits = decide(
            &AgentAction::Retry,
            "night",
            &Limits::night(),
            None,
            &policy(lower),
        )
        .unwrap();
        assert_eq!(
            (limits.fixes, limits.cost_cap_usd),
            (Some(fixes(1, 1)), Some(4.0))
        );
        // An agent's marks count against the attempts of `fixes`.
        let r = decide(
            &AgentAction::Fixing { marks: 1 },
            "night",
            &Limits::night(),
            None,
            &night_policy(),
        )
        .unwrap_err();
        assert_eq!((r.by, r.key.as_str()), (RefusedBy::Mode, "fixes"));
        assert!(
            r.message
                .contains("an attempt left in `fixes` (an agent marked it 1 times already)"),
            "{}",
            r.message
        );
    }

    #[test]
    fn a_persons_action_is_refused_in_every_mode() {
        for action in [
            AgentAction::StartAnyway,
            AgentAction::SetMode,
            AgentAction::Gate(GateAsk::default()),
        ] {
            let r = decide(
                &action,
                "night",
                &Limits::night(),
                Some("r"),
                &night_policy(),
            )
            .unwrap_err();
            assert_eq!(
                (r.by, r.key.as_str()),
                (RefusedBy::Person, "person"),
                "{action:?}"
            );
            assert!(r.message.contains("a person"), "{}", r.message);
            assert!(r.message.contains("night"), "{}", r.message);
        }
    }

    #[test]
    fn a_gate_with_a_criterion_for_a_person_says_so_and_what_else_it_asks() {
        use crate::waits::gate_kind::PersonGate;
        let action = AgentAction::Gate(GateAsk {
            kinds: [GateKind::Pipeline].into_iter().collect(),
            persons: Some(PersonGate::Criteria(1)),
        });
        assert_eq!(action.kinds(), vec![GateKind::Pipeline]);
        let r = decide(
            &action,
            "night",
            &Limits::night(),
            Some("r"),
            &night_policy(),
        )
        .unwrap_err();
        assert_eq!((r.by, r.key.as_str()), (RefusedBy::Person, "person"));
        assert!(
            r.message.contains(
                "this gate is a person's: it has 1 criterion only a person can check (it also \
                 asks for pipeline)"
            ),
            "{}",
            r.message
        );
        assert!(r.message.contains("`night`"), "{}", r.message);
    }

    #[test]
    fn a_gate_with_an_entry_an_agent_says_needs_a_person_is_refused_and_says_so() {
        use crate::waits::gate_kind::PersonGate;
        let action = AgentAction::Gate(GateAsk {
            kinds: [GateKind::Pipeline].into_iter().collect(),
            persons: Some(PersonGate::NeedsPerson(1)),
        });
        let r = decide(
            &action,
            "night",
            &Limits::night(),
            Some("r"),
            &night_policy(),
        )
        .unwrap_err();
        assert_eq!((r.by, r.key.as_str()), (RefusedBy::Person, "person"));
        assert!(
            r.message.contains(
                "this gate is a person's: it has 1 entry an agent says needs a person (it also \
                 asks for pipeline)"
            ),
            "{}",
            r.message
        );
        let general = decide(
            &AgentAction::Gate(GateAsk::default()),
            "night",
            &Limits::night(),
            Some("r"),
            &night_policy(),
        )
        .unwrap_err();
        assert!(
            general
                .message
                .contains("an entry an agent says needs a person"),
            "{}",
            general.message
        );
    }

    #[test]
    fn a_repos_policy_is_read_again_only_when_its_file_changed() {
        let dir = tempfile::tempdir().unwrap();
        let file = crate::pipeline::pin_path(dir.path());
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        assert_eq!(cached_agent_policy(dir.path()), AgentPolicy::Missing);
        std::fs::write(&file, "[queue.agent]\nretry = true\n").unwrap();
        let allowing = cached_agent_policy(dir.path());
        assert!(matches!(allowing, AgentPolicy::Table(_)), "{allowing:?}");
        // The same file: the same policy.
        assert_eq!(cached_agent_policy(dir.path()), allowing);
        // A changed file (here, a longer one) is read again.
        std::fs::write(&file, "[queue.agent]\nretry = false\nanswer_holds = true\n").unwrap();
        let changed = cached_agent_policy(dir.path());
        assert_ne!(changed, allowing);
        assert_eq!(changed, crate::pipeline::read_agent_policy(dir.path()));
    }
}
