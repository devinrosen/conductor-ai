//! What a client shows for a queue item (#4264): a stage from a small closed set, and a label,
//! detail, tone and icon, so a client can draw a state it doesn't know yet.
//!
//! Conductor says what a state means; the client decides how to draw it. The `WAITS ON` text of
//! `conductor queue status` comes from [`waits_on`] here, so the table and `display.detail` agree.

use chrono::{DateTime, Utc};
use serde::Serialize;

use super::check::{self, CheckState};
use super::conflict_wait::CONFLICTS_NOTE;
use super::parking::{park_kind_at, ParkKind};
use super::readiness::{StatusEntry, ORIGIN_GITHUB_BODY, ORIGIN_GITHUB_RELATION};
use super::{NeedsPerson, QueueItem, QueueState};
use crate::pipeline::resources::BASE_EXTERNAL_STEPS;
use crate::waits::{PersonRequestKind, ResourceWait, Wait};
use crate::workflow::{progress_line_with_clock, script_wait_text, ScriptWait};

/// Where an item is, in a small set that every [`QueueState`] (and every way an item is parked)
/// maps into. The set is closed: adding a value is a breaking API change. A new queue state maps
/// to one of these, so a client that knows only these can still place it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum QueueStage {
    /// Waits to start: pending, ready, or parked only behind something that frees up itself.
    Queued,
    /// Its check that the ticket is ready runs.
    Checking,
    /// Its ticket run is under way, or waits at a gate conductor decides itself.
    Running,
    /// A person has to act: a gate, a sign-off, an already-fixed ticket or a not-ready one.
    NeedsYou,
    /// Its PR is approved: it waits to prepare, prepares, waits for its merge, or waits for a
    /// person to merge it.
    Approved,
    /// Its merge run is under way.
    Merging,
    /// Merged, or closed as already fixed.
    Done,
    /// Its run or merge failed, also while a person is fixing it.
    Failed,
    /// Taken out of the queue.
    Cancelled,
}

impl QueueStage {
    pub const ALL: [QueueStage; 9] = [
        QueueStage::Queued,
        QueueStage::Checking,
        QueueStage::Running,
        QueueStage::NeedsYou,
        QueueStage::Approved,
        QueueStage::Merging,
        QueueStage::Done,
        QueueStage::Failed,
        QueueStage::Cancelled,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            QueueStage::Queued => "queued",
            QueueStage::Checking => "checking",
            QueueStage::Running => "running",
            QueueStage::NeedsYou => "needs_you",
            QueueStage::Approved => "approved",
            QueueStage::Merging => "merging",
            QueueStage::Done => "done",
            QueueStage::Failed => "failed",
            QueueStage::Cancelled => "cancelled",
        }
    }

    /// The tone of an item in this stage.
    pub fn tone(self) -> DisplayTone {
        match self {
            QueueStage::Queued | QueueStage::Cancelled => DisplayTone::Neutral,
            QueueStage::Checking | QueueStage::Running | QueueStage::Merging => DisplayTone::Info,
            QueueStage::NeedsYou => DisplayTone::Attention,
            QueueStage::Approved | QueueStage::Done => DisplayTone::Success,
            QueueStage::Failed => DisplayTone::Danger,
        }
    }

    /// The icon of an item in this stage, when what it waits on doesn't give one.
    pub fn icon(self) -> DisplayIcon {
        match self {
            QueueStage::Queued => DisplayIcon::Clock,
            QueueStage::Checking | QueueStage::Running => DisplayIcon::Run,
            QueueStage::NeedsYou => DisplayIcon::Alert,
            QueueStage::Approved | QueueStage::Done => DisplayIcon::Check,
            QueueStage::Merging => DisplayIcon::Merge,
            QueueStage::Failed | QueueStage::Cancelled => DisplayIcon::Cross,
        }
    }
}

/// How an item should look: a client picks its own colors for these.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum DisplayTone {
    Neutral,
    Info,
    Success,
    Attention,
    Danger,
}

impl DisplayTone {
    pub const ALL: [DisplayTone; 5] = [
        DisplayTone::Neutral,
        DisplayTone::Info,
        DisplayTone::Success,
        DisplayTone::Attention,
        DisplayTone::Danger,
    ];
}

/// An icon token, which each client maps to its own symbol. A client shows its default symbol
/// for a token it doesn't know.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum DisplayIcon {
    /// Waits its turn.
    Clock,
    /// Approved or done.
    Check,
    /// A run or check under way.
    Run,
    /// A merge under way.
    Merge,
    /// Waits for a place in a pool.
    Pool,
    /// Waits for the usage limit to reset.
    Gauge,
    /// Waits on another ticket or its merge.
    Link,
    /// Needs a person.
    Alert,
    /// Failed or cancelled.
    Cross,
}

impl DisplayIcon {
    pub const ALL: [DisplayIcon; 9] = [
        DisplayIcon::Clock,
        DisplayIcon::Check,
        DisplayIcon::Run,
        DisplayIcon::Merge,
        DisplayIcon::Pool,
        DisplayIcon::Gauge,
        DisplayIcon::Link,
        DisplayIcon::Alert,
        DisplayIcon::Cross,
    ];
}

/// What a client shows for an item, whatever its state: English text for now.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct QueueDisplay {
    /// Short text for the item's state, such as `Preparing to merge` or `Ready to merge`.
    pub label: String,
    /// What it waits on, the same text as the `WAITS ON` column of `conductor queue status`;
    /// `null` where that column shows `-`.
    pub detail: Option<String>,
    pub tone: DisplayTone,
    pub icon: DisplayIcon,
}

