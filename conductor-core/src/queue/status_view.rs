//! What `conductor queue status` and `conductor_queue_status` show of the queue when asked for
//! less of it (#4516): only some repos' items (`--repo`), only one base's (`--base`), only the
//! unfinished ones (`--open`), and a brief form with one line per unfinished item (`--brief`).
//! Without any of them both outputs are what they were.
//!
//! The CLI and the MCP tool both build their JSON through [`StatusView::json`], so they can't
//! return different things for the same options.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use rusqlite::Connection;
use serde::Serialize;
use serde_json::Value;

use super::branch_suites::{self, SuitesRows, SuitesShown};
use super::watch::{AgentHandling, AgentMay, WatchModeStatus};
use super::{find_repo, status_json_with, QueueState, QueueStatusItem, RunnerStatus, StatusEntry};
use crate::config::Config;
use crate::error::Result;

/// The longest `reason` of a brief item, in characters.
pub const BRIEF_REASON_MAX_CHARS: usize = 120;

/// The filter as it is asked for: repo slugs, a base branch and whether finished items are left
/// out. [`Self::resolve`] checks the repos.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StatusFilter {
    /// Only the items of these repos; every repo when empty.
    pub repos: Vec<String>,
    /// Only the items with this base branch.
    pub base: Option<String>,
    /// Leave out the finished items (merged, closed, handed off and cancelled).
    pub open: bool,
}

impl StatusFilter {
    /// The filter with each repo looked up as `queue wait --repo` does: an unknown repo is an
    /// error, and a repo is kept under the slug it is registered with.
    pub fn resolve(&self, conn: &Connection, config: &Config) -> Result<ResolvedFilter> {
        let mut repos: Vec<String> = Vec::new();
        for slug in &self.repos {
            let repo = find_repo(conn, config, slug)?;
            if !repos.contains(&repo.slug) {
                repos.push(repo.slug);
            }
        }
        Ok(ResolvedFilter {
            repos,
            base: self.base.clone(),
            open: self.open,
        })
    }
}

/// A [`StatusFilter`] whose repos are known. The default keeps everything.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResolvedFilter {
    repos: Vec<String>,
    base: Option<String>,
    open: bool,
}

impl ResolvedFilter {
    /// Whether it keeps only some repos or one base.
    pub fn is_scoped(&self) -> bool {
        !self.repos.is_empty() || self.base.is_some()
    }

    /// Whether it leaves out the finished items.
    pub fn open(&self) -> bool {
        self.open
    }

    /// Whether an item or a base of `repo` onto `base` is in scope (the repos and the base,
    /// whatever `open` says).
    pub fn keeps_place(&self, repo: &str, base: &str) -> bool {
        (self.repos.is_empty() || self.repos.iter().any(|r| r == repo))
            && self.base.as_deref().is_none_or(|b| b == base)
    }

    /// Leave out of `entries` the items out of scope, finished or not.
    pub fn apply_place(&self, entries: &mut Vec<StatusEntry>) {
        entries.retain(|e| self.keeps_place(&e.item.repo_slug, &e.item.base_branch));
    }

    /// The bases on record that are in scope and that `shown` lists (#4782), as the text form
    /// lists them, with how many in scope it left out.
    pub fn suite_rows(&self, conn: &Connection, shown: SuitesShown) -> Result<SuitesRows> {
        branch_suites::status_rows_shown(conn, shown, |repo, base| self.keeps_place(repo, base))
    }

    /// Add the bases in scope that `shown` lists to `json` as `branch_suites`, when there are
    /// some. Unscoped and with [`SuitesShown::All`] it keeps every base, as
    /// [`branch_suites::add_to_status_json`] does.
    pub fn add_suites_to_json(
        &self,
        conn: &Connection,
        json: &mut Value,
        shown: SuitesShown,
    ) -> Result<()> {
        branch_suites::add_to_status_json_where(conn, json, shown, |repo, base| {
            self.keeps_place(repo, base)
        })
    }
}

/// What a status read shows: the filter, the brief form, and whether the JSON counts the finished
/// items it left out (`finished_hidden`, as `conductor_queue_status` does).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StatusView {
    pub filter: ResolvedFilter,
    /// One short object per unfinished item ([`BriefItem`]) instead of every field.
    pub brief: bool,
    /// Add `finished_hidden`, the number of finished items in scope that were left out.
    pub count_hidden: bool,
}

