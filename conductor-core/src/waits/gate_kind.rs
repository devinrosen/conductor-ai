//! The one mapping from a waiting gate to what it waits on.
//!
//! The mapping reads the workflow name, the gate type, the gate step's name and the step
//! before it, and for `verify-and-merge` and `prepare-merge` the `merge-gate` step's structured
//! output. It never reads the prompt text.

use std::collections::BTreeSet;

use rusqlite::Connection;

use crate::error::Result;
use crate::workflow::helpers::gate_type_or_name;
use crate::workflow::manager::wait::{preceding_step_output, PrecedingOutput};
use crate::workflow::{GateType, WorkflowRunStep};

use super::types::{PersonRequestKind, ResourceWait};
use crate::queue::watch::GateKind;

/// `.conductor/workflows/ticket-to-pr.wf`: its plan gate follows `show-plan-decisions`.
const TICKET_TO_PR: &str = "ticket-to-pr";
/// `.conductor/workflows/iterate-pr.wf`: `human_approval` is the review stop,
/// `human_review` the pushback gate.
const ITERATE_PR: &str = "iterate-pr";
/// `.conductor/workflows/quick-fix-pr.wf`: `human_review` is the pushback gate.
const QUICK_FIX_PR: &str = "quick-fix-pr";
/// `.conductor/workflows/release.wf`.
const RELEASE: &str = "release";
/// `.conductor/workflows/verify-and-merge.wf`: its gate follows `merge-gate` (before 2.0.0).
const VERIFY_AND_MERGE: &str = "verify-and-merge";
/// `.conductor/workflows/prepare-merge.wf`: verify-and-merge's first part since 2.0.0 (#4216),
/// so the merge's gate waits in a run of it, after `merge-gate`.
const PREPARE_MERGE: &str = "prepare-merge";
/// The script step before ticket workflows' plan gate (`.conductor/scripts/show-plan-decisions.sh`).
const SHOW_PLAN_DECISIONS_STEP: &str = "show-plan-decisions";
/// The script step before verify-and-merge's gate (`.conductor/scripts/merge-gate.sh`), which
/// writes `asked_sign_off`, `shown_criteria`, `asked_findings` and `asked_needs_person`.
const MERGE_GATE_STEP: &str = "merge-gate";

/// What the mapping reads about a waiting gate. Plain values, so tests can build them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GateFacts<'a> {
    pub workflow_name: &'a str,
    /// The gate type, e.g. `human_review` or `pr_checks`.
    pub gate_type: &'a str,
    /// The gate step's name.
    pub step_name: &'a str,
    /// The name of the step just before the gate.
    pub preceding_step: Option<&'a str>,
    /// merge-gate's `asked_sign_off`.
    pub asked_sign_off: Option<bool>,
    /// How many criteria merge-gate's prompt lists.
    pub shown_criteria: Option<usize>,
    /// How many removed or flipped test findings merge-gate's prompt lists (#4301).
    pub asked_findings: Option<usize>,
    /// How many findings it lists that a person accepted before their code changed (#4520).
    pub asked_accepted: Option<usize>,
    /// How many entries an agent says need a person merge-gate's prompt lists (#4785).
    pub asked_needs_person: Option<usize>,
}

/// What a waiting gate waits on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GateWait {
    Person(PersonRequestKind),
    Resource(ResourceWait),
}

/// Map a waiting gate to what it waits on. Anything the mapping doesn't know is
/// [`PersonRequestKind::Gate`]; it never fails.
pub fn classify_gate(f: &GateFacts) -> GateWait {
    let gate_type = GateType::from(f.gate_type);
    if matches!(
        gate_type,
        GateType::PrChecks | GateType::PrApproval | GateType::QualityGate
    ) {
        return GateWait::Resource(ResourceWait::PrChecks);
    }
    let person = GateWait::Person;
    if f.preceding_step == Some(SHOW_PLAN_DECISIONS_STEP)
        || (f.workflow_name == TICKET_TO_PR && gate_type == GateType::HumanReview)
    {
        return person(PersonRequestKind::PlanDecisions);
    }
    match (f.workflow_name, &gate_type) {
        (ITERATE_PR, GateType::HumanApproval) => person(PersonRequestKind::ReviewStopped),
        (ITERATE_PR | QUICK_FIX_PR, GateType::HumanReview) => {
            person(PersonRequestKind::ReviewPushback)
        }
        (RELEASE, _) => person(PersonRequestKind::Release),
        (VERIFY_AND_MERGE | PREPARE_MERGE, _) => person(merge_kind(f)),
        _ => person(PersonRequestKind::Gate),
    }
}

