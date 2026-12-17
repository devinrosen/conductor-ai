//! Who may act on a request (#3941). Conductor's: it maps conductor's request kinds to the
//! generic [`Eligible`]. [`PersonRequest::new`](super::PersonRequest::new) is its only caller,
//! so a source that builds a request never chooses who may act.

use super::types::{Eligible, PersonRequestKind};

/// Who may act on a request of `kind`. Every kind is named, with no catch-all, so a new kind
/// fails to compile until it is classified.
pub fn who_may_act(kind: &PersonRequestKind) -> Eligible {
    use PersonRequestKind::*;
    match kind {
        // Fixed rules, whatever later rules say: an agent must never approve a change to its
        // own review pipeline, and a plan's decisions are the person's.
        MergeSignOff { .. } | PlanDecisions => Eligible::Person,
        // Every other kind is a person's for now. Later rules that let an agent act go here.
        ReviewStopped
        | ReviewPushback
        | Release
        | MergeCheck { .. }
        | MergeConfirm
        | Gate
        | NotReady
        | Failed
        | AlreadyFixed
        | Question => Eligible::Person,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::waits::{PersonRequest, Subject};

    fn request(kind: PersonRequestKind) -> PersonRequest {
        PersonRequest::new(
            kind,
            Subject::Run { id: "r1".into() },
            None,
            "2026-12-15T10:00:00Z".into(),
            vec![],
            None,
        )
    }

    /// One of each kind. The match has no catch-all, so a new kind fails to compile here
    /// until it is added to the list.
    fn every_kind() -> Vec<PersonRequestKind> {
        use PersonRequestKind::*;
        let kinds = vec![
            PlanDecisions,
            ReviewStopped,
            ReviewPushback,
            Release,
            MergeSignOff { criteria_count: 0 },
            MergeSignOff { criteria_count: 2 },
            MergeCheck { criteria_count: 1 },
            MergeConfirm,
            Gate,
            NotReady,
            Failed,
            AlreadyFixed,
            Question,
        ];
        for kind in &kinds {
            match kind {
                PlanDecisions
                | ReviewStopped
                | ReviewPushback
                | Release
                | MergeSignOff { .. }
                | MergeCheck { .. }
                | MergeConfirm
                | Gate
                | NotReady
                | Failed
                | AlreadyFixed
                | Question => {}
            }
        }
        kinds
    }

    #[test]
    fn merge_sign_off_and_plan_decisions_are_always_person() {
        for kind in [
            PersonRequestKind::MergeSignOff { criteria_count: 0 },
            PersonRequestKind::MergeSignOff { criteria_count: 2 },
            PersonRequestKind::PlanDecisions,
        ] {
            assert_eq!(who_may_act(&kind), Eligible::Person, "{kind:?}");
            assert_eq!(request(kind.clone()).who(), Eligible::Person, "{kind:?}");
        }
    }

    #[test]
    fn every_kind_is_classified_and_person_today() {
        let kinds = every_kind();
        let names: std::collections::HashSet<_> = kinds.iter().map(|k| k.as_str()).collect();
        assert_eq!(names.len(), 12, "every kind is in the list");
        for kind in kinds {
            assert_eq!(who_may_act(&kind), Eligible::Person, "{kind:?}");
            assert_eq!(request(kind.clone()).who(), Eligible::Person, "{kind:?}");
        }
    }
}
