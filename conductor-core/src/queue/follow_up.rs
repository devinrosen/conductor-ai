//! Follow-up checks in a lane (#3934): when an item in a lane finishes, each later item in the
//! same lane is checked before its turn, and one whose check fails is parked with its reason.
//! A check that finds a conflict the item's own turn resolves (#4143) is handed to the host as
//! such ([`FollowUpHost::conflicted`]) instead of parking the item.
//!
//! Generic queue logic: it knows items and lanes only as strings, and what a check does, whether
//! an item still needs one, whether the lane is free and how an item is parked are the host's
//! ([`FollowUpHost`]). Checks run one at a time; while one is in flight no other work may take
//! the lane ([`FollowUps::busy`]), and while checks for a lane are pending or in flight that
//! lane's next turn waits ([`FollowUps::blocks`]). A host may still let work that already had
//! its turn come back while a check runs; when it finishes, the item being checked is queued
//! again ([`FollowUps::on_finished`]).
//!
//! Nothing here is stored: the pending checks live in the host's memory.

use std::collections::VecDeque;
use std::fmt;

/// What a finished check found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckOutcome {
    /// The item may keep its turn. `note` says what the check did, for the log.
    Passed { note: Option<String> },
    /// The item can't take its turn: it is parked with this reason.
    Failed(String),
    /// Bringing the lane's new work into the item conflicts in `files` (#4143). Nothing was
    /// kept; the host decides what the conflict means ([`FollowUpHost::conflicted`]), with
    /// `reason` for the log or a park.
    Conflicted { files: Vec<String>, reason: String },
    /// There was nothing to judge (say, the item's work wasn't in a state to check). Logged,
    /// not parked.
    Skipped(String),
    /// The check couldn't be carried out. Not parked, but the host reports it as an error.
    Errored(String),
}

/// A check the host started, polled until it gives its outcome.
pub trait PendingCheck {
    /// The outcome once the check is done, `None` while it runs.
    fn poll(&mut self) -> Option<CheckOutcome>;
}

/// The host's side of the follow-up checks.
pub trait FollowUpHost {
    /// Does `item` in `lane` still need its check? An item that doesn't is dropped.
    fn eligible(&mut self, lane: &str, item: &str) -> bool;
    /// May a check take the lane now? Nothing starts while it may not.
    fn lane_free(&mut self, lane: &str) -> bool;
    /// Start the check of `item`. An error counts as [`CheckOutcome::Errored`] with the message,
    /// so one bad item never stalls the lane.
    fn start(
        &mut self,
        lane: &str,
        item: &str,
    ) -> std::result::Result<Box<dyn PendingCheck>, String>;
    /// Park `item`, whose check failed, with `reason`.
    fn park(&mut self, item: &str, reason: &str) -> std::result::Result<(), String>;
    /// `item`'s check found a conflict in `files` (`reason` says it in words). The host marks
    /// the item for its turn to resolve, or parks it where its turn can't (#4143).
    fn conflicted(
        &mut self,
        item: &str,
        files: &[String],
        reason: &str,
    ) -> std::result::Result<(), String>;
}

/// What one [`FollowUps::step`] did, for the host's report and log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FollowUpEvent {
    Started {
        item: String,
    },
    Passed {
        item: String,
        note: Option<String>,
    },
    /// The check failed, and the item was parked (`park_error` is `None`) or couldn't be.
    Failed {
        item: String,
        reason: String,
        park_error: Option<String>,
    },
    /// The check found a conflict, handed to the host's
    /// [`conflicted`](FollowUpHost::conflicted) (`error` is `None`) or not.
    Conflicted {
        item: String,
        files: Vec<String>,
        reason: String,
        error: Option<String>,
    },
    Skipped {
        item: String,
        reason: String,
    },
    Errored {
        item: String,
        reason: String,
    },
    /// The item no longer needed its check when its turn came.
    Dropped {
        item: String,
    },
}

struct InFlight {
    lane: String,
    item: String,
    check: Box<dyn PendingCheck>,
}

/// The pending checks, in the order they were queued, and the one in flight.
#[derive(Default)]
pub struct FollowUps {
    /// `(lane, item)`.
    pending: VecDeque<(String, String)>,
    in_flight: Option<InFlight>,
}

impl fmt::Debug for FollowUps {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FollowUps")
            .field("pending", &self.pending)
            .field(
                "in_flight",
                &self.in_flight.as_ref().map(|c| (&c.lane, &c.item)),
            )
            .finish()
    }
}

impl FollowUps {
    /// An item in `lane` finished: queue a check for each of `later`, in order. An item already
    /// pending isn't added again. The one in flight is: its check may have started before this
    /// finish, so it is checked again after it.
    pub fn on_finished<I>(&mut self, lane: &str, later: I)
    where
        I: IntoIterator<Item = String>,
    {
        for item in later {
            if !self.pending.iter().any(|(_, i)| *i == item) {
                self.pending.push_back((lane.to_string(), item));
            }
        }
    }