/// verify-and-merge's gate (in prepare-merge since 2.0.0), from merge-gate's output. Unclear facts
/// give `Gate`, and so does a gate that asks only about findings (#4301, #4520) or about entries
/// an agent says need a person (#4785): `MergeConfirm` would say that the run was started to ask
/// first.
fn merge_kind(f: &GateFacts) -> PersonRequestKind {
    if f.preceding_step != Some(MERGE_GATE_STEP) {
        return PersonRequestKind::Gate;
    }
    let count = |n: usize| u32::try_from(n).unwrap_or(u32::MAX);
    match (f.asked_sign_off, f.shown_criteria) {
        (Some(true), n) => PersonRequestKind::MergeSignOff {
            criteria_count: count(n.unwrap_or(0)),
        },
        (Some(false), Some(0))
            if f.asked_findings.unwrap_or(0) > 0
                || f.asked_accepted.unwrap_or(0) > 0
                || f.asked_needs_person.unwrap_or(0) > 0 =>
        {
            PersonRequestKind::Gate
        }
        (Some(false), Some(0)) => PersonRequestKind::MergeConfirm,
        (Some(false), Some(n)) => PersonRequestKind::MergeCheck {
            criteria_count: count(n),
        },
        _ => PersonRequestKind::Gate,
    }
}

/// Map the waiting gate `step` of a run of `workflow_name`, reading the step before it.
pub fn classify_waiting_gate(
    conn: &Connection,
    step: &WorkflowRunStep,
    workflow_name: &str,
) -> Result<GateWait> {
    let preceding = preceding_step_output(conn, step)?;
    Ok(classify_with_preceding(step, workflow_name, &preceding))
}

/// The person request kind of the waiting gate `step` in a run of `workflow_name`, or `None`
/// for one that waits on a resource. A classification that fails is logged and gives
/// [`PersonRequestKind::Gate`], so one broken gate can't silence the rest. Notify, the web's
/// gate events and [`super::GateSource`] all classify a gate through it.
pub fn person_kind_of_gate(
    conn: &Connection,
    step: &WorkflowRunStep,
    workflow_name: &str,
) -> Option<PersonRequestKind> {
    match classify_waiting_gate(conn, step, workflow_name) {
        Ok(GateWait::Person(kind)) => Some(kind),
        Ok(GateWait::Resource(_)) => None,
        Err(e) => {
            tracing::warn!("classifying gate {} failed: {e}", step.id);
            Some(PersonRequestKind::Gate)
        }
    }
}

/// Map a waiting gate `step` given the output of the step before it, which the caller has
/// already read with `preceding_step_output`.
pub(crate) fn classify_with_preceding(
    step: &WorkflowRunStep,
    workflow_name: &str,
    preceding: &PrecedingOutput,
) -> GateWait {
    classify_gate(&GateFacts {
        workflow_name,
        gate_type: gate_type_or_name(step),
        step_name: &step.step_name,
        preceding_step: preceding.step_name.as_deref(),
        asked_sign_off: preceding.asked_sign_off,
        shown_criteria: preceding.shown_criteria,
        asked_findings: preceding.asked_findings,
        asked_accepted: preceding.asked_accepted,
        asked_needs_person: preceding.asked_needs_person,
    })
}

/// Why only a person answers a gate, whatever the watch mode and the policy say.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PersonGate {
    /// It has this many criteria only a person can check.
    Criteria(usize),
    /// It has this many entries an agent says need a person (#4785).
    NeedsPerson(usize),
    /// It only asks for a confirmation.
    ConfirmationOnly,
    /// It is a release's gate.
    Release,
    /// Its kind isn't one a watch mode names.
    OtherKind,
    /// Its kind can't be told from what the step before it wrote.
    Unreadable,
}

