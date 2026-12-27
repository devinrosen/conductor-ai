//! What an earlier wait reported: `queue wait --since <cursor>` (#4517).
//!
//! Every result of a wait carries a cursor ([`CursorBuilder`]): what it reported each item for
//! ([`Note`]), the items over the cost cap it reported, by their runs and the cap, and the held
//! base branches it reported, by their hold. A wait given that cursor ([`Seen::decode`]) doesn't
//! end for those again while they stay the same, so anything that changed since the cursor was
//! made, even before this wait started, ends it at once. Unlike `--ignore`, it leaves the item
//! in the caller's hands (#4473).
//!
//! The cursor holds everything it needs: `c1.` and the base64url of its JSON. Nothing is stored.
//! Slow and stalled steps, the usage hold and the disk space hold aren't in it: each is reported
//! once by its own claim, whoever waits.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use chrono::{DateTime, Utc};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};

use super::need::{digest, Need, Note, Noted};
use super::QueueWaitItem;
use crate::error::{ConductorError, Result};
use crate::queue::branch_suites::BranchSuitesStatus;
use crate::queue::readiness::waiting_person_gates;
use crate::queue::QueueItem;
use crate::workflow::WaitGateSummary;

/// What starts every cursor: its format's version.
const PREFIX: &str = "c1.";

/// An item over the cost cap, as reported: its ID, the digest of its runs, and the cap.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct CostNote(String, String, String);

impl CostNote {
    pub(super) fn of(item: &QueueItem, cap: f64) -> Self {
        let runs = item.run_ids();
        CostNote(
            item.id.clone(),
            digest(runs.iter().map(String::as_str)),
            cap.to_string(),
        )
    }
}

/// A held base branch, as reported: its repo, base branch, held commit and when it was held.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct SuiteNote(String, String, String, String);

impl SuiteNote {
    fn of(row: &BranchSuitesStatus) -> Option<Self> {
        let hold = row.hold.as_ref()?;
        Some(SuiteNote(
            row.repo.clone(),
            row.base_branch.clone(),
            hold.sha.clone(),
            hold.held_since.clone(),
        ))
    }
}

/// A cursor, as its JSON holds it.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Cursor {
    #[serde(rename = "i", default)]
    items: BTreeMap<String, Note>,
    #[serde(rename = "c", default)]
    costs: Vec<CostNote>,
    #[serde(rename = "b", default)]
    suites: Vec<SuiteNote>,
}

impl Cursor {
    fn encode(&self) -> String {
        // A map of strings and lists can't fail to serialize.
        let json = serde_json::to_vec(self).unwrap_or_default();
        format!("{PREFIX}{}", URL_SAFE_NO_PAD.encode(json))
    }

    fn decode(text: &str) -> Option<Self> {
        let bytes = URL_SAFE_NO_PAD.decode(text.strip_prefix(PREFIX)?).ok()?;
        serde_json::from_slice(&bytes).ok()
    }
}

/// What the cursor a wait was given reported.
#[derive(Debug, Default)]
pub(super) struct Seen {
    items: HashMap<String, Note>,
    costs: Vec<CostNote>,
    suites: Vec<SuiteNote>,
}

impl Seen {
    /// Read `cursor`; `None` has seen nothing. One that can't be read is an error that says to
    /// start without it.
    pub(super) fn decode(cursor: Option<&str>) -> Result<Self> {
        let Some(text) = cursor else {
            return Ok(Self::default());
        };
        let cursor = Cursor::decode(text.trim()).ok_or_else(|| {
            ConductorError::InvalidInput(
                "can't read the cursor given to --since (`since` of conductor_queue_wait): start \
                 the wait without --since, and pass the `cursor` of its result to the next one"
                    .to_string(),
            )
        })?;
        Ok(Self {
            items: cursor.items.into_iter().collect(),
            costs: cursor.costs,
            suites: cursor.suites,
        })
    }

