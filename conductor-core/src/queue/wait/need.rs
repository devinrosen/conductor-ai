//! What an item needs a person for, as `queue wait --ignore` (#4302) and `--since` (#4517) tell
//! one need from another: a gate by its step, a ready-check hold by its check, a park by its kind,
//! reason and runs, and by when its run ended, and a script that waits for a person by its step
//! and when the wait started (#4616).

use std::collections::{BTreeSet, HashMap};

use chrono::{DateTime, Utc};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::parked_run_id;
use crate::error::Result;
use crate::queue::parking::{park_kind_at, ParkKind};
use crate::queue::readiness::waiting_person_gates;
use crate::queue::QueueItem;
use crate::workflow::WaitGateSummary;

/// What an item needs a person for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Need {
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
    /// A running script step that waits for a person (#4616). A new message is a new wait, with
    /// a new `since_at`; the same wait sent again keeps it.
    ScriptWait {
        step_id: String,
        since_at: String,
    },
}

impl Need {
    /// What `item`, with the open gate `gate`, needs a person for at `now`; `None` when it needs
    /// nobody. A failure being fixed is still that failure: its note must outlast the mark.
    pub(super) fn of(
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
            Some(kind @ (ParkKind::SignOff | ParkKind::AlreadyFixed | ParkKind::StartHeld)) => kind,
            Some(
                ParkKind::Waiting | ParkKind::Settling | ParkKind::Held | ParkKind::TransientRetry,
            ) => return Ok(None),
            // A script of its run may wait for a person.
            None => return Self::script_wait_of(conn, item),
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
}

impl Need {
    /// The oldest script wait for a person in the tree of `item`'s own run, if any.
    fn script_wait_of(conn: &Connection, item: &QueueItem) -> Result<Option<Self>> {
        let Some(run) = item.own_run_id() else {
            return Ok(None);
        };
        Ok(
            crate::workflow::script_wait::oldest_person_script_wait(conn, run)?.map(|wait| {
                Need::ScriptWait {
                    since_at: wait.since(),
                    step_id: wait.step_id,
                }
            }),
        )
    }
}

/// How an item's present need compares with the one noted for it.
pub(super) enum Noted {
    /// Nothing is noted for it, or it needs a person for something else, or for nothing.
    No,
    /// It needs a person only for what was noted.
    Yes,
    /// The noted gate is open, and so is this one.
    ButGate(Box<WaitGateSummary>),
}

/// Compare what `item`, with the oldest open gate `gate`, needs a person for at `now` with the
/// note in `notes` for it, and drop the note when that is over. Both `--ignore` and `--since`
/// check this way, so they can't disagree about an item. An open gate whose step isn't noted,
/// beside a noted one, is [`Noted::ButGate`].
pub(super) fn check_note(
    notes: &mut HashMap<String, Note>,
    conn: &Connection,
    item: &QueueItem,
    gate: Option<&WaitGateSummary>,
    now: DateTime<Utc>,
) -> Result<Noted> {
    let Some(note) = notes.get(&item.id) else {
        return Ok(Noted::No);
    };
    let need = Need::of(conn, item, gate, now)?;
    if !need.is_some_and(|need| note.matches(&need)) {
        notes.remove(&item.id);
        return Ok(Noted::No);
    }
    if let Note::Gate(steps) = note {
        let other = waiting_person_gates(conn, item)?
            .into_iter()
            .find(|g| !steps.contains(&g.step_id));
        if let Some(other) = other {
            return Ok(Noted::ButGate(Box::new(other)));
        }
    }
    Ok(Noted::Yes)
}

/// The first 16 hex digits of the SHA-256 of `parts`, each ended by a NUL so that no two lists
/// run together: equal needs give equal digests, and a long reason keeps a cursor short.
pub(super) fn digest<'a>(parts: impl IntoIterator<Item = &'a str>) -> String {
    let mut hasher = Sha256::new();
    for part in parts {
        hasher.update(part.as_bytes());
        hasher.update([0]);
    }
    hasher.finalize()[..8]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// A [`Need`] as a cursor of `queue wait` carries it (#4517).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) enum Note {
    /// The steps of the gates reported, so that a second gate beside one is reported once too.
    #[serde(rename = "g")]
    Gate(BTreeSet<String>),
    /// The digest of the check that held the ticket.
    #[serde(rename = "h")]
    Hold(String),
    /// The digest of the park's kind, reason and runs, and when its run ended.
    #[serde(rename = "p")]
    Park {
        #[serde(rename = "d")]
        digest: String,
        #[serde(rename = "e")]
        ended_at: Option<String>,
    },
    /// The digest of the step of a script that waits for a person and when its wait started
    /// (#4616). A cursor from before it has no such note, so it still reads.
    #[serde(rename = "s")]
    ScriptWait(String),
}

/// The stable name of a park kind in a digest: `Debug` may change, a cursor mustn't.
fn kind_name(kind: ParkKind) -> &'static str {
    match kind {
        ParkKind::SignOff => "sign-off",
        ParkKind::AlreadyFixed => "already-fixed",
        ParkKind::StartHeld => "start-held",
        // `Need::of` gives no other kind but a failure.
        _ => "failed",
    }
}

impl Note {
    /// The note of `need`.
    pub(super) fn of(need: &Need) -> Self {
        match need {
            Need::Gate { step_id } => Note::Gate(BTreeSet::from([step_id.clone()])),
            Need::Hold {
                run_id,
                fingerprint,
            } => Note::Hold(digest([
                run_id.as_deref().unwrap_or(""),
                fingerprint.as_deref().unwrap_or(""),
            ])),
            Need::Park {
                kind,
                reason,
                run_ids,
                ended_at,
            } => {
                let mut parts = vec![kind_name(*kind), reason.as_deref().unwrap_or("")];
                parts.extend(run_ids.iter().map(String::as_str));
                Note::Park {
                    digest: digest(parts),
                    ended_at: ended_at.clone(),
                }
            }
            Need::ScriptWait { step_id, since_at } => {
                Note::ScriptWait(digest([step_id.as_str(), since_at.as_str()]))
            }
        }
    }

    /// Whether `need` is still what this notes, A gate is still noted when its
    /// step is one of the noted ones, and a park when its digest is the same and its run didn't end
    /// again: a run with no end time on one side counts as the same, since one resumed outside the
    /// queue is news only once it fails again.
    pub(super) fn matches(&self, need: &Need) -> bool {
        match (self, need) {
            (Note::Gate(steps), Need::Gate { step_id }) => steps.contains(step_id),
            (
                Note::Park { digest, ended_at },
                Need::Park {
                    ended_at: now_ended_at,
                    ..
                },
            ) => {
                let Note::Park {
                    digest: now_digest, ..
                } = Note::of(need)
                else {
                    return false;
                };
                let ended_again =
                    ended_at.is_some() && now_ended_at.is_some() && ended_at != now_ended_at;
                *digest == now_digest && !ended_again
            }
            (Note::Hold(_), Need::Hold { .. }) | (Note::ScriptWait(_), Need::ScriptWait { .. }) => {
                *self == Note::of(need)
            }
            _ => false,
        }
    }
}
