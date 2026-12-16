//! The [`WaitSource`] trait and [`collect_waits`], which gathers every source's waits.

use rusqlite::Connection;

use crate::error::Result;

use super::types::{parse_since, Subject, Wait};

/// Something that knows what its work waits on: queue items, run gates, agent questions.
pub trait WaitSource {
    fn waits(&self, conn: &Connection) -> Result<Vec<(Subject, Wait)>>;
}

/// Gather the waits of every source: person requests first, oldest first by `since`, then
/// resource waits in the order the sources gave them. A `since` that can't be read sorts
/// last, and ties keep source order. A source that fails is logged and skipped, so one
/// broken source can't empty the list.
pub fn collect_waits(
    conn: &Connection,
    sources: &[&dyn WaitSource],
) -> Result<Vec<(Subject, Wait)>> {
    let mut people = Vec::new();
    let mut resources = Vec::new();
    for source in sources {
        let waits = match source.waits(conn) {
            Ok(w) => w,
            Err(e) => {
                tracing::warn!("a wait source failed and was skipped: {e}");
                continue;
            }
        };
        for (subject, wait) in waits {
            match wait {
                Wait::Person(ref r) => {
                    let since = parse_since(&r.since);
                    people.push((since, (subject, wait)));
                }
                Wait::Resource(_) => resources.push((subject, wait)),
            }
        }
    }
    // Stable sort: `None` (unreadable) after every time.
    people.sort_by(|(a, _), (b, _)| match (a, b) {
        (Some(a), Some(b)) => a.cmp(b),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => std::cmp::Ordering::Equal,
    });
    let mut out: Vec<_> = people.into_iter().map(|(_, w)| w).collect();
    out.extend(resources);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::ConductorError;
    use crate::waits::{PersonRequest, PersonRequestKind, ResourceWait};

    struct Fixed(Vec<(Subject, Wait)>);

    impl WaitSource for Fixed {
        fn waits(&self, _conn: &Connection) -> Result<Vec<(Subject, Wait)>> {
            Ok(self.0.clone())
        }
    }

    struct Broken;

    impl WaitSource for Broken {
        fn waits(&self, _conn: &Connection) -> Result<Vec<(Subject, Wait)>> {
            Err(ConductorError::Workflow("broken source".into()))
        }
    }

    fn run(id: &str) -> Subject {
        Subject::Run { id: id.into() }
    }

    fn person(id: &str, since: &str) -> (Subject, Wait) {
        let kind = PersonRequestKind::Gate;
        (
            run(id),
            Wait::Person(PersonRequest {
                asks: kind.asks(),
                kind,
                subject: run(id),
                asker: None,
                since: since.into(),
                actions: Vec::new(),
                claim: None,
            }),
        )
    }

    fn resource(id: &str) -> (Subject, Wait) {
        (run(id), Wait::Resource(ResourceWait::PrChecks))
    }

    fn ids(waits: &[(Subject, Wait)]) -> Vec<String> {
        waits
            .iter()
            .map(|(s, _)| match s {
                Subject::Run { id } | Subject::QueueItem { id } | Subject::AgentRun { id } => {
                    id.clone()
                }
            })
            .collect()
    }

    fn conn() -> Connection {
        Connection::open_in_memory().unwrap()
    }

    #[test]
    fn person_requests_come_oldest_first_across_sources() {
        let a = Fixed(vec![
            person("a-new", "2026-12-15T12:00:00Z"),
            resource("a-res"),
            person("a-bad", "whenever"),
        ]);
        let b = Fixed(vec![
            resource("b-res"),
            person("b-old", "2026-12-15 09:00:00"),
            person("b-mid", "2026-12-15T10:00:00+00:00"),
        ]);
        let got = collect_waits(&conn(), &[&a, &b]).unwrap();
        assert_eq!(
            ids(&got),
            ["b-old", "b-mid", "a-new", "a-bad", "a-res", "b-res"]
        );
    }

    #[test]
    fn ties_keep_source_order() {
        let a = Fixed(vec![person("first", "2026-12-15T10:00:00Z")]);
        let b = Fixed(vec![person("second", "2026-12-15 10:00:00")]);
        let got = collect_waits(&conn(), &[&a, &b]).unwrap();
        assert_eq!(ids(&got), ["first", "second"]);
    }

    #[test]
    fn a_failing_source_is_skipped() {
        let a = Fixed(vec![person("a", "2026-12-15T10:00:00Z")]);
        let b = Fixed(vec![resource("b")]);
        let got = collect_waits(&conn(), &[&a, &Broken, &b]).unwrap();
        assert_eq!(ids(&got), ["a", "b"]);
    }

    #[test]
    fn no_sources_give_no_waits() {
        assert!(collect_waits(&conn(), &[]).unwrap().is_empty());
    }
}
