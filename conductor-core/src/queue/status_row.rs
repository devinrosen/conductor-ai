//! What the text forms of `conductor queue status` print for one item (#4809).
//!
//! A [`StatusRow`] comes from an item read here ([`StatusRow::of_entry`]), or from the JSON of an
//! item of another server's queue ([`StatusRow::of_detail`]), whose queue this machine has not.
//! Both fill the same [`Facts`], and the rules that turn them into a row are the ones the rest of
//! the queue uses, so the two can't say different things about the same item.
//!
//! The other server can be older or newer than this build: in its JSON every field may be absent,
//! and a state this build doesn't know is shown as it is.

use chrono::{DateTime, Utc};
use serde_json::Value;

use super::item_wait::{is_run_paused, under_way_by};
use super::parking::{is_merge_hold, park_kind_at, ParkFacts};
use super::pause::QueuePause;
use super::readiness::{run_lag, shown_word, StatusEntry};
use super::status_view::{one_line, BriefItem, BRIEF_REASON_MAX_CHARS};
use super::{
    check, sent_back_line, BeingFixed, CheckState, NeedsPerson, ParkKind, QueueState,
    QueueStatusItem,
};
use crate::waits::PersonRequest;
use crate::workflow::WorkflowRunStatus;

/// How the state of a row should look. Each client picks its own colors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowTone {
    /// It failed or needs a sign-off.
    Attention,
    /// A person has to answer something.
    WaitingForPerson,
    /// Something of it is in progress.
    Active,
    /// Its turn comes by itself.
    Plain,
    /// Nothing to look at now.
    Muted,
}

/// One item as the text forms of `queue status` show it.
#[derive(Debug, Clone, PartialEq)]
pub struct StatusRow {
    pub position: i64,
    pub title: String,
    pub tone: RowTone,
    /// The run of the RUN column, whole.
    pub run: Option<String>,
    /// What the WAITS ON column says; `None` where it shows `-`.
    pub waits_on: Option<String>,
    /// The warnings about the ticket's blockers.
    pub blocker_warnings: Vec<String>,
    /// The signs that an agent step is stuck; none for a finished item.
    pub stuck_signs: Vec<String>,
    /// The milestone the ticket moved to while queued.
    pub milestone_mismatch: Option<String>,
    /// Why an unfinished item is prepared again.
    pub sent_back: Option<String>,
    /// The questions of a ticket its check held as not ready.
    pub questions: Option<String>,
    /// Merged, closed, handed off or cancelled.
    pub finished: bool,
    /// Something of it is under way, which makes the queue's `in_flight` true.
    pub under_way: bool,
    /// The brief form. Its ticket, state, base branch and PR are the table's too.
    pub brief: BriefItem,
}

/// What a row is made of, whichever source it has.
struct Facts<'a> {
    position: i64,
    label: String,
    title: &'a str,
    base_branch: &'a str,
    /// The stored state's word, also of one this build doesn't know (`state` is then `None`).
    state_word: &'a str,
    state: Option<QueueState>,
    park: Option<ParkKind>,
    at_gate: bool,
    for_slot: bool,
    /// Why it needs a person, for the tone.
    reason: Option<NeedsPerson>,
    needs_person: bool,
    /// Its run did something the state doesn't show yet.
    lags: bool,
    workflow_run: Option<&'a str>,
    prepare_run: Option<&'a str>,
    merge_run: Option<&'a str>,
    active_run: Option<&'a str>,
    pr: Option<i64>,
    /// The step at work and when it started, else the gate it waits at and since when.
    step: Option<(&'a str, Option<&'a str>)>,
    gate_prompt: Option<&'a str>,
    parked_reason: Option<&'a str>,
    asks: Option<&'a str>,
    waits_on: Option<&'a str>,
    cost_usd: Option<f64>,
    blocker_warnings: Vec<String>,
    stuck_signs: Vec<String>,
    milestone_mismatch: Option<&'a str>,
    sent_back: Option<String>,
    questions: Option<&'a str>,
    start_held: bool,
    checking: bool,
    may_finish: bool,
    run_paused: bool,
}

