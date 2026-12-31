//! The causes of a stretch with nothing running that last a while (#4700): a usage hold, a pause
//! of the queue and a wait for a release. Each is a list of times with a label. Inside a stretch
//! they are layered in that order, so an earlier one wins where they overlap. When together they
//! cover the stretch, but for at most [`TOLERANCE`] at a time, the stretch is split where the
//! cause changes; otherwise the report's other rules label it whole.

use chrono::{DateTime, Utc};
use runkon_stats::{interval, Interval};

use super::{Ticket, TOLERANCE};
use crate::queue::pause::names_ticket;
use crate::queue::pause_log::PauseSpan;

/// The label of a stretch that a usage hold covers.
pub(super) const USAGE_LIMIT: &str = "usage limit";

/// Times with the label of their cause.
pub(super) type Pieces = Vec<(Interval, String)>;

/// What an item of the milestone waited for before it could start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ReleaseWait {
    /// It was added without `--after-release`.
    NotWaiting,
    /// It waited for release `version` from when it was queued until `until`, when the runner
    /// saw the release ship; `None` while it still waits.
    Waits {
        version: String,
        until: Option<DateTime<Utc>>,
    },
    /// Its release shipped before #4700, which wrote no time: when its wait ended isn't known.
    EndUnknown,
}

/// An item of the milestone, with what it waited for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ItemWait {
    /// Its ticket's ID, as [`Ticket::id`].
    pub(super) ticket_id: String,
    /// When it was queued.
    pub(super) queued: DateTime<Utc>,
    pub(super) wait: ReleaseWait,
}

impl ItemWait {
    /// The wait of an item queued at `queued`, from its `after_release`, in `state`. `None` for
    /// an item whose release didn't ship and that is over (cancelled while it waited): it is left
    /// out.
    pub(super) fn of(
        ticket_id: &str,
        queued: DateTime<Utc>,
        after_release: Option<&crate::queue::runkon::item::AfterRelease>,
        state: crate::queue::QueueState,
    ) -> Option<Self> {
        let wait = match after_release {
            None => ReleaseWait::NotWaiting,
            Some(release) if release.shipped => match release.shipped_at {
                Some(at) => ReleaseWait::Waits {
                    version: release.version.clone(),
                    until: Some(at),
                },
                None => ReleaseWait::EndUnknown,
            },
            Some(_) if state.is_finished() => return None,
            Some(release) => ReleaseWait::Waits {
                version: release.version.clone(),
                until: None,
            },
        };
        Some(ItemWait {
            ticket_id: ticket_id.to_string(),
            queued,
            wait,
        })
    }
}

/// The times within `window` in which every item of the milestone that hadn't ended waited for
/// the same release, labelled `waits for release <version>`. An item hasn't ended from when it was
/// queued until its ticket merged. A time with no such item, or with one that didn't wait, or
/// whose wait has no known end, has no label.
pub(super) fn release_waits(waits: &[ItemWait], tickets: &[Ticket], window: Interval) -> Pieces {
    let merged = |wait: &ItemWait| {
        tickets
            .iter()
            .find(|t| t.id == wait.ticket_id)
            .and_then(|t| t.merged)
    };
    let mut bounds = vec![window.start, window.end];
    for wait in waits {
        bounds.push(wait.queued);
        bounds.extend(merged(wait));
        if let ReleaseWait::Waits {
            until: Some(until), ..
        } = &wait.wait
        {
            bounds.push(*until);
        }
    }
    bounds.retain(|at| *at >= window.start && *at <= window.end);
    bounds.sort();
    bounds.dedup();

    let mut pieces: Pieces = Vec::new();
    for pair in bounds.windows(2) {
        let (from, to) = (pair[0], pair[1]);
        let present = waits
            .iter()
            .filter(|wait| wait.queued <= from && merged(wait).is_none_or(|at| at > from));
        let mut version: Option<&str> = None;
        let mut all_wait = false;
        for wait in present {
            match &wait.wait {
                ReleaseWait::Waits { version: v, until }
                    if until.is_none_or(|until| until > from)
                        && version.is_none_or(|seen| seen == v.as_str()) =>
                {
                    version = Some(v.as_str());
                    all_wait = true;
                }
                _ => {
                    all_wait = false;
                    break;
                }
            }
        }
        let Some(version) = version.filter(|_| all_wait) else {
            continue;
        };
        let label = format!("waits for release {version}");
        match pieces.last_mut() {
            Some((last, seen)) if last.end == from && *seen == label => {
                *last = Interval::new(last.start, to);
            }
            _ => pieces.push((Interval::new(from, to), label)),
        }
    }
    pieces
}

