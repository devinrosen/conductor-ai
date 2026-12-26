//! The items a wait was told to ignore: `queue wait --ignore` (#4302).
//!
//! A wait ignores what an item needs a person for when the wait starts, not the item: its open
//! gate, its park (a failure, a sign-off or already fixed) or its ready-check hold ([`Need`]).
//! [`Ignores::resolve`] notes it once, and [`Ignores::check`] compares it on every poll. Once the
//! item needs a person for something else, or for nothing, the note is dropped for good.
//! Nothing is stored: other waits and `needs_person` don't know about it.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};
use rusqlite::Connection;

use super::parked_run_id;
use crate::error::{ConductorError, Result};
use crate::queue::parking::{park_kind_at, ParkKind};
use crate::queue::readiness::{try_waiting_gate, waiting_person_gates};
use crate::queue::{list_items, pick_item, QueueItem};
use crate::workflow::WaitGateSummary;

/// What an item needs a person for.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Need {
    Gate {
        step_id: String,
    },
    /// The check that held the ticket as not ready. Another check has another run.
    Hold {
        run_id: Option<String>,
        fingerprint: Option<String>,
    },
    /// A failure, a sign-off or an already-fixed item. `updated_at` isn't part of it: a move, a
    /// note or a being-fixed mark changes that while the failure stays the same.
    Park {
        kind: ParkKind,
        reason: Option<String>,
        run_ids: Vec<String>,
        /// When the run that parked the item ended. A resume keeps the run's ID, and can fail
        /// with the same reason.
        ended_at: Option<String>,
    },
}

impl Need {
    /// What `item`, with the open gate `gate`, needs a person for at `now`; `None` when it needs
    /// nobody. A failure being fixed is still that failure: its note must outlast the mark.
    fn of(
        conn: &Connection,
        item: &QueueItem,
        gate: Option<&WaitGateSummary>,
        now: DateTime<Utc>,
    ) -> Result<Option<Self>> {
        if let Some(gate) = gate {
            return Ok(Some(Need::Gate {
                step_id: gate.step_id.clone(),
            }));
        }
        let kind = match park_kind_at(item, now) {
            Some(ParkKind::NotReady) => {
                let check = item.check.as_ref();
                return Ok(Some(Need::Hold {
                    run_id: check.and_then(|c| c.run_id.clone()),
                    fingerprint: check.and_then(|c| c.fingerprint.clone()),
                }));
            }
            Some(ParkKind::Failed | ParkKind::BeingFixed) => ParkKind::Failed,
            Some(kind @ (ParkKind::SignOff | ParkKind::AlreadyFixed)) => kind,
            Some(
                ParkKind::Waiting | ParkKind::Settling | ParkKind::Held | ParkKind::TransientRetry,
            )
            | None => return Ok(None),
        };
        let run = match parked_run_id(item) {
            Some(id) => crate::workflow::get_workflow_run(conn, id)?,
            None => None,
        };
        Ok(Some(Need::Park {
            kind,
            reason: item.parked_reason.clone(),
            run_ids: item.run_ids(),
            ended_at: run.and_then(|r| r.run.ended_at),
        }))
    }

    /// Whether this is still the need `noted`. A run with no end time on one side counts as the
    /// same: one resumed outside the queue is news only once it fails again.
    fn is_still(&self, noted: &Self) -> bool {
        match (self, noted) {
            (
                Need::Park {
                    kind,
                    reason,
                    run_ids,
                    ended_at,
                },
                Need::Park {
                    kind: noted_kind,
                    reason: noted_reason,
                    run_ids: noted_run_ids,
                    ended_at: noted_ended_at,
                },
            ) => {
                let ended_again =
                    ended_at.is_some() && noted_ended_at.is_some() && ended_at != noted_ended_at;
                (kind, reason, run_ids) == (noted_kind, noted_reason, noted_run_ids) && !ended_again
            }
            _ => self == noted,
        }
    }
}

/// How an item's present need compares with the one noted for it.
pub(super) enum Ignored {
    /// Nothing is noted for it, or it needs a person for something else, or for nothing.
    No,
    /// It needs a person only for what was noted.
    Yes,
    /// The noted gate is open, and so is this one.
    ButGate(Box<WaitGateSummary>),
}

/// What a wait ignores.
#[derive(Debug, Default)]
pub(super) struct Ignores {
    /// The noted need of each ignored item, by item ID.
    noted: HashMap<String, Need>,
    /// The labels of the named items that needed nobody when the wait started.
    pub(super) nothing_to_ignore: Vec<String>,
}

impl Ignores {
    /// Find the items `specs` name, as `queue retry` does, among those of `scope` (repo ids;
    /// `None` is every repo), and note what each needs a person for at `now`. A ticket that isn't
    /// queued, or not in `scope`, is an error.
    pub(super) fn resolve(
        conn: &Connection,
        scope: Option<&HashSet<String>>,
        specs: &[String],
        now: DateTime<Utc>,
    ) -> Result<Self> {
        let mut ignores = Self::default();
        if specs.is_empty() {
            return Ok(ignores);
        }
        let all = list_items(conn)?;
        let in_scope: Vec<QueueItem> = all
            .iter()
            .filter(|i| scope.is_none_or(|ids| ids.contains(&i.repo_id)))
            .cloned()
            .collect();
        let mut seen = HashSet::new();
        for spec in specs {
            let item = pick_item(&in_scope, spec).map_err(|e| match pick_item(&all, spec) {
                Ok(other) if scope.is_some_and(|ids| !ids.contains(&other.repo_id)) => {
                    ConductorError::InvalidInput(format!(
                        "can't ignore '{spec}': {} isn't in a repo this wait is limited to",
                        other.label()
                    ))
                }
                _ => e,
            })?;
            if !seen.insert(item.id.clone()) {
                continue;
            }
            let gate = try_waiting_gate(conn, &item)?;
            let need = match park_kind_at(&item, now) {
                // Someone is on it, so it needs nobody now.
                Some(ParkKind::BeingFixed) => None,
                _ => Need::of(conn, &item, gate.as_ref(), now)?,
            };
            match need {
                Some(need) => {
                    ignores.noted.insert(item.id, need);
                }
                None => ignores.nothing_to_ignore.push(item.label()),
            }
        }
        Ok(ignores)
    }

    /// The IDs of the items noted, sorted: what the wait leaves to a person (#4473).
    pub(super) fn item_ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = self.noted.keys().cloned().collect();
        ids.sort();
        ids
    }

    /// Compare what `item`, with the oldest open gate `gate`, needs a person for at `now` with
    /// what was noted for it, and drop the note when that is over.
    pub(super) fn check(
        &mut self,
        conn: &Connection,
        item: &QueueItem,
        gate: Option<&WaitGateSummary>,
        now: DateTime<Utc>,
    ) -> Result<Ignored> {
        let Some(noted) = self.noted.get(&item.id) else {
            return Ok(Ignored::No);
        };
        let need = Need::of(conn, item, gate, now)?;
        if !need.is_some_and(|need| need.is_still(noted)) {
            self.noted.remove(&item.id);
            return Ok(Ignored::No);
        }
        if let Need::Gate { step_id } = noted {
            let other = waiting_person_gates(conn, item)?
                .into_iter()
                .find(|g| g.step_id != *step_id);
            if let Some(other) = other {
                return Ok(Ignored::ButGate(Box::new(other)));
            }
        }
        Ok(Ignored::Yes)
    }
}