impl StatusRow {
    /// The row of `e` at `now`, `pause` being the queue pause in force.
    pub fn of_entry(e: &StatusEntry, pause: Option<&QueuePause>, now: DateTime<Utc>) -> Self {
        let item = &e.item;
        let full = QueueStatusItem::from(e);
        let step = match (&full.running_step, &full.waiting_gate) {
            (Some(running), _) => Some((
                running.step_name.as_str(),
                Some(running.started_at.as_str()),
            )),
            (None, Some(gate)) => Some((gate.step_name.as_str(), gate.waiting_since.as_deref())),
            (None, None) => None,
        };
        Facts {
            position: item.position,
            label: item.label(),
            title: &item.ticket_title,
            base_branch: &item.base_branch,
            state_word: item.state.as_str(),
            state: Some(item.state),
            park: park_kind_at(item, now),
            at_gate: e.waiting_gate.is_some(),
            for_slot: e.waiting_for_slot.is_some(),
            reason: e.needs_person_reason(),
            needs_person: full.needs_person,
            lags: e.run_lag().is_some(),
            workflow_run: item.workflow_run_id.as_deref(),
            prepare_run: item.prepare_run_id.as_deref(),
            merge_run: item.merge_run_id.as_deref(),
            active_run: full.active_run_id.as_deref(),
            pr: item.pr_number,
            step,
            gate_prompt: full.waiting_gate.as_ref().and_then(|g| g.prompt.as_deref()),
            parked_reason: item.parked_reason.as_deref(),
            asks: full.person_request.as_ref().map(|r| r.asks.as_str()),
            waits_on: full.display.detail.as_deref(),
            cost_usd: full.cost_usd,
            blocker_warnings: e.blocker_warnings.clone(),
            stuck_signs: e.stuck_signs.iter().map(|s| s.describe()).collect(),
            milestone_mismatch: item.milestone_mismatch.as_deref(),
            sent_back: item.sent_back_text(),
            questions: item.check.as_ref().and_then(|c| c.questions.as_deref()),
            start_held: !item.start_holds.is_empty(),
            checking: check::is_checking(item),
            may_finish: item.may_finish(),
            run_paused: is_run_paused(e),
        }
        .row(pause, now)
    }