/// The stage and label of an item in `state` when nothing else about it says otherwise. One arm
/// per state and no catch-all, so a new state doesn't compile until it has both. Its tone and
/// icon are its stage's.
pub fn state_default(state: QueueState) -> (QueueStage, &'static str) {
    use QueueStage as S;
    match state {
        QueueState::Pending => (S::Queued, "Queued"),
        QueueState::Ready => (S::Queued, "Ready to start"),
        QueueState::Running => (S::Running, "Running"),
        QueueState::Gated => (S::NeedsYou, "Waiting at a gate"),
        QueueState::Approved => (S::Approved, "Approved"),
        QueueState::Preparing => (S::Approved, "Preparing to merge"),
        QueueState::Prepared => (S::Approved, "Ready to merge"),
        QueueState::Merging => (S::Merging, "Merging"),
        QueueState::Merged => (S::Done, "Merged"),
        QueueState::Closed => (S::Done, "Closed as already fixed"),
        QueueState::HandedOff => (S::Done, "Handed off"),
        QueueState::Parked | QueueState::Failed => (S::Failed, "Failed"),
        QueueState::Cancelled => (S::Cancelled, "Cancelled"),
    }
}

/// The label of a parked item of `kind`: what the STATE column's word means.
fn park_label(kind: ParkKind) -> &'static str {
    match kind {
        ParkKind::Failed => "Failed",
        ParkKind::SignOff => "Needs sign-off",
        ParkKind::Waiting => "Waiting on another item",
        ParkKind::BeingFixed => "Being fixed",
        ParkKind::AlreadyFixed => "Found already fixed",
        ParkKind::NotReady | ParkKind::StartHeld => "Not ready",
        ParkKind::Settling => "Checked again soon",
        ParkKind::Held => "Held for a person to merge",
        ParkKind::TransientRetry => "Retrying soon",
    }
}

/// The stage of a parked item of `kind` that needs no person now.
fn park_stage(kind: ParkKind) -> QueueStage {
    match kind {
        ParkKind::Failed | ParkKind::BeingFixed => QueueStage::Failed,
        ParkKind::Waiting | ParkKind::Settling => QueueStage::Queued,
        // A person merges its PR, which needs nothing from the queue. A retrying item's merge
        // runs again by itself (#4265).
        ParkKind::Held | ParkKind::TransientRetry => QueueStage::Approved,
        // Claimed: a person is on it, so it still waits for one.
        ParkKind::SignOff | ParkKind::AlreadyFixed | ParkKind::NotReady | ParkKind::StartHeld => {
            QueueStage::NeedsYou
        }
    }
}

/// Whether the item's check that the ticket is ready runs now, before it starts.
fn check_runs(i: &QueueItem) -> bool {
    matches!(i.state, QueueState::Pending | QueueState::Ready)
        && check::awaits_check(i)
        && i.check_state() == Some(CheckState::Checking)
}

/// The item's stage.
pub fn stage(e: &StatusEntry) -> QueueStage {
    stage_at(e, Utc::now())
}

/// [`stage`] at `now`.
pub fn stage_at(e: &StatusEntry, now: DateTime<Utc>) -> QueueStage {
    let i = &e.item;
    match i.state {
        QueueState::Merged | QueueState::Closed | QueueState::HandedOff => return QueueStage::Done,
        QueueState::Cancelled => return QueueStage::Cancelled,
        _ => {}
    }
    match e.needs_person_reason_at(now) {
        Some(NeedsPerson::Failure) => return QueueStage::Failed,
        Some(_) => return QueueStage::NeedsYou,
        None => {}
    }
    if let Some(kind) = park_kind_at(i, now) {
        return park_stage(kind);
    }
    if check_runs(i) {
        return QueueStage::Checking;
    }
    if i.state == QueueState::Gated {
        // A gate conductor decides itself, or one answered whose run waits for a slot.
        return if i.prepare_run_id.is_some() {
            QueueStage::Approved
        } else {
            QueueStage::Running
        };
    }
    state_default(i.state).0
}

/// The item's label, from the word `queue status` prints in its STATE column.
pub fn label(e: &StatusEntry) -> &'static str {
    label_at(e, Utc::now())
}

/// [`label`] at `now`.
fn label_at(e: &StatusEntry, now: DateTime<Utc>) -> &'static str {
    let i = &e.item;
    if let Some(kind) = park_kind_at(i, now) {
        return park_label(kind);
    }
    if check_runs(i) {
        return "Checking the ticket";
    }
    if e.shown_state_at(now) == QueueState::Ready.as_str() {
        // One that goes on with its run says so, whatever it waits for (#4792).
        if i.continues_run() {
            return "Ready to continue";
        }
        return state_default(QueueState::Ready).1;
    }
    state_default(i.state).1
}

/// The item's tone: from its stage, but a merge the runner retries after a transient GitHub
/// error (#4265) is under way rather than done, so `info`.
fn tone(e: &StatusEntry, stage: QueueStage) -> DisplayTone {
    match &e.wait {
        Some(Wait::Resource(ResourceWait::TransientRetry { .. })) => DisplayTone::Info,
        _ => stage.tone(),
    }
}

/// The item's icon: from what it waits on when that is a pool, the usage limit, another
/// ticket or a time, else from its stage.
fn icon(e: &StatusEntry, stage: QueueStage) -> DisplayIcon {
    match &e.wait {
        Some(Wait::Resource(ResourceWait::TransientRetry { .. })) => DisplayIcon::Clock,
        // Its turn comes, and its merge run resolves the conflict (#4143).
        Some(Wait::Resource(ResourceWait::BaseConflict { .. })) => DisplayIcon::Clock,
        // A paused run (#3911) goes on when it is resumed.
        Some(Wait::Resource(ResourceWait::Paused { .. })) => DisplayIcon::Clock,
        Some(Wait::Resource(ResourceWait::Slot { .. })) => DisplayIcon::Pool,
        Some(Wait::Resource(ResourceWait::Usage { .. })) => DisplayIcon::Gauge,
        Some(Wait::Resource(ResourceWait::Blocker { .. } | ResourceWait::Merge { .. })) => {
            DisplayIcon::Link
        }
        _ => stage.icon(),
    }
}