impl PersonGate {
    /// Why, in words: "it has 1 criterion only a person can check".
    pub fn phrase(self) -> String {
        match self {
            PersonGate::Criteria(1) => "it has 1 criterion only a person can check".to_string(),
            PersonGate::Criteria(n) => format!("it has {n} criteria only a person can check"),
            PersonGate::NeedsPerson(1) => "it has 1 entry an agent says needs a person".to_string(),
            PersonGate::NeedsPerson(n) => format!("it has {n} entries an agent says need a person"),
            PersonGate::ConfirmationOnly => "it only asks for a confirmation".to_string(),
            PersonGate::Release => "it is a release's gate".to_string(),
            PersonGate::OtherKind => {
                "its kind isn't plan, review_stop, pipeline or removed_tests".to_string()
            }
            PersonGate::Unreadable => "its kind can't be told".to_string(),
        }
    }
}

/// What a waiting gate asks of whoever answers it: the kinds of answer a watch mode names, and,
/// for a gate only a person answers, why. A gate with a criterion for a person still lists the
/// kinds it asks for beside it (#4514).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GateAsk {
    pub kinds: BTreeSet<GateKind>,
    pub persons: Option<PersonGate>,
}

impl GateAsk {
    /// An ask an agent may answer when a mode and the policy allow `kinds`.
    pub fn of(kinds: impl IntoIterator<Item = GateKind>) -> Self {
        GateAsk {
            kinds: kinds.into_iter().collect(),
            persons: None,
        }
    }

    /// A gate only a person answers, for the reason `why`.
    pub fn persons(why: PersonGate) -> Self {
        GateAsk {
            kinds: BTreeSet::new(),
            persons: Some(why),
        }
    }

    /// Whether only a person answers it.
    pub fn is_persons(&self) -> bool {
        self.persons.is_some() || self.kinds.is_empty()
    }

    /// The reasons an agent's answer has to give: `None` for a gate only a person answers.
    pub fn reasons(&self) -> Option<BTreeSet<GateKind>> {
        (!self.is_persons()).then(|| self.kinds.clone())
    }
}

/// What the waiting gate `step` of a run of `workflow_name` asks ([`ask_of`]), reading the step
/// before it. A gate only a person answers asks for no reasons an agent may give: a release's,
/// one with a criterion only a person can check, one that only asks for a confirmation, one of a
/// kind not listed, and one whose kind can't be told (#3999).
pub fn gate_ask(conn: &Connection, step: &WorkflowRunStep, workflow_name: &str) -> Result<GateAsk> {
    let preceding = preceding_step_output(conn, step)?;
    Ok(ask_with_preceding(step, workflow_name, &preceding))
}

/// [`gate_ask`] given the output of the step before the gate, which the caller has read already
/// with `preceding_step_output` or `preceding_step_outputs`.
pub(crate) fn ask_with_preceding(
    step: &WorkflowRunStep,
    workflow_name: &str,
    preceding: &PrecedingOutput,
) -> GateAsk {
    let facts = GateFacts {
        workflow_name,
        gate_type: gate_type_or_name(step),
        step_name: &step.step_name,
        preceding_step: preceding.step_name.as_deref(),
        asked_sign_off: preceding.asked_sign_off,
        shown_criteria: preceding.shown_criteria,
        asked_findings: preceding.asked_findings,
        asked_accepted: preceding.asked_accepted,
        asked_needs_person: preceding.asked_needs_person,
    };
    ask_of(&facts, preceding.review_stop_reason.as_deref())
}

/// The reasons an agent's answer to the gate has to give, from the facts and review-stop's
/// `review_stop_reason`: `None` for a gate only a person answers.
#[cfg(test)]
pub(crate) fn reasons_of(
    f: &GateFacts,
    review_stop_reason: Option<&str>,
) -> Option<BTreeSet<GateKind>> {
    ask_of(f, review_stop_reason).reasons()
}