    /// The row of an item of another server at `now`, from `detail`, the item's JSON as `queue
    /// status --json` prints it. `pause` is that server's queue pause.
    ///
    /// A `prepared` item whose merge hold just ended counts as under way until that server's
    /// runner parks it: the JSON doesn't say that a hold ended.
    pub fn of_detail(detail: &Value, pause: Option<&QueuePause>, now: DateTime<Utc>) -> Self {
        let text = |key: &str| detail[key].as_str();
        let state_word = text("state").unwrap_or("unknown");
        let state: Option<QueueState> = state_word.parse().ok();
        let check = &detail["check"];
        let gate = &detail["waiting_gate"];
        let running = &detail["running_step"];
        let resource = detail["wait"]["resource"]["kind"].as_str();
        let set = |key: &str| !detail[key].is_null();
        let listed = |key: &str| {
            detail[key]
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or_default()
        };

        let (at_gate, for_slot) = (set("waiting_gate"), set("waiting_for_slot"));
        let start_held = !listed("start_holds").is_empty();
        let checking = check["state"] == CheckState::Checking.as_str();
        let being_fixed = detail["being_fixed"]["until"]
            .as_str()
            .is_some_and(|until| {
                let mark = BeingFixed {
                    note: String::new(),
                    since: String::new(),
                    until: until.to_string(),
                };
                mark.counts_at(now)
            });
        let park = state.and_then(|state| {
            ParkFacts {
                state,
                sign_off: text("sign_off").and_then(|s| s.parse().ok()),
                parked_from: text("parked_from").and_then(|s| s.parse().ok()),
                check_held: check["state"] == CheckState::Held.as_str(),
                settling: !check["settling_until"].is_null(),
                start_held,
                already_fixed: set("already_fixed"),
                merge_hold: text("parked_reason").is_some_and(is_merge_hold),
                being_fixed,
                transient_retry: resource == Some("transient_retry"),
            }
            .kind()
        });
        let needs_person = detail["needs_person"] == true;
        let reason = match serde_json::from_value::<PersonRequest>(detail["person_request"].clone())
        {
            Ok(request) => NeedsPerson::of_request(&request, at_gate, now),
            // A request this build can't read: the other server says whether a person has to act.
            Err(_) => needs_person.then_some(NeedsPerson::Gate),
        };
        let run_status: Option<WorkflowRunStatus> = text("run_status").and_then(|s| s.parse().ok());
        let lags = state
            .and_then(|state| run_lag(state, run_status.as_ref(), at_gate || for_slot))
            .is_some();
        let step = match (running["step_name"].as_str(), gate["step_name"].as_str()) {
            (Some(name), _) => Some((name, running["started_at"].as_str())),
            (None, Some(name)) => Some((name, gate["waiting_since"].as_str())),
            (None, None) => None,
        };
        let send_backs = listed("send_backs");
        let sent_back = send_backs.last().map(|last| {
            let part = |key: &str| last[key].as_str().unwrap_or("?");
            sent_back_line(send_backs.len(), part("to"), part("at"), part("text"))
        });
        Facts {
            position: detail["position"].as_i64().unwrap_or_default(),
            label: format!(
                "{}#{}",
                text("repo").unwrap_or_default(),
                text("ticket").unwrap_or_default()
            ),
            title: text("title").unwrap_or_default(),
            base_branch: text("base_branch").unwrap_or_default(),
            state_word,
            state,
            park,
            at_gate,
            for_slot,
            reason,
            needs_person,
            lags,
            workflow_run: text("workflow_run_id"),
            prepare_run: text("prepare_run_id"),
            merge_run: text("merge_run_id"),
            active_run: text("active_run_id"),
            pr: detail["pr_number"].as_i64(),
            step,
            gate_prompt: gate["prompt"].as_str(),
            parked_reason: text("parked_reason"),
            asks: detail["person_request"]["asks"].as_str(),
            waits_on: detail["display"]["detail"].as_str(),
            cost_usd: detail["cost_usd"].as_f64(),
            blocker_warnings: listed("blocker_warnings")
                .iter()
                .filter_map(|w| w.as_str().map(str::to_string))
                .collect(),
            stuck_signs: listed("stuck_signs")
                .iter()
                .map(|sign| {
                    let part = |key: &str| sign[key].as_str().unwrap_or("?");
                    format!("{}: {}", part("step_name"), part("detail"))
                })
                .collect(),
            milestone_mismatch: text("milestone_mismatch"),
            sent_back,
            questions: check["questions"].as_str(),
            start_held,
            checking: checking && !state.is_some_and(QueueState::is_finished),
            may_finish: detail["waiting_after"]["hold"] != true,
            run_paused: resource == Some("paused"),
        }
        .row(pause, now)
    }
}

