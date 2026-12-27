//! Whether an agent may take an action (#3999): what the watch mode in force allows, made
//! stricter by the `[queue.agent]` of the repo's registered checkout. A person is never limited.

use std::collections::BTreeSet;
use std::fmt;

use chrono::{DateTime, Utc};
use rusqlite::{named_params, Connection, OptionalExtension};
use serde::Serialize;

use super::modes::{current_mode, GateKind, Limits};
use crate::error::{ConductorError, Result};
use crate::pipeline::AgentPolicy;
use crate::queue::actor::{stored_time, Caller};
use crate::queue::QueueItem;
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

    /// Whether only a person may take it, whatever the mode and the policy say.
    fn is_persons(&self) -> bool {
        matches!(
            self,
            AgentAction::StartAnyway
                | AgentAction::SetMode
                | AgentAction::BranchSuitesAccept
        ) || matches!(self, AgentAction::Gate(ask) if ask.is_persons())
    }

    /// The key that refuses it under `limits`, or `None` when they allow it.
    fn refused_by(&self, limits: &Limits) -> Option<String> {
        match self {
            AgentAction::Recheck => (!limits.answer_holds).then(|| "answer_holds".to_string()),
            AgentAction::Retry => (!limits.retry).then(|| "retry".to_string()),
            AgentAction::Fixing { marks } => {
                if *marks >= limits.fix_attempts {
                    Some("fix_attempts".to_string())
                } else if limits.fix_hours == 0 {
                    Some("fix_hours".to_string())
                } else {
                    None
                }
            }
            AgentAction::SignOff | AgentAction::Gate(_) => {
                let kinds = self.gate_kinds().unwrap_or_default();
                let missing: Vec<&str> = kinds
                    .iter()
                    .filter(|k| !limits.answer_gates.contains(k))
                    .map(|k| k.name())
                    .collect();
                (!missing.is_empty() || kinds.is_empty()).then(|| "answer_gates".to_string())
            }
            AgentAction::StartAnyway | AgentAction::SetMode | AgentAction::BranchSuitesAccept => {
                Some("person".to_string())
            }
        }
    }

    /// What the key needs, in words: "`retry`", "`answer_gates` to have plan, pipeline".
    fn needs(&self, key: &str) -> String {
        match self.gate_kinds() {
            Some(kinds) if key == "answer_gates" => {
                let names: Vec<&str> = kinds.iter().map(|k| k.name()).collect();
                format!("`answer_gates` to have {}", names.join(", "))
            }
            _ if key == "fix_attempts" => {
                let marks = match self {
                    AgentAction::Fixing { marks } => *marks,
                    _ => 0,
                };
                format!("a `fix_attempts` left (an agent marked it {marks} times already)")
            }
            _ if key == "fix_hours" => "`fix_hours` of 1 or more".to_string(),
            _ => format!("`{key}`"),
        }
    }
}

/// Who refused an agent's action.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum RefusedBy {
    /// The watch mode in force doesn't allow it.
    Mode,
    /// The repo's `[queue.agent]` doesn't allow it, or the repo has none.
    Policy,
    /// Only a person takes it, in every mode.
    Person,
}

impl RefusedBy {
    pub fn name(self) -> &'static str {
        match self {
            RefusedBy::Mode => "mode",
            RefusedBy::Policy => "policy",
            RefusedBy::Person => "person",
        }
    }
}

/// An agent's action that was refused. Nothing was changed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct AgentRefusal {
    /// The command refused: `queue retry`, `answering a gate`, …
    pub action: String,
    /// The key that refused it (`retry`, `answer_gates`, …), or `person` for an action only a
    /// person takes.
    pub key: String,
    /// The watch mode in force.
    pub mode: String,
    /// Whether the mode, the repo's policy or the rule that only a person takes it refused it.
    pub by: RefusedBy,
    /// The repo's slug, when the action has one.
    pub repo: Option<String>,
    /// The refusal in words, naming all of the above.
    pub message: String,
}

impl fmt::Display for AgentRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

/// A refusal's text: the part every one shares, then `tail`.
fn refusal_text(command: &str, needs: &str, mode: &str, tail: &str) -> String {
    format!("refused for an agent: `{command}` needs {needs}, which watch mode `{mode}` {tail}")
}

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
                "this gate is a person's (a release's gate, a criterion only a person can check, a \
                 gate that only asks for a confirmation, or one whose kind isn't plan, \
                 review_stop, pipeline or removed_tests)"
                    .to_string()
            }
            _ => format!("`{command}` is a person's"),
        };
        return Err(refusal(
            "person".to_string(),
            RefusedBy::Person,
            format!(
                "refused for an agent: {what}, in every watch mode (now `{mode}`); a person has \
                 to do it"
            ),
        ));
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::queue::watch::ModeOverride;

    fn night_policy() -> AgentPolicy {
        AgentPolicy::Table(ModeOverride {
            answer_holds: Some(true),
            answer_gates: Some(GateKind::ALL.to_vec()),
            retry: Some(true),
            fix_attempts: Some(1),
            fix_hours: Some(1),
            cost_cap_usd: Some(20.0),
        })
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
            (AgentAction::Fixing { marks: 0 }, "fix_attempts"),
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
            fix_attempts: over.fix_attempts.or(Some(1)),
            fix_hours: over.fix_hours.or(Some(1)),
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
                    fix_attempts: Some(0),
                    ..Default::default()
                })
            ),
            policy_key("fix_attempts")
        );
        assert_eq!(
            refused(
                AgentAction::Fixing { marks: 0 },
                all(ModeOverride {
                    fix_hours: Some(0),
                    ..Default::default()
                })
            ),
            policy_key("fix_hours")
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
            fix_attempts: Some(5),
            fix_hours: Some(3),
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
            (limits.fix_attempts, limits.fix_hours, limits.cost_cap_usd),
            (1, 1, Some(4.0))
        );
        // An agent's marks count against `fix_attempts`.
        let r = decide(
            &AgentAction::Fixing { marks: 1 },
            "night",
            &Limits::night(),
            None,
            &night_policy(),
        )
        .unwrap_err();
        assert_eq!((r.by, r.key.as_str()), (RefusedBy::Mode, "fix_attempts"));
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
