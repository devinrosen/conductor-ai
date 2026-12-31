//! The queue's settings types in `config.toml`, with their checks (#4708): the ranks of
//! `[queue.priority]`, the names of the pools, and `[[queue.pool_assignments]]`. What the queue
//! does with them is in [`crate::queue::priority`], [`crate::queue::runkon::item`] and
//! [`crate::queue::assignments`], which re-export them.

use std::fmt;
use std::str::FromStr;

use chrono::Duration;
use runkon_pool::PoolKey;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::config::{PriorityConfig, QueueConfig};
use crate::text_util::parse_duration;

/// The `[queue.priority]` key of the move-up setting, beside the [`RankKey`] names.
pub const MAX_WAIT_KEY: &str = "max_wait";

/// The highest rank a setting may give.
pub const MAX_RANK: u8 = 9;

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
    pub(crate) fn of(self, config: &PriorityConfig) -> Option<u8> {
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

/// The JSON Schema pattern of what [`parse_max_wait`] accepts. Change the two together.
pub const MAX_WAIT_PATTERN: &str = r"^(0|[0-9]+[smh])$";

/// A `max_wait` setting: `"0"` (no move-up, `None`) or a whole number with `s`, `m` or `h`.
/// `Err` with the setting when it is neither.
pub fn parse_max_wait(value: &str) -> std::result::Result<Option<Duration>, String> {
    if value == "0" {
        return Ok(None);
    }
    let wait = parse_duration(value)
        .and_then(|wait| Duration::from_std(wait).ok())
        .ok_or_else(|| value.to_string())?;
    Ok((wait > Duration::zero()).then_some(wait))
}

/// The pool of the ready checks.
pub const CHECK_POOL: &str = "check";
/// The pool of the ticket runs' agent steps. Its size is `[queue] max_concurrent`.
pub const AGENT_POOL: &str = "agent";
/// The pools of the merges, one per repo and base branch
/// ([`merge_pool`](crate::queue::runkon::item::merge_pool)).
pub(crate) const MERGE_POOL: &str = "merge";
/// The pool of the CPU-heavy script steps: builds and test suites (#4189). Its size is
/// `[queue.pools] compute`, else
/// [`DEFAULT_COMPUTE_PLACES`](crate::queue::runkon::item::DEFAULT_COMPUTE_PLACES). Unlike the
/// queue's own pools it isn't reserved: `[queue.pools]` sizes it and `[step_pools]` may name it.
pub const COMPUTE_POOL: &str = "compute";
/// The pool of the script steps that wait on something outside, such as GitHub's CI (#4274). It
/// has no limit, so nobody waits for a place: it shows who waits on what. It is reserved, as
/// nothing sizes it, but `[step_pools]` may name it.
pub const EXTERNAL_POOL: &str = "external";
/// What a person types, and the config says, for no pool.
pub const NO_POOL: &str = "none";

/// Whether `pool` is one of the queue's own pools, which `[queue.pools]` can't size.
pub(crate) fn is_reserved_pool(pool: &PoolKey) -> bool {
    matches!(
        pool.name(),
        AGENT_POOL | CHECK_POOL | MERGE_POOL | EXTERNAL_POOL
    )
}

/// Why a setting can't name a pool `name`, if it can't.
pub(crate) fn pool_name_problem(name: &str) -> Option<&'static str> {
    if name.is_empty() {
        Some("is empty")
    } else if name.chars().any(char::is_whitespace) {
        Some("has whitespace")
    } else if name.contains('*') {
        Some("has a `*`: name one pool, not a pattern")
    } else if name == NO_POOL {
        Some("stands for no pool")
    } else {
        None
    }
}

/// The workflow of an assignment for every workflow that has none of its own.
pub const EVERY_WORKFLOW: &str = "*";
/// The part of a pool's name that stands for the repo of a queued item.
pub(crate) const REPO_PART: &str = "{repo}";
/// The part of a pool's name that stands for the base branch of a queued item.
pub(crate) const BASE_PART: &str = "{base}";

/// Who starts the runs an assignment is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum Runs {
    /// Runs the queue starts.
    Queue,
    /// Runs a person, or anything else but the queue, starts.
    Outside,
}

impl Runs {
    pub fn as_str(self) -> &'static str {
        match self {
            Runs::Queue => "queue",
            Runs::Outside => "outside",
        }
    }

    fn started(self) -> &'static str {
        match self {
            Runs::Queue => "started by the queue",
            Runs::Outside => "started outside the queue",
        }
    }
}

impl FromStr for Runs {
    type Err = String;

    fn from_str(s: &str) -> std::result::Result<Self, String> {
        match s {
            "queue" => Ok(Runs::Queue),
            "outside" => Ok(Runs::Outside),
            other => Err(format!("unknown kind of run {other:?}")),
        }
    }
}

/// `--runs`: which runs a command or a config entry is about. `all` is kept as one assignment of
/// each kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum RunsChoice {
    Queue,
    Outside,
    All,
}

impl RunsChoice {
    /// What `assign` changes when `--runs` is left out.
    pub const ASSIGN_DEFAULT: Self = Self::Outside;
    /// What `unassign` removes when `--runs` is left out.
    pub const UNASSIGN_DEFAULT: Self = Self::All;