/// What a gate asks, from the facts and review-stop's `review_stop_reason`.
pub fn ask_of(f: &GateFacts, review_stop_reason: Option<&str>) -> GateAsk {
    let kind = match classify_gate(f) {
        GateWait::Resource(_) => return GateAsk::persons(PersonGate::OtherKind),
        GateWait::Person(kind) => kind,
    };
    let mut kinds = BTreeSet::new();
    match kind {
        PersonRequestKind::PlanDecisions => {
            kinds.insert(GateKind::Plan);
        }
        PersonRequestKind::ReviewStopped => {
            kinds.insert(GateKind::ReviewStop);
            let sign_off = review_stop_reason
                .is_some_and(|reason| reason.split('+').any(|r| r.trim() == "sign_off"));
            if sign_off {
                kinds.insert(GateKind::RemovedTests);
            }
        }
        PersonRequestKind::ReviewPushback => {
            kinds.insert(GateKind::ReviewStop);
        }
        PersonRequestKind::Release => return GateAsk::persons(PersonGate::Release),
        _ if matches!(f.workflow_name, VERIFY_AND_MERGE | PREPARE_MERGE)
            && f.preceding_step == Some(MERGE_GATE_STEP) =>
        {
            if f.asked_sign_off == Some(true) {
                kinds.insert(GateKind::Pipeline);
            }
            if f.asked_findings.unwrap_or(0) > 0 {
                kinds.insert(GateKind::RemovedTests);
            }
            if f.asked_accepted.unwrap_or(0) > 0 {
                kinds.insert(GateKind::ReviewStop);
            }
            let entries = f.asked_needs_person.unwrap_or(0);
            let persons = match (f.shown_criteria.unwrap_or(0), f.asked_sign_off) {
                (n, _) if n > 0 => Some(PersonGate::Criteria(n)),
                _ if entries > 0 => Some(PersonGate::NeedsPerson(entries)),
                (_, None) => Some(PersonGate::Unreadable),
                _ if kinds.is_empty() => Some(PersonGate::ConfirmationOnly),
                _ => None,
            };
            return GateAsk { kinds, persons };
        }
        _ if matches!(f.workflow_name, VERIFY_AND_MERGE | PREPARE_MERGE) => {
            return GateAsk::persons(PersonGate::Unreadable)
        }
        _ => return GateAsk::persons(PersonGate::OtherKind),
    }
    GateAsk::of(kinds)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::named_params;

    fn reasons(f: &GateFacts, stop: Option<&str>) -> Option<Vec<GateKind>> {
        reasons_of(f, stop).map(|r| r.into_iter().collect())
    }

    #[test]
    fn each_gate_kind_is_told_from_its_gate() {
        use GateKind::*;
        assert_eq!(
            reasons(&facts(TICKET_TO_PR, "human_review"), None),
            Some(vec![Plan])
        );
        let stop = facts(ITERATE_PR, "human_approval");
        assert_eq!(reasons(&stop, Some("repeat")), Some(vec![ReviewStop]));
        assert_eq!(reasons(&stop, None), Some(vec![ReviewStop]));
        assert_eq!(
            reasons(&stop, Some("sign_off+cap")),
            Some(vec![ReviewStop, RemovedTests]),
            "a stop that asks for a sign-off asks about removed tests too"
        );
        assert_eq!(
            reasons(&facts(ITERATE_PR, "human_review"), None),
            Some(vec![ReviewStop])
        );
        assert_eq!(
            reasons(&merge(Some(true), Some(0)), None),
            Some(vec![Pipeline])
        );
        let findings = GateFacts {
            asked_findings: Some(2),
            ..merge(Some(false), Some(0))
        };
        assert_eq!(reasons(&findings, None), Some(vec![RemovedTests]));
        let both = GateFacts {
            asked_findings: Some(1),
            ..merge(Some(true), Some(0))
        };
        assert_eq!(reasons(&both, None), Some(vec![Pipeline, RemovedTests]));
        let accepted = GateFacts {
            asked_findings: Some(0),
            asked_accepted: Some(1),
            ..merge(Some(false), Some(0))
        };
        assert_eq!(
            reasons(&accepted, None),
            Some(vec![ReviewStop]),
            "accepting a review finding is no answer about tests"
        );
        assert_eq!(merge_kind(&accepted), PersonRequestKind::Gate);
    }

    #[test]
    fn a_gate_only_a_person_answers_has_no_reasons() {
        // A criterion only a person can check, also beside a sign-off.
        assert_eq!(reasons(&merge(Some(false), Some(2)), None), None);
        assert_eq!(reasons(&merge(Some(true), Some(1)), None), None);
        // A gate that only asks for a confirmation.
        assert_eq!(reasons(&merge(Some(false), Some(0)), None), None);
        // A merge gate whose facts can't be read.
        assert_eq!(reasons(&merge(None, None), None), None);
        assert_eq!(
            reasons(&facts(VERIFY_AND_MERGE, "human_review"), None),
            None
        );
        // A release's gate, an unknown workflow's, and a gate that waits on GitHub.
        assert_eq!(reasons(&facts(RELEASE, "human_approval"), None), None);
        assert_eq!(reasons(&facts("label-ticket", "human_review"), None), None);
        assert_eq!(reasons(&facts(TICKET_TO_PR, "pr_checks"), None), None);
    }

    #[test]
    fn a_persons_gate_keeps_what_it_asks_and_why() {
        use GateKind::*;
        let ask = ask_of(&merge(Some(true), Some(1)), None);
        assert_eq!(ask.kinds.into_iter().collect::<Vec<_>>(), vec![Pipeline]);
        assert_eq!(ask.persons, Some(PersonGate::Criteria(1)));
        let both = GateFacts {
            asked_findings: Some(1),
            ..merge(Some(true), Some(2))
        };
        let ask = ask_of(&both, None);
        assert_eq!(
            ask.kinds.into_iter().collect::<Vec<_>>(),
            vec![Pipeline, RemovedTests]
        );
        assert_eq!(ask.persons, Some(PersonGate::Criteria(2)));
        assert_eq!(
            ask_of(&merge(Some(false), Some(0)), None).persons,
            Some(PersonGate::ConfirmationOnly)
        );
        assert_eq!(
            ask_of(&merge(None, None), None).persons,
            Some(PersonGate::Unreadable)
        );
        assert_eq!(
            ask_of(&facts(RELEASE, "human_approval"), None).persons,
            Some(PersonGate::Release)
        );
        assert_eq!(
            ask_of(&facts("label-ticket", "human_review"), None).persons,
            Some(PersonGate::OtherKind)
        );
        let plan = ask_of(&facts(TICKET_TO_PR, "human_review"), None);
        assert_eq!(plan, GateAsk::of([Plan]));
        assert!(PersonGate::Criteria(1)
            .phrase()
            .contains("1 criterion only a person can check"));
    }

    /// An entry an agent says needs a person makes the gate a person's, also beside kinds an
    /// agent may answer, and a criterion for a person is named first (#4785).
    #[test]
    fn an_entry_an_agent_says_needs_a_person_makes_the_gate_a_persons() {
        use GateKind::*;
        let entry = GateFacts {
            asked_needs_person: Some(1),
            ..merge(Some(false), Some(0))
        };
        let ask = ask_of(&entry, None);
        assert_eq!(ask.persons, Some(PersonGate::NeedsPerson(1)));
        assert!(ask.kinds.is_empty());
        assert_eq!(reasons(&entry, None), None);
        assert_eq!(merge_kind(&entry), PersonRequestKind::Gate);
        assert_eq!(classify_gate(&entry), person(PersonRequestKind::Gate));
        let with_sign_off = GateFacts {
            asked_needs_person: Some(2),
            asked_findings: Some(1),
            ..merge(Some(true), Some(0))
        };
        let ask = ask_of(&with_sign_off, None);
        assert_eq!(ask.persons, Some(PersonGate::NeedsPerson(2)));
        assert_eq!(
            ask.kinds.into_iter().collect::<Vec<_>>(),
            vec![Pipeline, RemovedTests]
        );
        let with_criterion = GateFacts {
            asked_needs_person: Some(1),
            ..merge(Some(false), Some(2))
        };
        assert_eq!(
            ask_of(&with_criterion, None).persons,
            Some(PersonGate::Criteria(2))
        );
        let none = GateFacts {
            asked_needs_person: Some(0),
            ..merge(Some(false), Some(0))
        };
        assert_eq!(merge_kind(&none), PersonRequestKind::MergeConfirm);
        assert_eq!(
            PersonGate::NeedsPerson(1).phrase(),
            "it has 1 entry an agent says needs a person"
        );
        assert_eq!(
            PersonGate::NeedsPerson(3).phrase(),
            "it has 3 entries an agent says need a person"
        );
    }

    fn facts<'a>(workflow_name: &'a str, gate_type: &'a str) -> GateFacts<'a> {
        GateFacts {
            workflow_name,
            gate_type,
            step_name: gate_type,
            ..GateFacts::default()
        }
    }

    fn merge(asked_sign_off: Option<bool>, shown_criteria: Option<usize>) -> GateFacts<'static> {
        GateFacts {
            preceding_step: Some(MERGE_GATE_STEP),
            asked_sign_off,
            shown_criteria,
            ..facts(VERIFY_AND_MERGE, "human_review")
        }
    }

    fn person(kind: PersonRequestKind) -> GateWait {
        GateWait::Person(kind)
    }

    #[test]
    fn pr_gates_are_resource_waits() {
        for wf in [
            TICKET_TO_PR,
            "merge-when-ready",
            VERIFY_AND_MERGE,
            "unknown",
        ] {
            for gate in ["pr_checks", "pr_approval", "quality_gate"] {
                assert_eq!(
                    classify_gate(&facts(wf, gate)),
                    GateWait::Resource(ResourceWait::PrChecks),
                    "{wf} {gate}"
                );
            }
        }
    }

    #[test]
    fn plan_gates_are_plan_decisions() {
        assert_eq!(
            classify_gate(&facts(TICKET_TO_PR, "human_review")),
            person(PersonRequestKind::PlanDecisions)
        );
        let f = GateFacts {
            preceding_step: Some(SHOW_PLAN_DECISIONS_STEP),
            ..facts("my-ticket-flow", "human_review")
        };
        assert_eq!(classify_gate(&f), person(PersonRequestKind::PlanDecisions));
    }

    #[test]
    fn iterate_pr_review_stop_and_pushback() {
        assert_eq!(
            classify_gate(&facts(ITERATE_PR, "human_approval")),
            person(PersonRequestKind::ReviewStopped)
        );
        assert_eq!(
            classify_gate(&facts(ITERATE_PR, "human_review")),
            person(PersonRequestKind::ReviewPushback)
        );
        assert_eq!(
            classify_gate(&facts(QUICK_FIX_PR, "human_review")),
            person(PersonRequestKind::ReviewPushback)
        );
    }

    #[test]
    fn release_gate() {
        assert_eq!(
            classify_gate(&facts(RELEASE, "human_approval")),
            person(PersonRequestKind::Release)
        );
    }

    #[test]
    fn verify_and_merge_gates() {
        assert_eq!(
            classify_gate(&merge(Some(true), Some(0))),
            person(PersonRequestKind::MergeSignOff { criteria_count: 0 })
        );
        assert_eq!(
            classify_gate(&merge(Some(true), Some(2))),
            person(PersonRequestKind::MergeSignOff { criteria_count: 2 })
        );
        assert_eq!(
            classify_gate(&merge(Some(true), None)),
            person(PersonRequestKind::MergeSignOff { criteria_count: 0 })
        );
        assert_eq!(
            classify_gate(&merge(Some(false), Some(2))),
            person(PersonRequestKind::MergeCheck { criteria_count: 2 })
        );
        assert_eq!(
            classify_gate(&merge(Some(false), Some(0))),
            person(PersonRequestKind::MergeConfirm)
        );
    }

    /// verify-and-merge 2.0.0 runs its gate in a prepare-merge child run (#4216).
    #[test]
    fn prepare_merge_gates_are_merge_gates() {
        let in_prepare = |asked_sign_off, shown_criteria| GateFacts {
            workflow_name: PREPARE_MERGE,
            ..merge(asked_sign_off, shown_criteria)
        };
        assert_eq!(
            classify_gate(&in_prepare(Some(true), Some(1))),
            person(PersonRequestKind::MergeSignOff { criteria_count: 1 })
        );
        assert_eq!(
            classify_gate(&in_prepare(Some(false), Some(2))),
            person(PersonRequestKind::MergeCheck { criteria_count: 2 })
        );
        assert_eq!(
            classify_gate(&in_prepare(Some(false), Some(0))),
            person(PersonRequestKind::MergeConfirm)
        );
        assert_eq!(
            classify_gate(&facts(PREPARE_MERGE, "human_review")),
            person(PersonRequestKind::Gate),
            "no merge-gate before it"
        );
    }

    #[test]
    fn unclear_verify_and_merge_gates_are_plain_gates() {
        let gate = person(PersonRequestKind::Gate);
        assert_eq!(
            classify_gate(&merge(None, Some(2))),
            gate,
            "no asked_sign_off"
        );
        assert_eq!(
            classify_gate(&merge(Some(false), None)),
            gate,
            "no criteria"
        );
        let f = GateFacts {
            preceding_step: Some("verify"),
            ..merge(Some(true), Some(1))
        };
        assert_eq!(classify_gate(&f), gate, "not after merge-gate");
        assert_eq!(
            classify_gate(&facts(VERIFY_AND_MERGE, "human_review")),
            gate,
            "no preceding step"
        );
    }

    #[test]
    fn unknown_gates_are_plain_gates() {
        let gate = person(PersonRequestKind::Gate);
        assert_eq!(classify_gate(&facts("unknown", "human_review")), gate);
        assert_eq!(classify_gate(&facts("unknown", "human_approval")), gate);
        assert_eq!(classify_gate(&facts(ITERATE_PR, "some_new_gate")), gate);
        assert_eq!(classify_gate(&facts(QUICK_FIX_PR, "human_approval")), gate);
        assert_eq!(classify_gate(&facts("", "")), gate);
    }

    /// A run with a completed `before` step whose structured output is `output`, followed by a
    /// waiting `human_review` gate. Returns the gate step.
    fn gate_after(
        conn: &Connection,
        workflow: &str,
        before: &str,
        output: Option<&str>,
    ) -> WorkflowRunStep {
        crate::test_helpers::insert_test_wf_run(conn, "r", workflow, "waiting", None);
        conn.execute(
            "INSERT INTO workflow_run_steps \
             (id, workflow_run_id, step_name, role, position, status, started_at, ended_at, \
              structured_output) \
             VALUES ('p', 'r', :name, 'actor', 4, 'completed', \
                     '2026-12-15T10:00:00Z', '2026-12-15T10:01:00Z', :out)",
            named_params![":name": before, ":out": output],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO workflow_run_steps \
             (id, workflow_run_id, step_name, role, position, status, started_at, gate_type, \
              gate_prompt) \
             VALUES ('g', 'r', 'human_review', 'gate', 5, 'waiting', \
                     '2026-12-15T10:01:00Z', 'human_review', 'Sign off the pipeline change')",
            [],
        )
        .unwrap();
        crate::workflow::get_step_by_id(conn, "g").unwrap().unwrap()
    }

    #[test]
    fn classify_with_preceding_uses_the_given_output() {
        let conn = crate::test_helpers::create_test_conn();
        let step = gate_after(&conn, VERIFY_AND_MERGE, MERGE_GATE_STEP, None);
        let preceding = PrecedingOutput {
            step_name: Some(MERGE_GATE_STEP.into()),
            asked_sign_off: Some(true),
            shown_criteria: Some(2),
            ..PrecedingOutput::default()
        };
        assert_eq!(
            classify_with_preceding(&step, VERIFY_AND_MERGE, &preceding),
            person(PersonRequestKind::MergeSignOff { criteria_count: 2 })
        );
    }

    fn classify_after_merge_gate(output: Option<&str>) -> GateWait {
        let conn = crate::test_helpers::create_test_conn();
        let step = gate_after(&conn, VERIFY_AND_MERGE, MERGE_GATE_STEP, output);
        classify_waiting_gate(&conn, &step, VERIFY_AND_MERGE).unwrap()
    }

    #[test]
    fn waiting_gate_reads_merge_gate_output() {
        let cases = [
            (
                r#"{"asked_sign_off":"true","shown_criteria":"[\"a\",\"b\"]"}"#,
                PersonRequestKind::MergeSignOff { criteria_count: 2 },
            ),
            (
                r#"{"asked_sign_off":true,"shown_criteria":["a"]}"#,
                PersonRequestKind::MergeSignOff { criteria_count: 1 },
            ),
            (
                r#"{"asked_sign_off":"false","shown_criteria":"[\"a\",\"b\"]"}"#,
                PersonRequestKind::MergeCheck { criteria_count: 2 },
            ),
            (
                r#"{"asked_sign_off":false,"shown_criteria":["a","b","c"]}"#,
                PersonRequestKind::MergeCheck { criteria_count: 3 },
            ),
            (
                r#"{"asked_sign_off":"false","shown_criteria":"[]"}"#,
                PersonRequestKind::MergeConfirm,
            ),
            (
                r#"{"asked_sign_off":"false","shown_criteria":[]}"#,
                PersonRequestKind::MergeConfirm,
            ),
            // Only removed or flipped tests (#4301).
            (
                r#"{"asked_sign_off":"false","shown_criteria":"[]","asked_findings":"[{\"file\":\"a\"}]"}"#,
                PersonRequestKind::Gate,
            ),
            (
                r#"{"asked_sign_off":"false","shown_criteria":"[]","asked_findings":"[]"}"#,
                PersonRequestKind::MergeConfirm,
            ),
            // Only entries an agent says need a person (#4785).
            (
                r#"{"asked_sign_off":"false","shown_criteria":"[]","asked_needs_person":"[{\"what\":\"a\"}]"}"#,
                PersonRequestKind::Gate,
            ),
            (
                r#"{"asked_sign_off":"false","shown_criteria":"[]","asked_needs_person":"[]"}"#,
                PersonRequestKind::MergeConfirm,
            ),
            (
                r#"{"asked_sign_off":"false","shown_criteria":"[\"a\"]","asked_findings":"[{}]"}"#,
                PersonRequestKind::MergeCheck { criteria_count: 1 },
            ),
            (
                r#"{"asked_sign_off":"true","shown_criteria":"[]","asked_findings":"[{}]"}"#,
                PersonRequestKind::MergeSignOff { criteria_count: 0 },
            ),
            (r#"{"shown_criteria":"[\"a\"]"}"#, PersonRequestKind::Gate),
            (
                r#"{"asked_sign_off":"maybe","shown_criteria":"[]"}"#,
                PersonRequestKind::Gate,
            ),
            (
                r#"{"asked_sign_off":"false","shown_criteria":"not a list"}"#,
                PersonRequestKind::Gate,
            ),
            ("not json", PersonRequestKind::Gate),
        ];
        for (output, want) in cases {
            assert_eq!(
                classify_after_merge_gate(Some(output)),
                person(want),
                "{output}"
            );
        }
        assert_eq!(
            classify_after_merge_gate(None),
            person(PersonRequestKind::Gate)
        );
    }

    #[test]
    fn waiting_gate_reads_the_preceding_step_name() {
        let conn = crate::test_helpers::create_test_conn();
        let step = gate_after(&conn, "my-ticket-flow", SHOW_PLAN_DECISIONS_STEP, None);
        assert_eq!(
            classify_waiting_gate(&conn, &step, "my-ticket-flow").unwrap(),
            person(PersonRequestKind::PlanDecisions)
        );
    }

    #[test]
    fn waiting_gate_with_no_preceding_step() {
        let conn = crate::test_helpers::create_test_conn();
        crate::test_helpers::insert_test_wf_run(&conn, "r", "unknown", "waiting", None);
        conn.execute(
            "INSERT INTO workflow_run_steps \
             (id, workflow_run_id, step_name, role, position, status, started_at, gate_type) \
             VALUES ('g', 'r', 'pr_checks', 'gate', 0, 'waiting', \
                     '2026-12-15T10:01:00Z', 'pr_checks')",
            [],
        )
        .unwrap();
        let step = crate::workflow::get_step_by_id(&conn, "g")
            .unwrap()
            .unwrap();
        assert_eq!(
            classify_waiting_gate(&conn, &step, "unknown").unwrap(),
            GateWait::Resource(ResourceWait::PrChecks)
        );
    }
}