/// What a client shows for the item.
pub fn display(e: &StatusEntry) -> QueueDisplay {
    display_at(e, Utc::now())
}

/// [`display`] at `now`.
pub fn display_at(e: &StatusEntry, now: DateTime<Utc>) -> QueueDisplay {
    let stage = stage_at(e, now);
    // A handed-off item says why a person merges its PR (#4076).
    let label = match (&e.item.state, &e.item.handed_off) {
        (QueueState::HandedOff, Some(reason)) => format!("Handed off: {reason}"),
        _ => label_at(e, now).to_string(),
    };
    QueueDisplay {
        label,
        detail: waits_on_at(e, now),
        tone: tone(e, stage),
        icon: icon(e, stage),
    }
}

/// What `i` waits on while the runner holds its next start for `reason`, with what that start is
/// when it isn't a plain one.
fn held_start(i: &QueueItem, reason: &str) -> String {
    if check::is_due(i) {
        return format!("its check that the ticket is ready: {reason}");
    }
    match i.resume_from_step.as_deref() {
        Some(step) if !matches!(i.state, QueueState::Approved | QueueState::Prepared) => {
            format!("{reason}, then resume from step {step}")
        }
        _ => reason.to_string(),
    }
}

/// What a step with a place in an external pool waits on (#4274): GitHub for the pipeline base's
/// checks waits, and something conductor can't name for a repo's own step.
pub fn external_wait_text(step: &str) -> String {
    let source = if BASE_EXTERNAL_STEPS.contains(&step) {
        "GitHub"
    } else {
        "an outside source"
    };
    format!("waiting on {source}: {step}")
}

/// The running step's name and what its script reported, with the time of its last output (#4123).
/// `None` when no step runs, or when it reported nothing.
fn step_progress(e: &StatusEntry) -> Option<(&str, String)> {
    let step = e.running_step.as_ref()?;
    let progress = step
        .progress
        .as_ref()
        .and_then(|p| progress_line_with_clock(p, step.last_output_at.as_deref()));
    // A quiet wait (#4616); one for a person is the item's request, which is shown first.
    let wait = step
        .script_wait
        .as_ref()
        .filter(|w| !matches!(w, ScriptWait::Person { .. }))
        .map(script_wait_text);
    let line = match (progress, wait) {
        (Some(progress), Some(wait)) => format!("{progress}; {wait}"),
        (progress, wait) => progress.or(wait)?,
    };
    Some((&step.name, line))
}

/// `text`, which names `step`, and what the running step reported. That step is named too when it
/// is another one.
fn with_step_progress(text: String, step: &str, e: &StatusEntry) -> String {
    match step_progress(e) {
        Some((name, line)) if name == step => format!("{text}; {line}"),
        Some((name, line)) => format!("{text}; {name}: {line}"),
        None => text,
    }
}

/// What the item waits on, in the words of the `WAITS ON` column of `conductor queue status`;
/// `None` where that column shows `-`. An item that waits on nothing, or whose step waits on
/// something outside or is delayed, also says what its running script reported.
pub fn waits_on(e: &StatusEntry) -> Option<String> {
    waits_on_at(e, Utc::now())
}

