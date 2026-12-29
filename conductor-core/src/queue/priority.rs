//! Who gets the next free place in a pool (#4227): the queue's waiters rank by how close their
//! ticket is to merging, a merge before a preparation, a review before an implementation.
//!
//! runkon-queue asks the host for each queue waiter's priority
//! ([`QueueHost::pool_priority`](runkon_queue::QueueHost::pool_priority)), as an item lines up,
//! as a run starts or resumes, and again at every poll, where it changes the waiter's priority
//! when the answer changed. Conductor's answer is [`combine`]`(rank, position)`: the rank of the
//! item's stage ([`RankKey`]) decides, then the queue's order. A waiter older than `max_wait`
//! moves up one rank ([`effective_rank`]). Runs started outside the queue
//! ([`OUTSIDE_PRIORITY`](super::outside::OUTSIDE_PRIORITY)) and runs answered at a gate keep a
//! priority below [`HOST_PRIORITY_MIN`](runkon_queue::HOST_PRIORITY_MIN), ahead of every answer:
//! runkon never asks about them.
//!
//! The mechanism (the stage, the combination, the move-up) is here; the policy, which rank each
//! stage has, is a [`PoolRanking`], by default the [`TableRanking`] of `[queue.priority]` and
//! `[repos.<slug>.queue.priority]`.

use std::collections::HashMap;
use std::fmt;

use chrono::{DateTime, Duration, Utc};
use runkon_queue::{PhaseDef, PhaseName, PhaseState};
use rusqlite::{params, Connection};
use serde::{Serialize, Serializer};

use super::runkon::item::{
    ConductorItem, CHECK_PHASE, HANDOFF_PHASE, MERGE_PHASE, PREPARE_PHASE, RUN_PHASE,
};
use super::runkon::mapping::RunkonItem;
use crate::config::{Config, PriorityConfig};
use crate::error::Result;
use crate::pipeline::hook_context::PUSH_AND_PR_STEP;

/// The workflow of a `run` phase that works on a PR that is open already.
pub const ITERATE_WORKFLOW: &str = "iterate-pr";

/// The `[queue.priority]` key of the move-up setting, beside the [`RankKey`] names.
pub const MAX_WAIT_KEY: &str = "max_wait";

/// The highest rank a setting may give.
pub const MAX_RANK: u8 = 9;

/// The default `max_wait`: a waiter older than this moves up one rank.
pub const DEFAULT_MAX_WAIT: &str = "30m";

/// How close an item is to merging, by its phase and its PR. Lower ranks go first by default.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RankKey {
    /// The merge phase: `verify-and-merge`, or `merge-prepared`.
    Merge,
    /// `prepare-merge`.
    Prepare,
    /// A ticket run whose PR is open, and `iterate-pr`.
    Review,
    /// A ticket run before its PR, and ready checks.
    Implement,
}

impl RankKey {
    pub const ALL: [RankKey; 4] = [
        RankKey::Merge,
        RankKey::Prepare,
        RankKey::Review,
        RankKey::Implement,
    ];

    /// The key as `[queue.priority]` and `queue pool list` name it.
    pub fn as_str(self) -> &'static str {
        match self {
            RankKey::Merge => "merge",
            RankKey::Prepare => "prepare",
            RankKey::Review => "review",
            RankKey::Implement => "implement",
        }
    }

    /// The key `name` names in `[queue.priority]`, if it names one.
    pub fn parse(name: &str) -> Option<RankKey> {
        Self::ALL.into_iter().find(|key| key.as_str() == name)
    }

    /// The rank when no setting gives one.
    pub fn default_rank(self) -> u8 {
        match self {
            RankKey::Merge => 0,
            RankKey::Prepare => 1,
            RankKey::Review => 2,
            RankKey::Implement => 3,
        }
    }

    /// The rank `config` sets for this key, if it sets one.
    fn of(self, config: &PriorityConfig) -> Option<u8> {
        match self {
            RankKey::Merge => config.merge,
            RankKey::Prepare => config.prepare,
            RankKey::Review => config.review,
            RankKey::Implement => config.implement,
        }
    }
}

impl fmt::Display for RankKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Why a pool waiter stands where it does, as `queue pool list` shows it: the stage of its item,
/// or one of the two kinds of waiter that go ahead of every stage.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WaiterKey {
    Rank(RankKey),
    /// A run started outside the queue: a person waits for it.
    Outside,
    /// A run whose gate was answered, waiting for the place it gave back at the gate.
    Gate,
    /// The device suites of a base branch (#4491): behind every step in line.
    BranchSuites,
}