    pub fn each(self) -> &'static [Runs] {
        match self {
            RunsChoice::Queue => &[Runs::Queue],
            RunsChoice::Outside => &[Runs::Outside],
            RunsChoice::All => &[Runs::Queue, Runs::Outside],
        }
    }
}

impl FromStr for RunsChoice {
    type Err = String;

    fn from_str(s: &str) -> std::result::Result<Self, String> {
        match s {
            "queue" => Ok(RunsChoice::Queue),
            "outside" => Ok(RunsChoice::Outside),
            "all" => Ok(RunsChoice::All),
            other => Err(format!(
                "unknown runs {other:?}: give queue, outside or all"
            )),
        }
    }
}

/// Where an assignment comes from. Of two for the same workflow and repo, the later one here wins.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum Source {
    BuiltIn,
    Config,
    /// Set with `conductor queue pool assign`, the MCP tool or the web route.
    Live,
}

/// Which pool the runs of a workflow take their places in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct Assignment {
    /// The workflow's name, or `*` for every workflow without an assignment of its own.
    pub workflow: String,
    /// The slug of the one repo it is for; `null` for all repos.
    pub repo: Option<String>,
    pub runs: Runs,
    /// The pool. `{repo}` and `{base}` in it stand for the queued item's repo and base branch.
    /// `null`: these runs take no place.
    pub pool: Option<String>,
    /// When a live assignment ends by itself (RFC 3339); `null` until `queue pool unassign`.
    pub until: Option<String>,
    pub source: Source,
}

impl Assignment {
    pub(crate) fn built_in(workflow: &str, runs: Runs, pool: Option<&str>) -> Self {
        Assignment {
            workflow: workflow.to_string(),
            repo: None,
            runs,
            pool: pool.map(str::to_string),
            until: None,
            source: Source::BuiltIn,
        }
    }

    pub(crate) fn is_general(&self) -> bool {
        self.workflow == EVERY_WORKFLOW
    }

    /// How exactly it names a run: first by the workflow, then by the repo.
    pub(crate) fn specificity(&self) -> (bool, bool) {
        (!self.is_general(), self.repo.is_some())
    }

    pub(crate) fn same_target(&self, other: &Assignment) -> bool {
        self.workflow == other.workflow && self.repo == other.repo && self.runs == other.runs
    }

    pub(crate) fn covers(&self, workflow: &str, repo: Option<&str>, runs: Runs) -> bool {
        self.runs == runs
            && (self.is_general() || self.workflow == workflow)
            && (self.repo.is_none() || self.repo.as_deref() == repo)
    }

    /// Whether some run could be covered by both.
    pub(crate) fn overlaps(&self, other: &Assignment) -> bool {
        self.runs == other.runs
            && (self.is_general() || other.is_general() || self.workflow == other.workflow)
            && (self.repo.is_none() || other.repo.is_none() || self.repo == other.repo)
    }

    /// The pool as a person types it.
    pub fn pool_name(&self) -> &str {
        self.pool.as_deref().unwrap_or(NO_POOL)
    }

    /// The pool of a run of the queue, for an item of the repo `repo` that merges into `base`.
    pub fn key_for_item(&self, repo: &str, base: &str) -> Option<PoolKey> {
        let pool = self.pool.as_deref()?;
        Some(PoolKey::new(
            pool.replace(REPO_PART, repo).replace(BASE_PART, base),
        ))
    }

    /// The pool of a run started outside the queue.
    pub fn key(&self) -> Option<PoolKey> {
        self.pool.as_deref().map(PoolKey::new)
    }

    /// `review-pr runs started outside the queue in alpha`.
    pub fn runs_in_words(&self) -> String {
        let workflow = match self.workflow.as_str() {
            EVERY_WORKFLOW => "all other".to_string(),
            name => name.to_string(),
        };
        let repo = match &self.repo {
            Some(repo) => format!(" in {repo}"),
            None => String::new(),
        };
        format!("{workflow} runs {}{repo}", self.runs.started())
    }

    /// The command that gives these runs another pool.
    pub(crate) fn change_command(&self) -> String {
        let repo = match &self.repo {
            Some(repo) => format!(" --repo {repo}"),
            None => String::new(),
        };
        format!(
            "conductor queue pool assign {} <pool> --runs {}{repo}",
            shown_workflow(&self.workflow),
            self.runs.as_str()
        )
    }
}

impl fmt::Display for Assignment {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.pool {
            Some(pool) => write!(f, "{} use the pool {pool}", self.runs_in_words())?,
            None => write!(f, "{} use no pool", self.runs_in_words())?,
        }
        match &self.until {
            Some(until) => write!(f, " until {until}"),
            None => Ok(()),
        }
    }
}

/// A workflow as it is typed in a shell.
pub(crate) fn shown_workflow(workflow: &str) -> &str {
    match workflow {
        EVERY_WORKFLOW => "'*'",
        name => name,
    }
}