    /// Does `lane`'s next turn wait? True while a check for it is pending or in flight.
    pub fn blocks(&self, lane: &str) -> bool {
        self.pending.iter().any(|(l, _)| l == lane)
            || self.in_flight.as_ref().is_some_and(|c| c.lane == lane)
    }

    /// Is a check in flight? It holds the lane, so no other turn starts meanwhile.
    pub fn busy(&self) -> bool {
        self.in_flight.is_some()
    }

    /// Nothing pending and nothing in flight.
    pub fn is_idle(&self) -> bool {
        self.pending.is_empty() && self.in_flight.is_none()
    }

    /// The item whose check is in flight.
    pub fn in_flight_item(&self) -> Option<&str> {
        self.in_flight.as_ref().map(|c| c.item.as_str())
    }

    /// Poll the check in flight and act on its outcome; then, while none is in flight and the
    /// lane is free, start the next pending one and poll it at once (a check that is done at
    /// once lets the lane go on in the same step). One at a time.
    pub fn step(&mut self, host: &mut dyn FollowUpHost) -> Vec<FollowUpEvent> {
        let mut events = self.poll_in_flight(host);
        while self.in_flight.is_none() {
            let Some((lane, _)) = self.pending.front() else {
                break;
            };
            if !host.lane_free(lane) {
                break;
            }
            let (lane, item) = self.pending.pop_front().expect("a check is pending");
            if !host.eligible(&lane, &item) {
                events.push(FollowUpEvent::Dropped { item });
                continue;
            }
            match host.start(&lane, &item) {
                Ok(check) => {
                    events.push(FollowUpEvent::Started { item: item.clone() });
                    self.in_flight = Some(InFlight { lane, item, check });
                    events.extend(self.poll_in_flight(host));
                }
                Err(reason) => events.push(FollowUpEvent::Errored { item, reason }),
            }
        }
        events
    }