    /// Compare what `item`, with the oldest open gate `gate`, needs a person for at `now` with
    /// what the cursor reported of it, and drop the note when that is over, as
    /// [`Ignores::check`](super::ignore::Ignores::check) does. An open gate whose step the cursor
    /// didn't report, beside a reported one, is [`Noted::ButGate`].
    pub(super) fn check(
        &mut self,
        conn: &Connection,
        item: &QueueItem,
        gate: Option<&WaitGateSummary>,
        now: DateTime<Utc>,
    ) -> Result<Noted> {
        let Some(note) = self.items.get(&item.id) else {
            return Ok(Noted::No);
        };
        let need = Need::of(conn, item, gate, now)?;
        if !need.is_some_and(|need| note.matches(&need)) {
            self.items.remove(&item.id);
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

    /// Whether the cursor reported `item` over `cap`, with the runs it has now.
    pub(super) fn over_cost_seen(&self, item: &QueueItem, cap: f64) -> bool {
        self.costs.contains(&CostNote::of(item, cap))
    }

    /// The notes of the items of `items` the cursor reported over `cap`, with the runs they have
    /// now: kept as they are while the wait doesn't read the costs.
    pub(super) fn cost_notes_of(&self, items: &[QueueItem], cap: f64) -> Vec<CostNote> {
        items
            .iter()
            .map(|item| CostNote::of(item, cap))
            .filter(|note| self.costs.contains(note))
            .collect()
    }

    /// Whether the cursor reported the hold of the base branch `row`.
    pub(super) fn suite_seen(&self, row: &BranchSuitesStatus) -> bool {
        SuiteNote::of(row).is_some_and(|note| self.suites.contains(&note))
    }

    /// Whether the cursor reported a held base branch.
    pub(super) fn has_suites(&self) -> bool {
        !self.suites.is_empty()
    }
}

/// The cursor a wait returns: what it reports, and what it lists as reported before.
#[derive(Debug, Default)]
pub(super) struct CursorBuilder {
    cursor: Cursor,
}

impl CursorBuilder {
    /// Note what the listed `w` needs a person for at `now`. For a gate, the steps `seen` noted
    /// that are still open stay noted beside the listed one. It only reads.
    pub(super) fn note_item(
        &mut self,
        conn: &Connection,
        seen: &Seen,
        w: &QueueWaitItem,
        now: DateTime<Utc>,
    ) -> Result<()> {
        let Some(need) = Need::of(conn, &w.item, w.waiting_gate.as_ref(), now)? else {
            return Ok(());
        };
        let mut note = Note::of(&need);
        if let (Note::Gate(steps), Some(Note::Gate(before))) =
            (&mut note, seen.items.get(&w.item.id))
        {
            let open: BTreeSet<String> = waiting_person_gates(conn, &w.item)?
                .into_iter()
                .map(|g| g.step_id)
                .collect();
            steps.extend(before.intersection(&open).cloned());
        }
        match (self.cursor.items.get_mut(&w.item.id), note) {
            (Some(Note::Gate(steps)), Note::Gate(more)) => steps.extend(more),
            (Some(_), _) => {}
            (None, note) => {
                self.cursor.items.insert(w.item.id.clone(), note);
            }
        }
        Ok(())
    }

    /// Note that `item` is reported over `cap`.
    pub(super) fn note_cost(&mut self, item: &QueueItem, cap: f64) {
        self.add_cost(CostNote::of(item, cap));
    }

    pub(super) fn add_cost(&mut self, note: CostNote) {
        if !self.cursor.costs.contains(&note) {
            self.cursor.costs.push(note);
        }
    }

    /// Note that the base branch `row` is reported held.
    pub(super) fn note_suite(&mut self, row: &BranchSuitesStatus) {
        if let Some(note) = SuiteNote::of(row) {
            if !self.cursor.suites.contains(&note) {
                self.cursor.suites.push(note);
            }
        }
    }

    pub(super) fn encode(&self) -> String {
        self.cursor.encode()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cursor_reads_back_as_it_was_made() {
        let mut cursor = Cursor::default();
        cursor.items.insert(
            "item-a".into(),
            Note::Gate(BTreeSet::from(["step-1".into(), "step-2".into()])),
        );
        cursor
            .items
            .insert("item-b".into(), Note::Hold("abcd".into()));
        cursor.items.insert(
            "item-c".into(),
            Note::Park {
                digest: "ef01".into(),
                ended_at: Some("2026-01-01T00:00:00Z".into()),
            },
        );
        cursor
            .costs
            .push(CostNote("item-d".into(), "1234".into(), "2.5".into()));
        cursor.suites.push(SuiteNote(
            "alpha".into(),
            "main".into(),
            "abc123".into(),
            "2026-01-01T00:00:00Z".into(),
        ));
        let text = cursor.encode();
        assert!(text.starts_with("c1."), "{text}");
        assert!(
            text[3..]
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'),
            "{text}"
        );
        let seen = Seen::decode(Some(&text)).unwrap();
        assert_eq!(seen.items.len(), 3);
        assert_eq!(seen.items["item-b"], Note::Hold("abcd".into()));
        assert_eq!(seen.costs, cursor.costs);
        assert_eq!(seen.suites, cursor.suites);

        // One that saw nothing reads too, and so does no cursor.
        let empty = Cursor::default().encode();
        assert!(Seen::decode(Some(&empty)).unwrap().items.is_empty());
        assert!(Seen::decode(None).unwrap().items.is_empty());
    }

    #[test]
    fn a_cursor_that_cant_be_read_is_an_error_that_says_to_start_without_one() {
        let not_json = format!("c1.{}", URL_SAFE_NO_PAD.encode(b"not json"));
        let other_version = format!("c9.{}", URL_SAFE_NO_PAD.encode(b"{}"));
        for bad in [
            "",
            "junk",
            "c1.",
            "c1.!!!",
            not_json.as_str(),
            other_version.as_str(),
        ] {
            let err = Seen::decode(Some(bad)).unwrap_err();
            assert!(
                matches!(err, ConductorError::InvalidInput(_)),
                "{bad}: {err}"
            );
            assert!(
                err.to_string().contains("start the wait without --since"),
                "{bad}: {err}"
            );
        }
    }

    #[test]
    fn a_note_matches_the_same_need_only() {
        let park = |reason: &str, runs: &[&str], ended: Option<&str>| Need::Park {
            kind: crate::queue::parking::ParkKind::Failed,
            reason: Some(reason.into()),
            run_ids: runs.iter().map(|r| r.to_string()).collect(),
            ended_at: ended.map(str::to_string),
        };
        let noted = Note::of(&park("broke", &["run1"], Some("01:00")));
        assert!(noted.matches(&park("broke", &["run1"], Some("01:00"))));
        // A run resumed outside the queue is news only once it ends again.
        assert!(noted.matches(&park("broke", &["run1"], None)));
        assert!(!noted.matches(&park("broke", &["run1"], Some("02:00"))));
        assert!(!noted.matches(&park("broke", &["run2"], Some("01:00"))));
        assert!(!noted.matches(&park("broke again", &["run1"], Some("01:00"))));

        let hold = |run: &str| Need::Hold {
            run_id: Some(run.into()),
            fingerprint: Some("fp".into()),
        };
        assert!(Note::of(&hold("check1")).matches(&hold("check1")));
        assert!(!Note::of(&hold("check1")).matches(&hold("check2")));

        let gate = |step: &str| Need::Gate {
            step_id: step.into(),
        };
        assert!(Note::of(&gate("a")).matches(&gate("a")));
        assert!(!Note::of(&gate("a")).matches(&gate("b")));
        assert!(!Note::of(&gate("a")).matches(&hold("check1")));
    }
}