/// [`waits_on`] at `now`.
pub fn waits_on_at(e: &StatusEntry, now: DateTime<Utc>) -> Option<String> {
    let i = &e.item;
    // What the run did that the stored state doesn't show yet goes first (#3951).
    let text = if let Some(lag) = e.run_lag() {
        lag
    } else if let Some(g) = &e.waiting_gate {
        format!(
            "a person, at gate {} ({})",
            g.step_name,
            g.approve_command()
        )
    } else if let Some(request) = e
        .person_request
        .as_ref()
        .filter(|r| r.kind == PersonRequestKind::ScriptWait)
    {
        // A script of its run waits for a person (#4616): its message.
        format!("a person: {}", request.asks)
    } else if let Some(s) = &e.waiting_for_slot {
        s.describe()
    } else if let Some(Wait::Resource(ResourceWait::BaseConflict { files })) = &e.wait {
        // A base check found it (#4143); its own merge run resolves it, not a person.
        format!(
            "base conflict in {}: resolved at its turn",
            files.join(", ")
        )
    } else if let Some(Wait::Resource(ResourceWait::QueuePaused { .. })) = &e.wait {
        // An item the pause holds (#4040): ready, pending, or approved while merges wait.
        "the queue pause (`conductor queue resume`)".to_string()
    } else if let Some(Wait::Resource(ResourceWait::StartHeld { reason })) = &e.wait {
        held_start(i, reason)
    } else if let Some(release) = &e.waiting_for_release {
        // Added `--after-release` (#3819): its base is cut once that release ships.
        format!("waiting for {release}")
    } else if let Some(install) = &e.needs_conductor {
        // Its pipeline base needs a newer conductor than the runner (#3819).
        install.clone()
    } else if let Some(m) = &e.waiting_for_merge {
        // A ready item waits for one in its own repo, a merge for one in any repo.
        let repo = if m.repo_slug == i.repo_slug {
            ""
        } else {
            m.repo_slug.as_str()
        };
        let answered = m
            .answered_step
            .as_deref()
            .map(|step| format!("answered at gate {step}; "))
            .unwrap_or_default();
        // An approved item waits only for an item ahead whose PR conflicts with its own (#4587).
        let resume = if i.state == QueueState::Approved {
            CONFLICTS_NOTE.to_string()
        } else {
            i.resume_from_step
                .as_deref()
                .map(|step| format!(", then resume from step {step}"))
                .unwrap_or_default()
        };
        format!(
            "{answered}waiting for {repo}#{} to merge{resume}",
            m.source_id
        )
    } else if let Some(a) = &e.waiting_after {
        let gone = if a.state.is_none() {
            " (it left the queue)"
        } else {
            ""
        };
        if a.hold {
            format!("merge held until {} merges{gone}", a.label())
        } else {
            format!("waiting on {} to merge{gone}, then {}", a.label(), a.then())
        }
    } else if let Some(b) = i.being_fixed_at(now) {
        format!("being fixed: {} (until {})", b.note, b.until_local())
    } else if let Some(at) = i
        .transient_retry_local()
        .filter(|_| e.shown_state_at(now) == ParkKind::TransientRetry.as_str())
    {
        // The runner merges it again itself (#4265), not a person.
        format!("a transient GitHub error: the merge runs again at {at}")
    } else if let Some(until) = i
        .check
        .as_ref()
        .filter(|_| e.shown_state_at(now) == ParkKind::Settling.as_str())
        .and_then(|c| c.settling_until_local())
    {
        // Held only until its edits settle (#4220): the runner checks it again, not a person.
        format!("changed during its check: checked again at {until}")
    } else if let Some(next) =
        super::start_hold::next_command(&i.label(), &i.ticket_source_id, &i.start_holds)
            .filter(|_| e.shown_state_at(now) == ParkKind::StartHeld.as_str())
    {
        // Held before it starts (#4600): a person reads it, then ends the hold.
        format!(
            "{}; once you have read it: `{next}`",
            i.parked_reason.as_deref().unwrap_or("not ready")
        )
    } else if e.shown_state_at(now) == ParkKind::NotReady.as_str() {
        let label = i.label();
        format!(
            "{}; answer on the ticket, `conductor queue recheck {label}` to check it again, or \
             `conductor queue approve {label}` to start it anyway",
            i.parked_reason.as_deref().unwrap_or("not ready")
        )
    } else if let Some(check) = i.check.as_ref().filter(|_| check::awaits_check(i)) {
        match (check.state, check.run_id.as_deref()) {
            (CheckState::Checking, Some(run)) => format!(
                "checking that the ticket is ready (run {})",
                run.chars().take(8).collect::<String>()
            ),
            (CheckState::Checking, None) => "checking that the ticket is ready".to_string(),
            _ => "its check that the ticket is ready".to_string(),
        }
    } else if let Some(d) = &e.delayed_step {
        let notice = format!("{}: {}", d.level.as_str(), d.describe());
        with_step_progress(notice, &d.step_name, e)
    } else if let Some(step) = &e.waiting_external {
        with_step_progress(external_wait_text(step), step, e)
    } else if e.waiting_on.is_empty() {
        match (
            i.state,
            i.parked_reason.as_deref(),
            i.resume_from_step.as_deref(),
        ) {
            (QueueState::Parked | QueueState::Failed, reason, _) => {
                let reason = reason.unwrap_or("no reason given");
                match &e.retry {
                    Some(plan) => format!("{reason}; retry: {}", plan.command(&i.label())),
                    None => reason.to_string(),
                }
            }
            (QueueState::Closed, _, _) => match &i.already_fixed {
                Some(found) => format!(
                    "closed as already fixed (evidence: {})",
                    found.evidence_link(&i.ticket_url)
                ),
                None => "closed as already fixed".to_string(),
            },
            // A retry with --from-step: the runner resumes the run when it has a slot.
            (QueueState::Ready | QueueState::Running, _, Some(step)) => {
                format!("resume from step {step}")
            }
            // A check that failed: the item goes on unchecked (#3872).
            _ => match i.check.as_ref() {
                Some(c) if c.state == CheckState::Failed => {
                    c.note.clone().unwrap_or_else(|| "not checked".to_string())
                }
                _ => return step_progress(e).map(|(name, line)| format!("{name}: {line}")),
            },
        }
    } else {
        e.waiting_on
            .iter()
            .map(|w| {
                // The reason of a blocker that isn't a synced ticket names it (#4324).
                if w.reason_names_it() {
                    return w.reason.clone();
                }
                let note = if w.is_not_merged() {
                    String::new()
                } else {
                    format!(" [{}]", w.reason)
                };
                let origin = match w.origin.as_str() {
                    ORIGIN_GITHUB_BODY => " (body)",
                    ORIGIN_GITHUB_RELATION => " (gh)",
                    _ => "",
                };
                let base = match w.base_branch.as_str() {
                    "" => String::new(),
                    base => format!(" ({base})"),
                };
                format!("{}{origin}{base}{note}", w.label())
            })
            .collect::<Vec<_>>()
            .join(", ")
    };
    Some(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::queue::person::person_request;
    use crate::queue::{AlreadyFixed, BeingFixed, ParkedFrom, SignOff, MERGE_HOLD_PREFIX};
    use crate::test_helpers::queue_fixture::check;
    use crate::test_helpers::t0;
    use crate::workflow::step_delay::RunningStep;
    use crate::workflow::{
        DelayLevel, LimitSource, StepDelay, StepLimit, StepProgress, WaitGateSummary,
    };

    fn item(state: QueueState) -> QueueItem {
        QueueItem {
            id: "i".into(),
            repo_id: "r".into(),
            repo_slug: "alpha".into(),
            ticket_id: "t7".into(),
            ticket_source_id: "7".into(),
            ticket_title: "a ticket".into(),
            ticket_url: "https://github.com/o/alpha/issues/7".into(),
            base_branch: "main".into(),
            workflow: "ticket-to-pr".into(),
            position: 0,
            state,
            workflow_run_id: None,
            worktree_id: None,
            pr_number: None,
            parked_reason: None,
            created_at: "2026-12-16T09:00:00Z".into(),
            updated_at: "2026-12-16T10:00:00Z".into(),
            merge_run_id: None,
            prepare_run_id: None,
            sign_off: None,
            parked_from: None,
            parked_on: None,
            resume_from_step: None,
            already_fixed: None,
            after: None,
            being_fixed: None,
            check: None,
            hold: None,
            hold_ended: None,
            transient_retry_at: None,
            fix_from_note: None,
            base_conflict: None,
            send_backs: Vec::new(),
            done_blockers: Vec::new(),
            handed_off: None,
            after_release: None,
            milestone_mismatch: None,
            finished_run: None,
            start_holds: Vec::new(),
        }
    }

    /// An entry for `item` with its person request worked out, as `snapshot` does.
    fn entry_with_gate(item: QueueItem, gate: Option<WaitGateSummary>) -> StatusEntry {
        let person_request = person_request(&item, gate.as_ref(), None, None, t0());
        StatusEntry {
            item,
            waiting_on: vec![],
            blocker_warnings: vec![],
            waiting_gate: gate,
            waiting_for_merge: None,
            waiting_for_slot: None,
            retry: None,
            waiting_after: None,
            person_request,
            wait: None,
            run_status: None,
            delayed_step: None,
            running_step: None,
            waiting_external: None,
            stuck_signs: Vec::new(),
            cost_usd: None,
            waiting_for_release: None,
            needs_conductor: None,
        }
    }

    fn entry(item: QueueItem) -> StatusEntry {
        entry_with_gate(item, None)
    }

    fn gate(run_id: &str) -> WaitGateSummary {
        WaitGateSummary {
            run_id: run_id.into(),
            workflow_name: "ticket-to-pr".into(),
            step_id: "S".into(),
            step_name: "human_review".into(),
            gate_type: "human_review".into(),
            prompt: None,
            timeout: None,
            options: vec![],
            plan_path: None,
            context: None,
            waiting_since: None,
        }
    }

    fn parked(from: ParkedFrom) -> QueueItem {
        let mut i = item(QueueState::Parked);
        i.parked_from = Some(from);
        i.parked_reason = Some("it broke".into());
        i
    }

    fn shown(e: &StatusEntry) -> (QueueStage, DisplayTone, DisplayIcon, String) {
        let d = display_at(e, t0());
        (stage_at(e, t0()), d.tone, d.icon, d.label)
    }

    #[test]
    fn every_state_has_a_stage_tone_icon_and_label() {
        for state in QueueState::ALL {
            let (stage, label) = state_default(state);
            assert!(QueueStage::ALL.contains(&stage), "{state}");
            assert!(DisplayTone::ALL.contains(&stage.tone()), "{state}");
            assert!(DisplayIcon::ALL.contains(&stage.icon()), "{state}");
            assert!(!label.is_empty(), "{state}");
        }
    }

    #[test]
    fn the_stage_set_serializes_as_documented() {
        let names: Vec<String> = QueueStage::ALL
            .iter()
            .map(|s| {
                serde_json::to_value(s)
                    .unwrap()
                    .as_str()
                    .unwrap()
                    .to_string()
            })
            .collect();
        assert_eq!(
            names,
            [
                "queued",
                "checking",
                "running",
                "needs_you",
                "approved",
                "merging",
                "done",
                "failed",
                "cancelled"
            ]
        );
        for s in QueueStage::ALL {
            assert_eq!(serde_json::to_value(s).unwrap(), s.as_str());
        }
    }

    #[test]
    fn one_item_in_each_state_gets_its_stage_and_display() {
        use QueueStage as S;
        for state in QueueState::ALL {
            let mut i = item(state);
            match state {
                QueueState::Parked => i.parked_from = Some(ParkedFrom::Run),
                QueueState::Gated => i.workflow_run_id = Some("RUN".into()),
                _ => {}
            }
            let gate = (state == QueueState::Gated).then(|| gate("RUN"));
            let e = entry_with_gate(i, gate);
            let expected = match state {
                QueueState::Pending => (S::Queued, "Queued"),
                QueueState::Ready => (S::Queued, "Ready to start"),
                QueueState::Running => (S::Running, "Running"),
                QueueState::Gated => (S::NeedsYou, "Waiting at a gate"),
                QueueState::Approved => (S::Approved, "Approved"),
                QueueState::Preparing => (S::Approved, "Preparing to merge"),
                QueueState::Prepared => (S::Approved, "Ready to merge"),
                QueueState::Merging => (S::Merging, "Merging"),
                QueueState::Merged => (S::Done, "Merged"),
                QueueState::Closed => (S::Done, "Closed as already fixed"),
                QueueState::HandedOff => (S::Done, "Handed off"),
                QueueState::Parked | QueueState::Failed => (S::Failed, "Failed"),
                QueueState::Cancelled => (S::Cancelled, "Cancelled"),
            };
            let (stage, label) = (stage(&e), display(&e).label);
            assert_eq!((stage, label.as_str()), expected, "state {state}");
        }
    }

    #[test]
    fn each_park_kind_maps_to_a_stage() {
        // Sign-off.
        let mut i = parked(ParkedFrom::Merge);
        i.sign_off = Some(SignOff::Needed);
        assert_eq!(
            shown(&entry(i)),
            (
                QueueStage::NeedsYou,
                DisplayTone::Attention,
                DisplayIcon::Alert,
                "Needs sign-off".into()
            )
        );

        // Waiting behind another item.
        let e = entry(parked(ParkedFrom::Dependency));
        assert_eq!(
            shown(&e),
            (
                QueueStage::Queued,
                DisplayTone::Neutral,
                DisplayIcon::Clock,
                "Waiting on another item".into()
            )
        );

        // Being fixed: no person needed, but still failed.
        let mut i = parked(ParkedFrom::Run);
        i.being_fixed = Some(BeingFixed {
            note: "on it".into(),
            since: t0().to_rfc3339(),
            until: (t0() + chrono::Duration::hours(2)).to_rfc3339(),
        });
        let e = entry(i);
        assert!(!e.needs_person_at(t0()));
        assert_eq!(
            shown(&e),
            (
                QueueStage::Failed,
                DisplayTone::Danger,
                DisplayIcon::Cross,
                "Being fixed".into()
            )
        );

        // Already fixed.
        let mut i = parked(ParkedFrom::Run);
        i.already_fixed = Some(AlreadyFixed {
            run_id: "RUN".into(),
            base: "main".into(),
            fixed_by: None,
            comment_url: None,
        });
        assert_eq!(
            shown(&entry(i)),
            (
                QueueStage::NeedsYou,
                DisplayTone::Attention,
                DisplayIcon::Alert,
                "Found already fixed".into()
            )
        );

        // Not ready.
        let mut i = parked(ParkedFrom::Run);
        i.check = Some(check(CheckState::Held));
        assert_eq!(
            shown(&entry(i)),
            (
                QueueStage::NeedsYou,
                DisplayTone::Attention,
                DisplayIcon::Alert,
                "Not ready".into()
            )
        );

        // Settling: the runner checks it again.
        let mut i = parked(ParkedFrom::Run);
        let mut c = check(CheckState::Held);
        c.settling_until = Some((t0() + chrono::Duration::minutes(5)).to_rfc3339());
        i.check = Some(c);
        assert_eq!(
            shown(&entry(i)),
            (
                QueueStage::Queued,
                DisplayTone::Neutral,
                DisplayIcon::Clock,
                "Checked again soon".into()
            )
        );

        // Held for a person to merge: approved, needs nothing.
        let mut i = parked(ParkedFrom::Merge);
        i.parked_reason = Some(format!("{MERGE_HOLD_PREFIX}release PRs"));
        let e = entry(i);
        assert!(!e.needs_person());
        assert_eq!(
            shown(&e),
            (
                QueueStage::Approved,
                DisplayTone::Success,
                DisplayIcon::Check,
                "Held for a person to merge".into()
            )
        );
    }

    #[test]
    fn a_running_check_a_gate_during_prepare_and_a_slot_wait() {
        let mut i = item(QueueState::Pending);
        let mut c = check(CheckState::Checking);
        c.run_id = Some("CHECKRUN".into());
        i.check = Some(c);
        let e = entry(i);
        assert_eq!(
            shown(&e),
            (
                QueueStage::Checking,
                DisplayTone::Info,
                DisplayIcon::Run,
                "Checking the ticket".into()
            )
        );
        assert_eq!(
            display(&e).detail.as_deref(),
            Some("checking that the ticket is ready (run CHECKRUN)")
        );

        // A gate conductor decides itself, in the ticket run and during prepare.
        let mut i = item(QueueState::Gated);
        i.workflow_run_id = Some("RUN".into());
        assert_eq!(stage(&entry(i.clone())), QueueStage::Running);
        i.prepare_run_id = Some("PREP".into());
        assert_eq!(stage(&entry(i.clone())), QueueStage::Approved);
        // A person gate during prepare needs a person.
        assert_eq!(
            stage(&entry_with_gate(i, Some(gate("PREP")))),
            QueueStage::NeedsYou
        );

        // Waiting for a place in a pool and for the usage limit set the icon.
        let mut e = entry(item(QueueState::Ready));
        e.wait = Some(Wait::Resource(ResourceWait::Slot {
            after_step: "plan".into(),
            pool: "agent".into(),
            step: "plan".into(),
            answered_gate: None,
        }));
        assert_eq!(display(&e).icon, DisplayIcon::Pool);
        e.wait = Some(Wait::Resource(ResourceWait::Usage {
            resets_at: "2026-12-16T15:00:00Z".into(),
        }));
        assert_eq!(display(&e).icon, DisplayIcon::Gauge);
        e.wait = Some(Wait::Resource(ResourceWait::Blocker {
            tickets: vec!["alpha#3".into()],
        }));
        assert_eq!(display(&e).icon, DisplayIcon::Link);
    }

    /// An item in `state` that has had a ticket, a prepare and a merge run.
    fn with_runs(state: QueueState) -> QueueItem {
        let mut i = item(state);
        i.workflow_run_id = Some("TICKET".into());
        i.prepare_run_id = Some("PREP".into());
        i.merge_run_id = Some("MERGE".into());
        i
    }

    #[test]
    fn active_run_id_is_the_run_of_the_phase_the_item_is_in() {
        let active = |i: &QueueItem| i.own_run_id().map(str::to_string);
        let ticket_only = |state| {
            let mut i = item(state);
            i.workflow_run_id = Some("TICKET".into());
            i
        };
        assert_eq!(
            active(&ticket_only(QueueState::Running)),
            Some("TICKET".into())
        );
        // A gate in the ticket run, and one during prepare.
        assert_eq!(
            active(&ticket_only(QueueState::Gated)),
            Some("TICKET".into())
        );
        assert_eq!(active(&with_runs(QueueState::Gated)), Some("PREP".into()));
        assert_eq!(
            active(&with_runs(QueueState::Preparing)),
            Some("PREP".into())
        );
        assert_eq!(
            active(&with_runs(QueueState::Merging)),
            Some("MERGE".into())
        );
        for state in [
            QueueState::Pending,
            QueueState::Ready,
            QueueState::Approved,
            QueueState::Prepared,
            QueueState::Merged,
            QueueState::Closed,
            QueueState::Parked,
            QueueState::Failed,
            QueueState::Cancelled,
        ] {
            assert_eq!(active(&with_runs(state)), None, "{state}");
        }
    }

    #[test]
    fn run_ids_lists_the_ticket_prepare_and_merge_runs_in_order() {
        assert_eq!(
            with_runs(QueueState::Merged).run_ids(),
            ["TICKET", "PREP", "MERGE"]
        );
        let mut i = with_runs(QueueState::Merged);
        i.prepare_run_id = None;
        assert_eq!(i.run_ids(), ["TICKET", "MERGE"]);
        assert!(item(QueueState::Pending).run_ids().is_empty());
    }

    #[test]
    fn a_base_conflict_shows_its_files_and_waits_its_turn() {
        let mut e = entry(item(QueueState::Approved));
        e.wait = Some(Wait::Resource(ResourceWait::BaseConflict {
            files: vec!["a.rs".into(), "b.rs".into()],
        }));
        let d = display(&e);
        assert_eq!(stage(&e), QueueStage::Approved);
        assert_eq!(d.tone, QueueStage::Approved.tone());
        assert_eq!(d.icon, DisplayIcon::Clock);
        assert_eq!(
            d.detail.as_deref(),
            Some("base conflict in a.rs, b.rs: resolved at its turn")
        );
    }

    /// A notice that step `name` is stalled.
    fn stalled(name: &str) -> StepDelay {
        StepDelay {
            level: DelayLevel::Stalled,
            run_id: "RUN".into(),
            workflow: "ticket-to-pr".into(),
            step_id: "s".into(),
            step_name: name.into(),
            started_at: "2026-12-16T11:00:00Z".into(),
            elapsed_ms: 41 * 60_000,
            limit: StepLimit {
                limit_ms: 2_184_000,
                source: LimitSource::Repo,
                p95_ms: Some(1_092_000),
                samples: 46,
                repo: Some(("alpha".into(), 46)),
                min_samples: 20,
                margin: 2.0,
                floored: false,
            },
            last_change: None,
        }
    }

    #[test]
    fn a_step_with_an_external_place_says_what_it_waits_on() {
        for state in [QueueState::Preparing, QueueState::Merging] {
            let plain = entry(item(state));
            let mut e = plain.clone();
            e.waiting_external = Some("wait-for-pr-checks".into());
            let detail = display(&e).detail;
            assert_eq!(
                detail.as_deref(),
                Some("waiting on GitHub: wait-for-pr-checks")
            );
            assert_eq!(shown(&e), shown(&plain), "only the detail changes");
        }

        // A repo's own step: what it waits on isn't known.
        let mut e = entry(item(QueueState::Running));
        e.waiting_external = Some("my-deploy-wait".into());
        let own = "waiting on an outside source: my-deploy-wait";
        assert_eq!(display(&e).detail.as_deref(), Some(own));

        // A stalled step still shows its notice.
        e.delayed_step = Some(stalled("my-deploy-wait"));
        let detail = display(&e).detail.unwrap();
        assert!(detail.starts_with("stalled: "), "{detail}");
    }

    /// Step `name` at work, with progress and its last output when `reported`, and how that shows.
    fn at_work(name: &str, reported: bool) -> (RunningStep, String) {
        let at = "2026-12-23T11:59:48Z";
        let local = crate::usage::parse_time(at)
            .unwrap()
            .with_timezone(&chrono::Local)
            .format("%H:%M:%S");
        let step = RunningStep {
            id: "s".into(),
            run_id: "RUN".into(),
            workflow: "ticket-to-pr".into(),
            repo: None,
            name: name.into(),
            role: "script".into(),
            started_at: "2026-12-23T11:00:00Z".into(),
            child_run_id: None,
            progress: reported.then(|| StepProgress {
                doing: "UI tests".into(),
                done: Some(43),
                total: Some(74),
            }),
            last_output_at: Some(at.into()),
            progress_at: None,
            script_wait: None,
        };
        (step, format!("UI tests · 43 of 74 (last output {local})"))
    }

    #[test]
    fn a_running_scripts_progress_shows_where_the_item_waits_on_nothing() {
        let mut e = entry(item(QueueState::Running));
        let (step, line) = at_work("verify", true);
        e.running_step = Some(step);
        assert_eq!(display(&e).detail, Some(format!("verify: {line}")));
        assert_eq!(shown(&e), shown(&entry(item(QueueState::Running))));

        // A script that reports nothing shows as before.
        e.running_step = Some(at_work("verify", false).0);
        assert_eq!(display(&e).detail, None);
    }

    #[test]
    fn progress_follows_an_external_wait_and_a_delay() {
        let mut e = entry(item(QueueState::Merging));
        let (step, line) = at_work("wait-for-pr-checks", true);
        e.running_step = Some(step);
        e.waiting_external = Some("wait-for-pr-checks".into());
        let external = "waiting on GitHub: wait-for-pr-checks";
        assert_eq!(display(&e).detail, Some(format!("{external}; {line}")));
        // Another step reports the progress: it is named.
        e.running_step = Some(at_work("verify", true).0);
        assert_eq!(
            display(&e).detail,
            Some(format!("{external}; verify: {line}"))
        );

        e.delayed_step = Some(stalled("verify"));
        let notice = format!("stalled: {}", stalled("verify").describe());
        assert_eq!(display(&e).detail, Some(format!("{notice}; {line}")));
        e.delayed_step = Some(stalled("lint"));
        let notice = format!("stalled: {}", stalled("lint").describe());
        assert_eq!(
            display(&e).detail,
            Some(format!("{notice}; verify: {line}"))
        );
    }

    #[test]
    fn a_script_that_waits_shows_what_it_waits_for() {
        let mut e = entry(item(QueueState::Running));
        let (mut step, line) = at_work("verify", true);
        let since = crate::usage::parse_time("2026-12-31T18:02:11Z").unwrap();
        step.script_wait = Some(ScriptWait::Quiet {
            message: "CI checks".into(),
            since_at: since,
            until: None,
        });
        e.running_step = Some(step.clone());
        assert_eq!(
            display(&e).detail,
            Some(format!("verify: {line}; waits quietly for CI checks"))
        );

        // A person's wait is the item's request: its message goes first.
        step.script_wait = Some(ScriptWait::Person {
            message: "Allow access in the dialog on this Mac".into(),
            since_at: since,
        });
        let wait = crate::workflow::PersonScriptWait::of_step(&step).unwrap();
        e.running_step = Some(step);
        e.person_request = Some(crate::queue::person::script_wait_request(&e.item, &wait));
        assert_eq!(
            waits_on(&e).as_deref(),
            Some("a person: Allow access in the dialog on this Mac")
        );
        assert_eq!(stage(&e), QueueStage::NeedsYou);
    }

    #[test]
    fn a_gate_does_not_show_the_progress_of_a_step_beside_it() {
        let mut i = item(QueueState::Gated);
        i.workflow_run_id = Some("RUN".into());
        let mut e = entry_with_gate(i, Some(gate("RUN")));
        let before = display(&e);
        e.running_step = Some(at_work("verify", true).0);
        assert_eq!(display(&e), before);
    }

    #[test]
    fn detail_is_none_where_queue_status_shows_a_dash() {
        assert_eq!(waits_on(&entry(item(QueueState::Pending))), None);
        assert_eq!(display(&entry(item(QueueState::Approved))).detail, None);
        let e = entry(parked(ParkedFrom::Run));
        assert_eq!(display(&e).detail.as_deref(), Some("it broke"));
    }

    /// An approved item that waits for an item ahead whose PR conflicts with its own (#4587) says
    /// so, and a ready one that waits for a merge says what it said before.
    #[test]
    fn an_approved_item_waits_for_the_conflicting_item_ahead() {
        let mut ahead = item(QueueState::Preparing);
        ahead.id = "ahead".into();
        ahead.ticket_source_id = "51".into();
        ahead.pr_number = Some(310);
        let waiting_for = crate::queue::WaitingForMerge::from(&ahead);
        let mut e = entry(item(QueueState::Approved));
        e.waiting_for_merge = Some(waiting_for.clone());
        let text = "waiting for #51 to merge (conflicts with it)";
        assert_eq!(waits_on_at(&e, t0()).as_deref(), Some(text));
        assert_eq!(display(&e).detail.as_deref(), Some(text));

        let mut ready = entry(item(QueueState::Ready));
        ready.waiting_for_merge = Some(waiting_for);
        let text = waits_on_at(&ready, t0());
        assert_eq!(text.as_deref(), Some("waiting for #51 to merge"));
    }

    /// A `ready` item that continues its run says so while it waits, whatever for, and its stage,
    /// tone, icon and detail follow the wait as for one that never ran. One that starts over
    /// starts from the beginning (#4792).
    #[test]
    fn a_ready_item_that_continues_its_run_is_ready_to_continue() {
        use crate::queue::retry::apply_action;
        use crate::queue::RetryAction;

        let mut stopped = item(QueueState::Parked);
        stopped.workflow_run_id = Some("RUN".into());
        stopped.worktree_id = Some("W".into());
        let retried = |action: RetryAction, step: Option<&str>| {
            let mut i = stopped.clone();
            apply_action(&mut i, action, step);
            // The runner makes a `pending` item `ready` once nothing holds it.
            i.state = QueueState::Ready;
            i
        };
        let resumed = retried(RetryAction::Resume, None);
        let from_step = retried(RetryAction::Resume, Some("verify"));
        let started_over = retried(RetryAction::StartOver, None);
        assert!(resumed.continues_run() && from_step.continues_run());
        assert!(!started_over.continues_run());
        assert!(!item(QueueState::Ready).continues_run());

        let waits = [
            None,
            Some(Wait::Resource(ResourceWait::Slot {
                after_step: "plan".into(),
                pool: "agent".into(),
                step: "plan".into(),
                answered_gate: None,
            })),
            Some(Wait::Resource(ResourceWait::Usage {
                resets_at: "2026-12-16T15:00:00Z".into(),
            })),
        ];
        for wait in waits {
            let with_wait = |i: &QueueItem| {
                let mut e = entry(i.clone());
                e.wait = wait.clone();
                e
            };
            let never_ran = with_wait(&item(QueueState::Ready));
            let start = display_at(&never_ran, t0());
            assert_eq!(start.label, "Ready to start", "{wait:?}");
            let over = with_wait(&started_over);
            assert_eq!(display_at(&over, t0()), start, "{wait:?}");
            for i in [&resumed, &from_step] {
                let e = with_wait(i);
                let shown = display_at(&e, t0());
                // A `--from-step` resume names its step as its detail, as before.
                let detail = match &e.item.resume_from_step {
                    Some(step) => Some(format!("resume from step {step}")),
                    None => start.detail.clone(),
                };
                let want = QueueDisplay {
                    label: "Ready to continue".into(),
                    detail,
                    ..start.clone()
                };
                assert_eq!(shown, want, "{wait:?}");
                assert_eq!(stage_at(&e, t0()), stage_at(&never_ran, t0()), "{wait:?}");
                assert_eq!(stage_at(&e, t0()), QueueStage::Queued, "{wait:?}");
            }
        }
    }
}