impl Facts<'_> {
    fn row(self, pause: Option<&QueuePause>, now: DateTime<Utc>) -> StatusRow {
        let shown = match self.state {
            Some(state) => shown_word(state, self.at_gate, self.for_slot, self.park),
            None => self.state_word,
        };
        let finished = self.state.is_some_and(QueueState::is_finished);
        let under_way = !self.run_paused
            && self.state.is_some_and(|state| {
                under_way_by(state, self.checking, self.may_finish, &self.label, pause)
            });
        let not_ready = shown == ParkKind::NotReady.as_str() && !self.start_held;
        StatusRow {
            position: self.position,
            title: self.title.to_string(),
            tone: self.tone(shown),
            run: self.shown_run().map(str::to_string),
            waits_on: self.waits_on.map(str::to_string),
            finished,
            under_way,
            milestone_mismatch: self.milestone_mismatch.map(str::to_string),
            questions: self.questions.filter(|_| not_ready).map(str::to_string),
            brief: self.brief(shown, now),
            blocker_warnings: self.blocker_warnings,
            stuck_signs: if finished {
                Vec::new()
            } else {
                self.stuck_signs
            },
            sent_back: self.sent_back.filter(|_| !finished),
        }
    }

    /// The run of the RUN column: a merging item's merge run, and a preparing one's (or one's
    /// gated during prepare) `prepare-merge` run (#4217), not the ticket run it came from.
    fn shown_run(&self) -> Option<&str> {
        let own = match self.state {
            Some(QueueState::Merging) => self.merge_run,
            Some(QueueState::Preparing | QueueState::Gated) => self.prepare_run,
            _ => None,
        };
        own.or(self.workflow_run)
    }

    /// The tone of the item, whose state shows as `shown`.
    fn tone(&self, shown: &str) -> RowTone {
        // It follows `needs_person` first (#3867), which follows the item's person request
        // (#3924): an open person gate or an already-fixed item to confirm waits for a person, a
        // failure or a sign-off asks for attention. Anything else only waits or is in progress.
        if let Some(reason) = self.reason {
            return match reason {
                NeedsPerson::Gate
                | NeedsPerson::AlreadyFixed
                | NeedsPerson::NotReady
                | NeedsPerson::ScriptWait => RowTone::WaitingForPerson,
                NeedsPerson::Failure | NeedsPerson::SignOff => RowTone::Attention,
            };
        }
        // Also a `gated` item whose answered gate waits for a free slot, until the runner's next
        // poll makes it `running` (#4226).
        if shown == QueueState::Ready.as_str() {
            return RowTone::Plain;
        }
        // Its run ended or went on: nothing is in progress until the runner catches up (#3951).
        if self.lags {
            return RowTone::Muted;
        }
        match self.state {
            // A prepared PR waits for its turn in the merge lane, as an approved one waits to
            // prepare (#4217).
            Some(QueueState::Approved | QueueState::Prepared | QueueState::Ready) => RowTone::Plain,
            // A gate conductor decides itself (`pr_checks`, `quality_gate`): it is working on it.
            Some(
                QueueState::Gated
                | QueueState::Preparing
                | QueueState::Merging
                | QueueState::Running,
            ) => RowTone::Active,
            Some(
                QueueState::Parked
                | QueueState::Failed
                | QueueState::Pending
                | QueueState::Merged
                | QueueState::Closed
                | QueueState::HandedOff
                | QueueState::Cancelled,
            )
            | None => RowTone::Muted,
        }
    }

    /// The brief form of the item, whose state shows as `shown`.
    fn brief(&self, shown: &str, now: DateTime<Utc>) -> BriefItem {
        let step_secs = self
            .step
            .and_then(|(_, since)| since)
            .and_then(|since| crate::waits::waited_for(since, now))
            .map(|waited| waited.num_seconds());
        let parked = matches!(self.state, Some(QueueState::Parked | QueueState::Failed));
        let set = |text: &&str| !text.trim().is_empty();
        let reason = self
            .gate_prompt
            .filter(set)
            .or(self.parked_reason.filter(|_| parked).filter(set))
            .or(self.asks.filter(set))
            .or(self.waits_on)
            .map(|text| one_line(text, BRIEF_REASON_MAX_CHARS))
            .filter(|text| !text.is_empty());
        BriefItem {
            ticket: self.label.clone(),
            state: shown.to_string(),
            base_branch: self.base_branch.to_string(),
            pr: self.pr,
            run_id: self.active_run.or(self.workflow_run).map(str::to_string),
            step: self.step.map(|(name, _)| name.to_string()),
            step_secs,
            needs_person: self.needs_person,
            reason,
            cost_usd: self.cost_usd,
        }
    }
}

#[cfg(test)]
mod tests;