/// `[[queue.pool_assignments]]`: the pool of a workflow's runs, unless another is set live.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AssignmentConfig {
    /// The workflow's name, or `*` for every workflow without an assignment of its own.
    pub workflow: String,
    /// The slug of one repo; left out for all.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    /// `outside` unless said otherwise, as with `queue pool assign`.
    #[serde(default = "default_runs")]
    pub runs: RunsChoice,
    /// One of the queue's own pools, one of `[queue.pools]`, or `none`.
    pub pool: String,
}

fn default_runs() -> RunsChoice {
    RunsChoice::ASSIGN_DEFAULT
}

impl AssignmentConfig {
    pub(crate) fn assignments(&self) -> impl Iterator<Item = Assignment> + '_ {
        self.runs.each().iter().map(|runs| Assignment {
            workflow: self.workflow.clone(),
            repo: self.repo.clone(),
            runs: *runs,
            pool: pool_or_none(&self.pool).map(str::to_string),
            until: None,
            source: Source::Config,
        })
    }
}

/// Refuse `[[queue.pool_assignments]]` entries that can't count. The message names the entry.
pub(crate) fn validate_config(config: &QueueConfig) -> std::result::Result<(), String> {
    let mut seen: Vec<Assignment> = Vec::new();
    for entry in &config.pool_assignments {
        let refuse = |problem: String| {
            Err(format!(
                "`[[queue.pool_assignments]]` for the workflow {:?}: {problem}",
                entry.workflow
            ))
        };
        if let Some(problem) = workflow_problem(&entry.workflow) {
            return refuse(problem);
        }
        if let Err(problem) = check_pool(&entry.pool, entry.runs) {
            return refuse(problem);
        }
        if let Some(pool) = pool_or_none(&entry.pool) {
            if !is_reserved_pool(&PoolKey::new(pool)) && !config.pools.contains_key(pool) {
                return refuse(format!(
                    "the pool {pool:?} has no size; give it one in `[queue.pools]`"
                ));
            }
        }
        for assignment in entry.assignments() {
            if seen.iter().any(|other| other.same_target(&assignment)) {
                return refuse(format!(
                    "there are two entries for {}",
                    assignment.runs_in_words()
                ));
            }
            seen.push(assignment);
        }
    }
    Ok(())
}

pub(crate) fn pool_or_none(pool: &str) -> Option<&str> {
    Some(pool).filter(|pool| *pool != NO_POOL)
}

pub(crate) fn workflow_problem(workflow: &str) -> Option<String> {
    if workflow == EVERY_WORKFLOW {
        None
    } else if workflow.is_empty() {
        Some("a workflow needs a name".to_string())
    } else if workflow.chars().any(|c| c.is_whitespace() || c == '*') {
        Some(format!(
            "{workflow:?} can't be a workflow: give one name, or `*` for every workflow"
        ))
    } else {
        None
    }
}

/// Whether runs of the kind `runs` can be given `pool`, apart from its size.
pub(crate) fn check_pool(pool: &str, runs: RunsChoice) -> std::result::Result<(), String> {
    let for_queue = runs != RunsChoice::Outside;
    let Some(pool) = pool_or_none(pool) else {
        if for_queue {
            return Err(
                "the queue's runs always have a pool, so it can't be `none`; to let more of them \
                 run at once, raise the pool's capacity with `conductor queue pool set <pool> <n>`"
                    .to_string(),
            );
        }
        return Ok(());
    };
    if let Some(problem) = pool_name_problem(pool) {
        return Err(format!("the pool name {pool:?} {problem}"));
    }
    // It has no limit, so agent steps in it would all run at once.
    if pool == EXTERNAL_POOL {
        return Err(format!(
            "the pool `{EXTERNAL_POOL}` has no limit and is for script steps that wait on something \
             outside, so no workflow's runs can use it; name such a step in `[step_pools]` of the \
             repo's .conductor/pipeline.toml"
        ));
    }
    let key = PoolKey::new(pool);
    let plain = pool.replace(REPO_PART, "").replace(BASE_PART, "");
    if plain != pool {
        if runs != RunsChoice::Queue {
            return Err(format!(
                "{REPO_PART} and {BASE_PART} stand for a queued item's repo and base branch, so \
                 {pool:?} is only for `--runs queue`"
            ));
        }
        if key.name() != MERGE_POOL {
            return Err(format!(
                "{REPO_PART} and {BASE_PART} can only be used in a `{MERGE_POOL}:` pool"
            ));
        }
    }
    if plain.contains(['{', '}']) {
        return Err(format!(
            "the pool name {pool:?} has braces; only {REPO_PART} and {BASE_PART} mean something"
        ));
    }
    // Each merge pool has a scope, and the queue's other pools have none.
    let has_scope = key.scope().is_some_and(|scope| !scope.is_empty());
    let exists = match key.name() {
        MERGE_POOL => has_scope,
        _ => !is_reserved_pool(&key) || pool == key.name(),
    };
    if !exists {
        return Err(format!(
            "there is no pool {pool:?}; the queue's own are `{AGENT_POOL}`, `{CHECK_POOL}` and \
             `{MERGE_POOL}:<repo>/<base>`"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