/// The times within `window` that the queue was paused, labelled `paused: <reason>`, or `paused`
/// without a reason. A pause in force ends at the window's end. A pause that left out a ticket of
/// the milestone (`--except`) didn't hold it, and doesn't count; `repo_slug` and `tickets` name
/// them.
pub(super) fn pause_pieces(
    spans: &[PauseSpan],
    repo_slug: &str,
    tickets: &[Ticket],
    window: Interval,
) -> Pieces {
    let labels: Vec<String> = tickets
        .iter()
        .map(|t| format!("{repo_slug}#{}", t.source_id))
        .collect();
    spans
        .iter()
        .filter(|span| {
            !span
                .except
                .iter()
                .any(|spec| labels.iter().any(|label| names_ticket(spec, label)))
        })
        .filter_map(|span| {
            let held = Interval::new(span.from, span.to.unwrap_or(window.end));
            let held = held.intersection(&window).filter(|iv| !iv.is_empty())?;
            Some((held, pause_label(span.reason.as_deref())))
        })
        .collect()
}

/// `paused: <reason>`, with the reason's whitespace made single spaces, or `paused`.
fn pause_label(reason: Option<&str>) -> String {
    let words: Vec<&str> = reason.unwrap_or_default().split_whitespace().collect();
    if words.is_empty() {
        "paused".to_string()
    } else {
        format!("paused: {}", words.join(" "))
    }
}

/// The parts of `stretch` that `layers` cover, oldest first: each layer only where no earlier
/// layer, nor an earlier time of its own, covers it already.
pub(super) fn layered(stretch: Interval, layers: &[&[(Interval, String)]]) -> Pieces {
    let mut taken: Vec<Interval> = Vec::new();
    let mut pieces: Pieces = Vec::new();
    for layer in layers {
        for (span, label) in layer.iter() {
            let inside = interval::clip(&[*span], stretch);
            for part in interval::subtract(&inside, &taken) {
                pieces.push((part, label.clone()));
                taken.push(part);
            }
        }
    }
    pieces.sort_by_key(|(part, _)| part.start);
    pieces
}

/// `stretch` split into one part for each of `pieces`, from [`layered`], with neighbours of the
/// same label as one. `None` when the pieces leave more than [`TOLERANCE`] of it uncovered at a
/// time: a gap of at most that goes to the piece before it, or at the start to the first one.
pub(super) fn split(stretch: Interval, pieces: &[(Interval, String)]) -> Option<Pieces> {
    if pieces.is_empty() {
        return None;
    }
    let covered: Vec<Interval> = pieces.iter().map(|(part, _)| *part).collect();
    let gaps = interval::subtract(&[stretch], &covered);
    if gaps.iter().any(|gap| gap.duration() > TOLERANCE) {
        return None;
    }
    let mut parts: Pieces = Vec::new();
    for (at, (_, label)) in pieces.iter().enumerate() {
        let end = pieces
            .get(at + 1)
            .map_or(stretch.end, |(next, _)| next.start);
        match parts.last_mut() {
            Some((last, seen)) if seen == label => *last = Interval::new(last.start, end),
            Some((last, _)) => {
                let start = last.end;
                parts.push((Interval::new(start, end), label.clone()));
            }
            None => parts.push((Interval::new(stretch.start, end), label.clone())),
        }
    }
    Some(parts)
}