/// The parts of a queue read that its status JSON is made of.
pub struct StatusParts<'a> {
    pub runner: &'a RunnerStatus,
    pub watch_mode: &'a WatchModeStatus,
    /// Whether an agent handles each item's request, by item ID (#4473).
    pub handling: &'a HashMap<String, AgentHandling>,
    /// Whether an agent may answer each item's request now, by item ID (#4514).
    pub agent_may: &'a HashMap<String, AgentMay>,
}

impl StatusView {
    /// Which bases on record the JSON lists (#4782): only the current ones when the filter is
    /// `open` or the view is brief (`conductor_queue_status` without `all` too), else every one.
    pub fn suites_shown(&self) -> SuitesShown {
        SuitesShown::trimmed(self.filter.open || self.brief)
    }

    /// Which bases the text form lists: only the current ones, unless `--all` (#4782).
    pub fn suites_shown_text(all: bool) -> SuitesShown {
        SuitesShown::trimmed(!all)
    }

    /// Keep in `entries` what the view shows: the items in scope, without the finished ones when
    /// the filter is `open` or the view is brief. Returns how many finished items in scope were
    /// left out.
    pub fn keep(&self, entries: &mut Vec<StatusEntry>) -> usize {
        self.filter.apply_place(entries);
        let in_scope = entries.len();
        if self.filter.open || self.brief {
            entries.retain(|e| !e.item.state.is_finished());
        }
        in_scope - entries.len()
    }

    /// [`Self::json`] for a queue read, with the agent handling looked up the way both
    /// `queue status --json` and `conductor_queue_status` do: whether an agent handles each
    /// item's request (#4473), which the brief form doesn't show, so it isn't looked up there.
    pub fn json_for_read(
        &self,
        conn: &Connection,
        config: &Config,
        mut entries: Vec<StatusEntry>,
        runner: &RunnerStatus,
        watch_mode: &WatchModeStatus,
        now: DateTime<Utc>,
    ) -> Result<Value> {
        let hidden = self.keep(&mut entries);
        let handling = if self.brief {
            HashMap::new()
        } else {
            crate::needs_you::agent_handling_by_item_or_empty(conn, config, now)
        };
        // Whether an agent may answer each item's request now (#4514), which the brief form
        // doesn't show either.
        let agent_may = if self.brief {
            HashMap::new()
        } else {
            super::agent_may_of_entries(conn, config, &entries, now)
        };
        let parts = StatusParts {
            runner,
            watch_mode,
            handling: &handling,
            agent_may: &agent_may,
        };
        self.json_kept(conn, &entries, hidden, &parts, now)
    }

    /// The status JSON of `entries`, as the view shows it. With nothing asked for it is
    /// [`status_json_with`] plus the bases on record, what `queue status --json` printed before
    /// any of these options.
    pub fn json(
        &self,
        conn: &Connection,
        mut entries: Vec<StatusEntry>,
        parts: &StatusParts<'_>,
        now: DateTime<Utc>,
    ) -> Result<Value> {
        let hidden = self.keep(&mut entries);
        self.json_kept(conn, &entries, hidden, parts, now)
    }

    /// [`Self::json`] for `entries` that [`Self::keep`] already filtered, with the `hidden` count
    /// it returned.
    fn json_kept(
        &self,
        conn: &Connection,
        entries: &[StatusEntry],
        hidden: usize,
        parts: &StatusParts<'_>,
        now: DateTime<Utc>,
    ) -> Result<Value> {
        let mut json = if self.brief {
            status_brief_json(entries, parts.runner, parts.watch_mode, now)
        } else {
            status_json_with(
                entries,
                parts.runner,
                parts.watch_mode,
                parts.handling,
                parts.agent_may,
            )
        };
        if self.count_hidden {
            json["finished_hidden"] = hidden.into();
        }
        self.filter
            .add_suites_to_json(conn, &mut json, self.suites_shown())?;
        Ok(json)
    }
}