    /// Poll the check in flight, if any, and act on its outcome (a failed check parks its
    /// item, a conflict goes to the host's [`conflicted`](FollowUpHost::conflicted)). Starts
    /// nothing: a runner that stops waits through this for its last check.
    pub fn poll_in_flight(&mut self, host: &mut dyn FollowUpHost) -> Vec<FollowUpEvent> {
        let Some(current) = self.in_flight.as_mut() else {
            return Vec::new();
        };
        let Some(outcome) = current.check.poll() else {
            return Vec::new();
        };
        let done = self.in_flight.take().expect("a check is in flight");
        vec![match outcome {
            CheckOutcome::Passed { note } => FollowUpEvent::Passed {
                item: done.item,
                note,
            },
            CheckOutcome::Skipped(reason) => FollowUpEvent::Skipped {
                item: done.item,
                reason,
            },
            CheckOutcome::Errored(reason) => FollowUpEvent::Errored {
                item: done.item,
                reason,
            },
            CheckOutcome::Failed(reason) => {
                let park_error = host.park(&done.item, &reason).err();
                FollowUpEvent::Failed {
                    item: done.item,
                    reason,
                    park_error,
                }
            }
            CheckOutcome::Conflicted { files, reason } => {
                let error = host.conflicted(&done.item, &files, &reason).err();
                FollowUpEvent::Conflicted {
                    item: done.item,
                    files,
                    reason,
                    error,
                }
            }
        }]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::{HashMap, HashSet};
    use std::rc::Rc;

    /// A check whose outcome the test sets through the shared cell.
    struct FakeCheck(Rc<RefCell<Option<CheckOutcome>>>);

    impl PendingCheck for FakeCheck {
        fn poll(&mut self) -> Option<CheckOutcome> {
            self.0.borrow_mut().take()
        }
    }

    #[derive(Default)]
    struct FakeHost {
        ineligible: HashSet<String>,
        lane_busy: bool,
        start_errors: HashSet<String>,
        started: Vec<String>,
        parked: Vec<(String, String)>,
        conflicted: Vec<(String, Vec<String>)>,
        outcomes: HashMap<String, Rc<RefCell<Option<CheckOutcome>>>>,
    }

    impl FakeHost {
        fn finish(&self, item: &str, outcome: CheckOutcome) {
            *self.outcomes[item].borrow_mut() = Some(outcome);
        }
    }

    impl FollowUpHost for FakeHost {
        fn eligible(&mut self, _lane: &str, item: &str) -> bool {
            !self.ineligible.contains(item)
        }
        fn lane_free(&mut self, _lane: &str) -> bool {
            !self.lane_busy
        }
        fn start(
            &mut self,
            _lane: &str,
            item: &str,
        ) -> std::result::Result<Box<dyn PendingCheck>, String> {
            if self.start_errors.contains(item) {
                return Err(format!("no worktree for {item}"));
            }
            self.started.push(item.to_string());
            let cell = Rc::new(RefCell::new(None));
            self.outcomes.insert(item.to_string(), cell.clone());
            Ok(Box::new(FakeCheck(cell)))
        }
        fn park(&mut self, item: &str, reason: &str) -> std::result::Result<(), String> {
            self.parked.push((item.to_string(), reason.to_string()));
            Ok(())
        }
        fn conflicted(
            &mut self,
            item: &str,
            files: &[String],
            _reason: &str,
        ) -> std::result::Result<(), String> {
            self.conflicted.push((item.to_string(), files.to_vec()));
            Ok(())
        }
    }

    fn ids(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    fn passed() -> CheckOutcome {
        CheckOutcome::Passed { note: None }
    }

    #[test]
    fn queues_later_items_once() {
        let mut f = FollowUps::default();
        f.on_finished("x", ids(&["a", "b"]));
        f.on_finished("x", ids(&["b", "c"]));
        let mut host = FakeHost::default();
        f.step(&mut host);
        assert_eq!(host.started, ids(&["a"]));
        // `a` is in flight and may have started before this finish: it is checked again, once.
        f.on_finished("x", ids(&["a"]));
        f.on_finished("x", ids(&["a"]));
        for item in ["a", "b", "c", "a"] {
            host.finish(item, passed());
            f.step(&mut host);
        }
        assert_eq!(host.started, ids(&["a", "b", "c", "a"]));
        assert!(f.is_idle());
    }

    #[test]
    fn runs_one_at_a_time() {
        let mut f = FollowUps::default();
        f.on_finished("x", ids(&["a", "b"]));
        let mut host = FakeHost::default();
        assert_eq!(
            f.step(&mut host),
            vec![FollowUpEvent::Started { item: "a".into() }]
        );
        // Still running: nothing else starts.
        assert!(f.step(&mut host).is_empty());
        assert_eq!(host.started, ids(&["a"]));
        host.finish("a", passed());
        assert_eq!(
            f.step(&mut host),
            vec![
                FollowUpEvent::Passed {
                    item: "a".into(),
                    note: None
                },
                FollowUpEvent::Started { item: "b".into() },
            ]
        );
    }

    #[test]
    fn blocks_the_lane_while_pending_or_in_flight() {
        let mut f = FollowUps::default();
        assert!(!f.blocks("x"));
        f.on_finished("x", ids(&["a"]));
        assert!(f.blocks("x"));
        assert!(!f.busy());
        let mut host = FakeHost::default();
        f.step(&mut host);
        assert!(f.blocks("x"));
        assert!(f.busy());
        assert_eq!(f.in_flight_item(), Some("a"));
        host.finish("a", passed());
        f.step(&mut host);
        assert!(!f.blocks("x"));
        assert!(!f.busy());
    }

    #[test]
    fn other_lanes_are_not_blocked() {
        let mut f = FollowUps::default();
        f.on_finished("x", ids(&["a"]));
        assert!(f.blocks("x"));
        assert!(!f.blocks("y"));
    }

    #[test]
    fn an_ineligible_item_is_dropped_without_starting() {
        let mut f = FollowUps::default();
        f.on_finished("x", ids(&["a", "b"]));
        let mut host = FakeHost {
            ineligible: HashSet::from(["a".to_string()]),
            ..Default::default()
        };
        let events = f.step(&mut host);
        assert_eq!(
            events,
            vec![
                FollowUpEvent::Dropped { item: "a".into() },
                FollowUpEvent::Started { item: "b".into() },
            ]
        );
        assert_eq!(host.started, ids(&["b"]));
    }

    #[test]
    fn nothing_starts_while_the_lane_is_taken() {
        let mut f = FollowUps::default();
        f.on_finished("x", ids(&["a"]));
        let mut host = FakeHost {
            lane_busy: true,
            ..Default::default()
        };
        assert!(f.step(&mut host).is_empty());
        assert!(host.started.is_empty());
        assert!(f.blocks("x"));
        host.lane_busy = false;
        f.step(&mut host);
        assert_eq!(host.started, ids(&["a"]));
    }

    #[test]
    fn a_failed_check_parks_the_item_and_the_next_one_runs() {
        let mut f = FollowUps::default();
        f.on_finished("x", ids(&["a", "b"]));
        let mut host = FakeHost::default();
        f.step(&mut host);
        host.finish("a", CheckOutcome::Failed("conflicts in x.rs".into()));
        let events = f.step(&mut host);
        assert_eq!(
            events,
            vec![
                FollowUpEvent::Failed {
                    item: "a".into(),
                    reason: "conflicts in x.rs".into(),
                    park_error: None,
                },
                FollowUpEvent::Started { item: "b".into() },
            ]
        );
        assert_eq!(host.parked, vec![("a".into(), "conflicts in x.rs".into())]);
    }

    #[test]
    fn a_conflict_goes_to_the_host_and_parks_nothing() {
        let mut f = FollowUps::default();
        f.on_finished("x", ids(&["a", "b"]));
        let mut host = FakeHost::default();
        f.step(&mut host);
        host.finish(
            "a",
            CheckOutcome::Conflicted {
                files: ids(&["x.rs", "y.rs"]),
                reason: "conflicts in x.rs, y.rs".into(),
            },
        );
        let events = f.step(&mut host);
        assert_eq!(
            events,
            vec![
                FollowUpEvent::Conflicted {
                    item: "a".into(),
                    files: ids(&["x.rs", "y.rs"]),
                    reason: "conflicts in x.rs, y.rs".into(),
                    error: None,
                },
                FollowUpEvent::Started { item: "b".into() },
            ]
        );
        assert!(host.parked.is_empty());
        assert_eq!(host.conflicted, vec![("a".into(), ids(&["x.rs", "y.rs"]))]);
    }

    #[test]
    fn a_skipped_check_parks_nothing() {
        let mut f = FollowUps::default();
        f.on_finished("x", ids(&["a"]));
        let mut host = FakeHost::default();
        f.step(&mut host);
        host.finish("a", CheckOutcome::Skipped("dirty".into()));
        assert_eq!(
            f.step(&mut host),
            vec![FollowUpEvent::Skipped {
                item: "a".into(),
                reason: "dirty".into()
            }]
        );
        assert!(host.parked.is_empty());
        assert!(f.is_idle());
    }

    #[test]
    fn a_check_that_errored_parks_nothing() {
        let mut f = FollowUps::default();
        f.on_finished("x", ids(&["a"]));
        let mut host = FakeHost::default();
        f.step(&mut host);
        host.finish("a", CheckOutcome::Errored("push refused".into()));
        assert_eq!(
            f.step(&mut host),
            vec![FollowUpEvent::Errored {
                item: "a".into(),
                reason: "push refused".into()
            }]
        );
        assert!(host.parked.is_empty());
        assert!(f.is_idle());
    }

    #[test]
    fn a_check_done_at_once_lets_the_next_one_start_in_the_same_step() {
        /// A check that is already done when it starts.
        struct Done;
        impl PendingCheck for Done {
            fn poll(&mut self) -> Option<CheckOutcome> {
                Some(CheckOutcome::Passed { note: None })
            }
        }
        struct Instant(Vec<String>);
        impl FollowUpHost for Instant {
            fn eligible(&mut self, _: &str, _: &str) -> bool {
                true
            }
            fn lane_free(&mut self, _: &str) -> bool {
                true
            }
            fn start(
                &mut self,
                _: &str,
                item: &str,
            ) -> std::result::Result<Box<dyn PendingCheck>, String> {
                self.0.push(item.to_string());
                Ok(Box::new(Done))
            }
            fn park(&mut self, _: &str, _: &str) -> std::result::Result<(), String> {
                Ok(())
            }
            fn conflicted(
                &mut self,
                _: &str,
                _: &[String],
                _: &str,
            ) -> std::result::Result<(), String> {
                Ok(())
            }
        }
        let mut f = FollowUps::default();
        f.on_finished("x", ids(&["a", "b"]));
        let mut host = Instant(Vec::new());
        let events = f.step(&mut host);
        assert_eq!(events.len(), 4, "{events:?}");
        assert_eq!(host.0, ids(&["a", "b"]));
        assert!(f.is_idle());
        assert!(!f.blocks("x"));
    }

    #[test]
    fn poll_in_flight_starts_nothing() {
        let mut f = FollowUps::default();
        f.on_finished("x", ids(&["a", "b"]));
        let mut host = FakeHost::default();
        f.step(&mut host);
        host.finish("a", passed());
        assert_eq!(
            f.poll_in_flight(&mut host),
            vec![FollowUpEvent::Passed {
                item: "a".into(),
                note: None
            }]
        );
        assert_eq!(host.started, ids(&["a"]));
        assert!(f.blocks("x"));
    }

    #[test]
    fn a_start_error_does_not_stall_the_lane() {
        let mut f = FollowUps::default();
        f.on_finished("x", ids(&["a", "b"]));
        let mut host = FakeHost {
            start_errors: HashSet::from(["a".to_string()]),
            ..Default::default()
        };
        let events = f.step(&mut host);
        assert_eq!(
            events,
            vec![
                FollowUpEvent::Errored {
                    item: "a".into(),
                    reason: "no worktree for a".into()
                },
                FollowUpEvent::Started { item: "b".into() },
            ]
        );
        assert!(host.parked.is_empty());
    }
}