impl WaiterKey {
    pub fn as_str(self) -> &'static str {
        match self {
            WaiterKey::Rank(key) => key.as_str(),
            WaiterKey::Outside => "outside",
            WaiterKey::Gate => "gate",
            WaiterKey::BranchSuites => "branch-suites",
        }
    }
}

impl fmt::Display for WaiterKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Serialize for WaiterKey {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

/// A queue waiter to rank: its item, the item's repo, the phase it is in and its stage.
#[derive(Debug, Clone, Copy)]
pub struct Waiting<'a> {
    pub item: &'a ConductorItem,
    /// The slug of the item's repo, when it is known.
    pub repo_slug: Option<&'a str>,
    pub phase: &'a PhaseDef,
    pub key: RankKey,
}

/// The policy: the rank of a waiter, and how long it waits before it moves up one rank.
pub trait PoolRanking: Send + Sync {
    /// The waiter's rank, lower first. Answers above [`MAX_RANK`] count as it.
    fn rank(&self, waiting: &Waiting<'_>) -> u8;
    /// How long the waiter waits before it moves up one rank. `None`: it never does.
    fn max_wait(&self, waiting: &Waiting<'_>) -> Option<Duration>;
}

/// The default policy: the ranks of `[repos.<slug>.queue.priority]`, key by key, else those of
/// `[queue.priority]`, else [`RankKey::default_rank`]; `max_wait` alike, else
/// [`DEFAULT_MAX_WAIT`].
#[derive(Debug, Clone, Default)]
pub struct TableRanking {
    global: PriorityConfig,
    repos: HashMap<String, PriorityConfig>,
}

impl TableRanking {
    /// The ranking `config` sets. Its tables were checked when it was loaded
    /// ([`PriorityConfig::validate`]); a `max_wait` that still can't be read counts as unset.
    pub fn from_config(config: &Config) -> Self {
        let repos = config
            .repos
            .iter()
            .filter_map(|(slug, settings)| {
                let priority = settings.queue.as_ref()?.priority.clone()?;
                Some((slug.clone(), priority))
            })
            .collect();
        Self {
            global: config.queue.priority.clone(),
            repos,
        }
    }

    fn repo(&self, slug: Option<&str>) -> Option<&PriorityConfig> {
        self.repos.get(slug?)
    }

    /// A setting of the repo `slug`'s table, else of `[queue.priority]`: the one precedence.
    fn setting<'a, T>(
        &'a self,
        slug: Option<&str>,
        pick: impl Fn(&'a PriorityConfig) -> Option<T>,
    ) -> Option<T> {
        self.repo(slug)
            .and_then(&pick)
            .or_else(|| pick(&self.global))
    }

    /// The rank of `key` in the repo `slug`.
    pub fn rank_of(&self, slug: Option<&str>, key: RankKey) -> u8 {
        self.setting(slug, |table| key.of(table))
            .unwrap_or_else(|| key.default_rank())
            .min(MAX_RANK)
    }

    /// The `max_wait` of the repo `slug`. `None` when it is `"0"`.
    pub fn max_wait_of(&self, slug: Option<&str>) -> Option<Duration> {
        let set = self
            .setting(slug, |table| table.max_wait.as_deref())
            .unwrap_or(DEFAULT_MAX_WAIT);
        parse_max_wait(set).ok().flatten()
    }
}

impl PoolRanking for TableRanking {
    fn rank(&self, waiting: &Waiting<'_>) -> u8 {
        self.rank_of(waiting.repo_slug, waiting.key)
    }

    fn max_wait(&self, waiting: &Waiting<'_>) -> Option<Duration> {
        self.max_wait_of(waiting.repo_slug)
    }
}

/// The JSON Schema pattern of what [`parse_max_wait`] accepts. Change the two together.
pub const MAX_WAIT_PATTERN: &str = r"^(0|[0-9]+[smh])$";

/// A `max_wait` setting: `"0"` (no move-up, `None`) or a whole number with `s`, `m` or `h`.
/// `Err` with the setting when it is neither.
pub fn parse_max_wait(value: &str) -> std::result::Result<Option<Duration>, String> {
    if value == "0" {
        return Ok(None);
    }
    let wait = crate::pipeline::queue_config::parse_duration(value)
        .and_then(|wait| Duration::from_std(wait).ok())
        .ok_or_else(|| value.to_string())?;
    Ok((wait > Duration::zero()).then_some(wait))
}

/// Whether `item`'s PR is open by what the item itself says: it has a PR number (a retry after
/// its PR was opened), or its `run` phase is `iterate-pr`. A ticket run that opens its PR shows
/// it only in its steps ([`pr_opened`]).
pub fn has_pr(item: &ConductorItem) -> bool {
    item.pr_number.is_some() || item.workflow == ITERATE_WORKFLOW
}

/// The stage of `item` in `phase`. `pr_open`: its ticket run opened its PR ([`pr_opened`]).
pub fn rank_key(phase: &PhaseName, item: &ConductorItem, pr_open: bool) -> RankKey {
    match phase.as_str() {
        MERGE_PHASE => RankKey::Merge,
        // A hand-off's workflow (#4076) is approved work, as a preparation is.
        PREPARE_PHASE | HANDOFF_PHASE => RankKey::Prepare,
        CHECK_PHASE => RankKey::Implement,
        RUN_PHASE if pr_open || has_pr(item) => RankKey::Review,
        _ => RankKey::Implement,
    }
}

/// The priority of a waiter of `rank` at the queue position `position`: the rank decides, then
/// the position. A position past `u32::MAX` counts as it, so that it never spills into the rank;
/// positions are never negative.
pub fn combine(rank: u8, position: i64) -> i64 {
    (i64::from(rank) << 32) | position.clamp(0, i64::from(u32::MAX))
}

/// `rank`, one rank up (never below 0) when the waiter has waited longer than `max_wait` at
/// `now`. One rank only, however long it waited. Nothing moves up without a `max_wait`, or
/// before the waiter waits (`waiting_since` is `None`).
pub fn effective_rank(
    rank: u8,
    waiting_since: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
    max_wait: Option<Duration>,
) -> u8 {
    match (waiting_since, max_wait) {
        (Some(since), Some(wait)) if wait > Duration::zero() && now - since > wait => {
            rank.saturating_sub(1)
        }
        _ => rank,
    }
}

/// The rank in a waiter's `priority`, for a priority [`combine`] made. `None` for one below
/// [`HOST_PRIORITY_MIN`](runkon_queue::HOST_PRIORITY_MIN) (outside runs, answered gates) or any
/// other negative one.
pub fn decode(priority: i64) -> Option<u8> {
    if priority < 0 {
        return None;
    }
    u8::try_from(priority >> 32).ok()
}

/// The run of `item`'s `run` phase that a waiter of the item can belong to: the phase's current
/// run, or the one a retry resumes. `None` in any other phase.
pub fn ticket_run(item: &RunkonItem) -> Option<&str> {
    match &item.phase {
        PhaseState::InPhase {
            name,
            run_id,
            resume,
            ..
        } if name.as_str() == RUN_PHASE => run_id
            .as_deref()
            .or_else(|| resume.as_ref().map(|r| r.run_id.as_str())),
        _ => None,
    }
}

/// The run whose steps say whether `item`'s PR is open: its ticket run, when the item doesn't
/// show a PR itself ([`has_pr`]). The one rule for which items need that read, shared by the
/// host's per-poll read and [`stage_of`].
pub fn pr_read_run(item: &RunkonItem) -> Option<&str> {
    ticket_run(item).filter(|_| !has_pr(&item.payload))
}

/// `+status`: the unary `+` keeps SQLite off the status index, which would read every completed
/// step in the database (#4339).
const PR_OPENED_SQL: &str = "SELECT EXISTS (SELECT 1 FROM workflow_run_steps \
     WHERE workflow_run_id = ?1 AND step_name = ?2 AND +status = 'completed')";

/// Whether the run `run_id` opened its PR: its `push-and-pr` step completed. A pipeline whose
/// ticket run names that step otherwise ranks the run as `implement` until it ends.
pub fn pr_opened(conn: &Connection, run_id: &str) -> Result<bool> {
    Ok(
        conn.query_row(PR_OPENED_SQL, params![run_id, PUSH_AND_PR_STEP], |r| {
            r.get(0)
        })?,
    )
}

/// [`rank_key`] of `item` in the phase it is in or starts next, reading its ticket run's steps.
/// `None` when it is in no phase.
pub fn stage_of(conn: &Connection, item: &RunkonItem) -> Result<Option<RankKey>> {
    let Some(phase) = item.next_phase() else {
        return Ok(None);
    };
    let pr_open = match pr_read_run(item) {
        Some(run) => pr_opened(conn, run)?,
        None => false,
    };
    Ok(Some(rank_key(phase, &item.payload, pr_open)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::RepoQueueSettings;

    fn item() -> ConductorItem {
        ConductorItem::new("r1", "t1", "main", "ticket-to-pr")
    }

    #[test]
    fn the_stage_comes_from_the_phase_and_the_pr() {
        let phase = |name: &str| PhaseName::from(name);
        let ticket = item();
        assert_eq!(
            rank_key(&phase(MERGE_PHASE), &ticket, false),
            RankKey::Merge
        );
        assert_eq!(
            rank_key(&phase(PREPARE_PHASE), &ticket, false),
            RankKey::Prepare
        );
        assert_eq!(
            rank_key(&phase(CHECK_PHASE), &ticket, true),
            RankKey::Implement
        );
        assert_eq!(
            rank_key(&phase(RUN_PHASE), &ticket, false),
            RankKey::Implement
        );
        assert_eq!(rank_key(&phase(RUN_PHASE), &ticket, true), RankKey::Review);

        let retried = ConductorItem {
            pr_number: Some(7),
            ..item()
        };
        assert_eq!(
            rank_key(&phase(RUN_PHASE), &retried, false),
            RankKey::Review
        );
        let iterates = ConductorItem {
            workflow: ITERATE_WORKFLOW.into(),
            ..item()
        };
        assert_eq!(
            rank_key(&phase(RUN_PHASE), &iterates, false),
            RankKey::Review
        );
    }

    #[test]
    fn the_rank_decides_before_the_position() {
        assert!(combine(0, i64::from(u32::MAX)) < combine(1, 0));
        assert!(combine(2, 3) < combine(2, 4));
        assert_eq!(combine(1, 5), (1 << 32) | 5);
        // A huge position doesn't spill into the rank.
        assert_eq!(combine(0, i64::MAX), i64::from(u32::MAX));
        assert_eq!(combine(0, -4), 0);
        assert!(combine(MAX_RANK, i64::MAX) >= runkon_queue::HOST_PRIORITY_MIN);
    }

    #[test]
    fn a_long_wait_moves_up_one_rank_only() {
        let now = crate::test_helpers::t0();
        let wait = Some(Duration::minutes(30));
        let ago = |minutes: i64| Some(now - Duration::minutes(minutes));
        assert_eq!(effective_rank(3, ago(10), now, wait), 3);
        // Exactly `max_wait` isn't longer than it.
        assert_eq!(effective_rank(3, ago(30), now, wait), 3);
        assert_eq!(effective_rank(3, ago(31), now, wait), 2);
        assert_eq!(effective_rank(3, ago(600), now, wait), 2);
        assert_eq!(effective_rank(0, ago(600), now, wait), 0);
        assert_eq!(effective_rank(3, None, now, wait), 3);
        assert_eq!(effective_rank(3, ago(600), now, None), 3);
        assert_eq!(effective_rank(3, ago(600), now, Some(Duration::zero())), 3);
    }

    #[test]
    fn a_priority_shows_its_rank() {
        assert_eq!(decode(combine(0, 12)), Some(0));
        assert_eq!(decode(combine(3, 12)), Some(3));
        assert_eq!(decode(5), Some(0));
        assert_eq!(decode(crate::queue::outside::OUTSIDE_PRIORITY), None);
        assert_eq!(decode(i64::MIN + 4), None);
        assert_eq!(decode(-1), None);
    }

    #[test]
    fn a_max_wait_is_zero_or_a_whole_number_with_a_unit() {
        assert_eq!(parse_max_wait("0"), Ok(None));
        assert_eq!(parse_max_wait("30m"), Ok(Some(Duration::minutes(30))));
        assert_eq!(parse_max_wait("90s"), Ok(Some(Duration::seconds(90))));
        assert_eq!(parse_max_wait("1h"), Ok(Some(Duration::hours(1))));
        assert_eq!(parse_max_wait("0m"), Ok(None));
        for bad in ["", "30", "1.5h", "30 m", "2d", "-1m"] {
            assert_eq!(parse_max_wait(bad), Err(bad.to_string()));
        }
    }

    /// `MAX_WAIT_PATTERN` (the schema) and `parse_max_wait` (the reader) accept the same strings.
    #[test]
    fn the_max_wait_pattern_matches_what_parse_max_wait_accepts() {
        let pattern = regex_lite::Regex::new(MAX_WAIT_PATTERN).unwrap();
        for s in [
            "0", "0m", "30m", "90s", "1h", "", "30", "1.5h", "30 m", "2d", "-1m",
        ] {
            assert_eq!(
                pattern.is_match(s),
                parse_max_wait(s).is_ok(),
                "{s:?}: pattern and parser differ"
            );
        }
    }

    #[test]
    fn a_repo_table_overrides_only_the_keys_it_sets() {
        let mut config = Config::default();
        config.queue.priority = PriorityConfig {
            review: Some(1),
            max_wait: Some("10m".into()),
            ..PriorityConfig::default()
        };
        let repo = config.repos.entry("alpha".into()).or_default();
        repo.queue = Some(RepoQueueSettings {
            priority: Some(PriorityConfig {
                implement: Some(0),
                max_wait: Some("0".into()),
                ..PriorityConfig::default()
            }),
        });
        let ranking = TableRanking::from_config(&config);
        let rank = |slug: Option<&str>| RankKey::ALL.map(|key| ranking.rank_of(slug, key));
        assert_eq!(rank(Some("alpha")), [0, 1, 1, 0]);
        assert_eq!(rank(Some("beta")), [0, 1, 1, 3]);
        assert_eq!(rank(None), [0, 1, 1, 3]);
        assert_eq!(ranking.max_wait_of(Some("alpha")), None);
        assert_eq!(
            ranking.max_wait_of(Some("beta")),
            Some(Duration::minutes(10))
        );

        let defaults = TableRanking::from_config(&Config::default());
        assert_eq!(
            RankKey::ALL.map(|key| defaults.rank_of(None, key)),
            [0, 1, 2, 3]
        );
        assert_eq!(defaults.max_wait_of(None), Some(Duration::minutes(30)));
    }

    #[test]
    fn a_ticket_run_shows_its_pr_once_push_and_pr_completed() {
        let conn = crate::test_helpers::create_test_conn();
        let started = "2026-01-01T00:00:00Z";
        crate::test_helpers::insert_test_wf_run(&conn, "run1", "ticket-to-pr", "running", None);
        assert!(!pr_opened(&conn, "run1").unwrap());
        crate::test_helpers::insert_test_wf_step(
            &conn,
            "s1",
            "run1",
            PUSH_AND_PR_STEP,
            "actor",
            "running",
            0,
            started,
            None,
            None,
        );
        assert!(!pr_opened(&conn, "run1").unwrap());
        conn.execute(
            "UPDATE workflow_run_steps SET status = 'completed' WHERE id = 's1'",
            [],
        )
        .unwrap();
        assert!(pr_opened(&conn, "run1").unwrap());
        assert!(!pr_opened(&conn, "run2").unwrap());
    }

    #[test]
    fn the_keys_of_a_priority_table_come_from_the_rank_keys() {
        let keys = PriorityConfig::keys();
        assert_eq!(keys.len(), RankKey::ALL.len() + 1);
        assert!(keys.contains(&MAX_WAIT_KEY));
        for key in RankKey::ALL {
            assert!(keys.contains(&key.as_str()));
            assert_eq!(RankKey::parse(key.as_str()), Some(key));
        }
        assert_eq!(RankKey::parse("max_wait"), None);
        assert_eq!(RankKey::parse("nope"), None);
    }

    #[test]
    fn a_repo_max_wait_wins_over_a_global_rank_setting_independently() {
        let mut repos = HashMap::new();
        repos.insert(
            "a".to_string(),
            PriorityConfig {
                max_wait: Some("5m".into()),
                ..Default::default()
            },
        );
        let ranking = TableRanking {
            global: PriorityConfig {
                review: Some(7),
                max_wait: Some("1h".into()),
                ..Default::default()
            },
            repos,
        };
        assert_eq!(ranking.rank_of(Some("a"), RankKey::Review), 7);
        assert_eq!(ranking.max_wait_of(Some("a")), Some(Duration::minutes(5)));
        assert_eq!(ranking.max_wait_of(Some("b")), Some(Duration::hours(1)));
    }

    #[test]
    fn the_pr_step_is_looked_up_by_run() {
        let conn = crate::test_helpers::setup_db();
        crate::test_helpers::assert_steps_looked_up_by_run(&conn, PR_OPENED_SQL);
    }
}