/// One unfinished item in the brief form (`queue status --brief --json`).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct BriefItem {
    /// `<repo>#<ticket>`, the form `queue retry` and the other item commands take.
    pub ticket: String,
    /// The state in the word the text table's STATE column shows: `failed`, `sign-off`,
    /// `waiting`, `not-ready`, `held` and so on for a parked item, else its state.
    pub state: String,
    pub base_branch: String,
    /// The PR's number, once it has one.
    pub pr: Option<i64>,
    /// The item's live run, else its ticket run.
    pub run_id: Option<String>,
    /// The step at work in the item's run, else the step whose gate it waits at.
    pub step: Option<String>,
    /// How long `step` has been at work or waiting, in seconds.
    pub step_secs: Option<i64>,
    pub needs_person: bool,
    /// What the item waits on, on one line and cut to 120 characters: the question of the gate
    /// it waits at, else why it is parked, else what a person is asked for it, else what the
    /// WAITS ON column says.
    pub reason: Option<String>,
    /// What the item has cost so far, in US dollars; `null` for the states that have no cost.
    pub cost_usd: Option<f64>,
}

impl BriefItem {
    /// The brief form of `e` at `now`.
    pub fn of(e: &StatusEntry, now: DateTime<Utc>) -> Self {
        let full = QueueStatusItem::from(e);
        let (step, since) = match (&full.running_step, &full.waiting_gate) {
            (Some(running), _) => (
                Some(running.step_name.clone()),
                Some(running.started_at.clone()),
            ),
            (None, Some(gate)) => (Some(gate.step_name.clone()), gate.waiting_since.clone()),
            (None, None) => (None, None),
        };
        let step_secs = since
            .as_deref()
            .and_then(|since| crate::waits::waited_for(since, now))
            .map(|waited| waited.num_seconds());
        let parked = matches!(e.item.state, QueueState::Parked | QueueState::Failed);
        let set = |text: &&str| !text.trim().is_empty();
        let reason = full
            .waiting_gate
            .as_ref()
            .and_then(|gate| gate.prompt.as_deref())
            .filter(set)
            .or(full.parked_reason.as_deref().filter(|_| parked).filter(set))
            .or(full
                .person_request
                .as_ref()
                .map(|request| request.asks.as_str())
                .filter(set))
            .or(full.display.detail.as_deref())
            .map(|text| one_line(text, BRIEF_REASON_MAX_CHARS))
            .filter(|text| !text.is_empty());
        BriefItem {
            ticket: format!("{}#{}", full.repo, full.ticket),
            state: e.shown_state_at(now).to_string(),
            base_branch: full.base_branch,
            pr: full.pr_number,
            run_id: full.active_run_id.or(full.workflow_run_id),
            step,
            step_secs,
            needs_person: full.needs_person,
            reason,
            cost_usd: full.cost_usd,
        }
    }

    /// The step and how long it has been at it, as the brief text line shows them:
    /// `implement 12m04s`, `implement` or `-`.
    pub fn step_text(&self) -> String {
        match (&self.step, self.step_secs) {
            (Some(step), Some(secs)) => format!("{step} {}", crate::usage::fmt_duration(secs)),
            (Some(step), None) => step.clone(),
            (None, _) => "-".to_string(),
        }
    }
}

/// `text` on one line (every run of whitespace, line breaks too, made one space) and cut to `max`
/// characters, the last of them then `…`.
pub fn one_line(text: &str, max: usize) -> String {
    let joined = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if joined.chars().count() <= max {
        return joined;
    }
    let mut cut: String = joined.chars().take(max.saturating_sub(1)).collect();
    cut.push('…');
    cut
}

/// The brief form of the unfinished `entries`, in queue order.
pub fn brief_items(entries: &[StatusEntry], now: DateTime<Utc>) -> Vec<BriefItem> {
    entries
        .iter()
        .filter(|e| !e.item.state.is_finished())
        .map(|e| BriefItem::of(e, now))
        .collect()
}

/// The brief status JSON: the runner, the watch mode, `in_flight` and one [`BriefItem`] per
/// unfinished entry.
pub fn status_brief_json(
    entries: &[StatusEntry],
    runner: &RunnerStatus,
    watch_mode: &WatchModeStatus,
    now: DateTime<Utc>,
) -> Value {
    // As in [`QueueStatus::new`]; a finished item is never under way.
    let in_flight = entries
        .iter()
        .any(|e| super::item_wait::under_way_entry(e, runner.pause.as_ref()));
    let value = |v: std::result::Result<Value, serde_json::Error>| {
        v.expect("the status has only string keys")
    };
    serde_json::json!({
        "runner": value(serde_json::to_value(runner)),
        "watch_mode": value(serde_json::to_value(watch_mode)),
        "in_flight": in_flight,
        "items": value(serde_json::to_value(brief_items(entries, now))),
    })
}

#[cfg(test)]
mod tests;
