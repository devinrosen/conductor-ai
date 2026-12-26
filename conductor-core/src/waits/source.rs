//! The [`WaitSource`] trait and [`collect_waits`], which gathers every source's waits.

use rusqlite::Connection;

use crate::error::{ConductorError, Result};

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
    gather(conn, sources, |e| {
        tracing::warn!("a wait source failed and was skipped: {e}");
        Ok(())
    })
}

/// [`collect_waits`], but the first source that fails fails the whole list: for a caller that
/// would rather show nothing than too few requests.
pub fn try_collect_waits(
    conn: &Connection,
    sources: &[&dyn WaitSource],
) -> Result<Vec<(Subject, Wait)>> {
    gather(conn, sources, Err)
}

/// Gather and order the waits. `on_error` gets a failing source's error: `Ok` skips the source,
/// `Err` fails the list.
fn gather(
    conn: &Connection,
    sources: &[&dyn WaitSource],
    on_error: impl Fn(ConductorError) -> Result<()>,
) -> Result<Vec<(Subject, Wait)>> {
    let mut people = Vec::new();
    let mut resources = Vec::new();
    for source in sources {
        let waits = match source.waits(conn) {
            Ok(w) => w,
            Err(e) => {
                on_error(e)?;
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
        (
            run(id),
            Wait::Person(PersonRequest::new(
                PersonRequestKind::Gate,
                run(id),
                None,
                since.into(),
                Vec::new(),
                None,
            )),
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
                Subject::Branch { base, .. } => base.clone(),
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
    fn a_failing_source_fails_the_strict_list() {
        let a = Fixed(vec![person("a", "2026-12-15T10:00:00Z")]);
        let b = Fixed(vec![resource("b")]);
        assert!(try_collect_waits(&conn(), &[&a, &Broken, &b]).is_err());
        let got = try_collect_waits(&conn(), &[&b, &a]).unwrap();
        assert_eq!(ids(&got), ["a", "b"]);
    }

    #[test]
    fn no_sources_give_no_waits() {
        assert!(collect_waits(&conn(), &[]).unwrap().is_empty());
    }
}
