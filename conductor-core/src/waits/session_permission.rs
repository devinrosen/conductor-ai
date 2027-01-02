//! [`SessionPermissionSource`]: Claude sessions that wait for a person to allow a tool (#4802).
//!
//! A permission request is a `feedback_requests` row with `status = 'pending'` on an interactive
//! agent run (runtime `interactive`) in `waiting_for_feedback`: only the session hook makes such
//! rows now. Agents of workflow steps no longer ask (#4829), so a pending row of a run that isn't
//! interactive is one an agent left before 0.56.0, and isn't listed. The agent run is the `asker`.
//! The subject is the root of the workflow run tree the agent run works for, when it works for
//! one, else the agent run itself. Nothing in conductor answers the request, so it has no actions.

use std::collections::HashMap;

use rusqlite::{named_params, Connection};

use crate::error::Result;
use crate::workflow::{ROOTS_TREE_CTE, RUN_TREE_CTE};

use super::run_gate::roots_of;
use super::source::WaitSource;
use super::types::{PersonRequest, PersonRequestKind, Subject, Wait};

/// Every pending permission request of a Claude session, as a
/// [`PersonRequestKind::Permission`] request.
pub struct SessionPermissionSource;

impl WaitSource for SessionPermissionSource {
    fn waits(&self, conn: &Connection) -> Result<Vec<(Subject, Wait)>> {
        pending_requests(conn, None)?
            .into_iter()
            .map(|r| Ok((r.subject.clone(), Wait::Person(r))))
            .collect()
    }
}

/// The workflow run an agent run `a` works for: the newest step that started it. Shared by the
/// listing and the run-wait gate, which must name the same request and subject.
const OWNER_SQL: &str = "(SELECT ws.workflow_run_id FROM workflow_run_steps ws \
                          WHERE ws.child_run_id = a.id \
                          ORDER BY datetime(ws.started_at) DESC, ws.rowid DESC LIMIT 1)";

/// The rows that are a pending permission request: a pending request of an interactive agent run
/// that waits for feedback. Binds `:runtime`.
const PENDING_FROM_WHERE: &str = "FROM feedback_requests f \
                                  JOIN agent_runs a ON a.id = f.run_id \
                                  WHERE f.status = 'pending' AND a.status = 'waiting_for_feedback' \
                                    AND a.runtime = :runtime";

/// The pending permission requests, oldest first: all of them, or with `tree_root` only those of
/// agent runs that work for a step in that workflow run's tree.
pub(super) fn pending_requests(
    conn: &Connection,
    tree_root: Option<&str>,
) -> Result<Vec<PersonRequest>> {
    let base = format!(
        "SELECT a.id, f.created_at, {OWNER_SQL}
         {PENDING_FROM_WHERE}"
    );
    type Row = (String, String, Option<String>);
    let map =
        |r: &rusqlite::Row<'_>| -> rusqlite::Result<Row> { Ok((r.get(0)?, r.get(1)?, r.get(2)?)) };
    let runtime = crate::agent::INTERACTIVE_RUNTIME;
    let rows: Vec<Row> = match tree_root {
        None => {
            let sql = format!("{base} ORDER BY datetime(f.created_at), f.id");
            crate::db::query_collect(conn, &sql, named_params! { ":runtime": runtime }, map)?
        }
        Some(root) => {
            let sql = format!(
                "{RUN_TREE_CTE}
                 {base}
                   AND EXISTS (SELECT 1 FROM workflow_run_steps ws
                               WHERE ws.child_run_id = a.id
                                 AND ws.workflow_run_id IN (SELECT id FROM tree))
                 ORDER BY datetime(f.created_at), f.id"
            );
            crate::db::query_collect(
                conn,
                &sql,
                named_params! { ":root": root, ":runtime": runtime },
                map,
            )?
        }
    };
    // The roots of every owner, in one query.
    let owners: Vec<&str> = rows
        .iter()
        .filter_map(|(_, _, owner)| owner.as_deref())
        .collect();
    let roots = roots_of(conn, &owners)?;
    Ok(rows
        .into_iter()
        .map(|(agent_run_id, created_at, owner)| {
            let subject = match owner {
                Some(run_id) => Subject::Run {
                    id: roots.get(&run_id).cloned().unwrap_or(run_id),
                },
                None => Subject::AgentRun {
                    id: agent_run_id.clone(),
                },
            };
            request_for(subject, agent_run_id, created_at)
        })
        .collect())
}

/// The oldest pending permission request in the tree of each of the runs `roots`, by root, as
/// `pending_requests(conn, Some(root))` gives it first, in one query (#4495). A root whose tree
/// has none isn't in the map.
pub(crate) fn first_requests_in_trees(
    conn: &Connection,
    roots: &[String],
) -> Result<HashMap<String, PersonRequest>> {
    let mut out = HashMap::new();
    if roots.is_empty() {
        return Ok(out);
    }
    // The owner and the filter are those of `pending_requests`, and the root of the owner's tree
    // is as `root_run_id` finds it.
    let sql = format!(
        "{ROOTS_TREE_CTE},
         asked(agent_run_id, created_at, request_id, owner) AS (
           SELECT a.id, f.created_at, f.id, {OWNER_SQL}
           {PENDING_FROM_WHERE}
         ),
         up(owner, id, parent, depth) AS (
           SELECT r.id, r.id, r.parent_workflow_run_id, 0 FROM workflow_runs r
           WHERE r.id IN (SELECT owner FROM asked)
           UNION ALL
           SELECT u.owner, r.id, r.parent_workflow_run_id, u.depth + 1
           FROM workflow_runs r JOIN up u ON r.id = u.parent
           WHERE u.depth < 64
         ),
         owner_root(owner, root) AS (
           SELECT owner, id FROM (
             SELECT owner, id,
                    ROW_NUMBER() OVER (PARTITION BY owner ORDER BY depth DESC) AS n
             FROM up
           ) WHERE n = 1
         )
         SELECT t.root, q.agent_run_id, q.created_at, q.owner, o.root
         FROM (SELECT DISTINCT root, id FROM tree) t
         JOIN workflow_run_steps ws ON ws.workflow_run_id = t.id
         JOIN asked q ON q.agent_run_id = ws.child_run_id
         LEFT JOIN owner_root o ON o.owner = q.owner
         GROUP BY t.root, q.request_id
         ORDER BY datetime(q.created_at), q.request_id"
    );
    type Row = (String, String, String, Option<String>, Option<String>);
    let roots_json = serde_json::json!(roots).to_string();
    let rows: Vec<Row> = crate::db::query_collect(
        conn,
        &sql,
        named_params! {
            ":roots": roots_json,
            ":runtime": crate::agent::INTERACTIVE_RUNTIME,
        },
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
    )?;
    for (root, agent_run_id, created_at, owner, owner_root) in rows {
        if out.contains_key(&root) {
            continue;
        }
        let subject = match owner {
            Some(owner) => Subject::Run {
                id: owner_root.unwrap_or(owner),
            },
            None => Subject::AgentRun {
                id: agent_run_id.clone(),
            },
        };
        out.insert(root, request_for(subject, agent_run_id, created_at));
    }
    Ok(out)
}

/// The request of a pending permission request of the session `agent_run_id`. Nothing in
/// conductor answers it, so it has no actions.
fn request_for(subject: Subject, agent_run_id: String, since: String) -> PersonRequest {
    PersonRequest::new(
        PersonRequestKind::Permission,
        subject,
        Some(Subject::AgentRun { id: agent_run_id }),
        since,
        vec![],
        None,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_helpers::{
        insert_pending_request, insert_pre_upgrade_question, insert_test_agent_run, setup_db,
    };
    use crate::waits::run_gate::test_support::run;

    fn ask(conn: &Connection, agent_run_id: &str) -> String {
        insert_test_agent_run(conn, agent_run_id, "w1");
        insert_pending_request(conn, agent_run_id, "Allow Bash?", "2026-12-16T10:00:01Z")
    }

    fn requests(conn: &Connection) -> Vec<PersonRequest> {
        SessionPermissionSource
            .waits(conn)
            .unwrap()
            .into_iter()
            .map(|(subject, wait)| match wait {
                Wait::Person(r) => {
                    assert_eq!(r.subject, subject);
                    r
                }
                Wait::Resource(w) => panic!("a permission request gave a resource wait: {w:?}"),
            })
            .collect()
    }

    fn agent(id: &str) -> Subject {
        Subject::AgentRun { id: id.into() }
    }

    #[test]
    fn a_sessions_pending_request_is_a_permission_with_no_actions() {
        let conn = setup_db();
        let (run_id, _) = crate::test_helpers::make_session_permission_request(
            &conn,
            "s1",
            "/tmp/ws/feat-test",
            "2027-01-01T18:02:11Z",
        );
        let got = requests(&conn);
        assert_eq!(got.len(), 1);
        let r = &got[0];
        assert_eq!(r.kind, PersonRequestKind::Permission);
        assert_eq!(
            r.asks,
            "This is a Claude session's permission request: answer it where the session runs."
        );
        assert_eq!(r.subject, agent(&run_id));
        assert_eq!(r.asker, Some(agent(&run_id)));
        assert!(r.actions.is_empty());
        assert_eq!(r.since, "2027-01-01T18:02:11Z");
    }

    #[test]
    fn a_pending_request_an_agent_left_before_the_upgrade_makes_no_request() {
        let conn = setup_db();
        run(&conn, "root", "ticket-to-pr", "running", None);
        insert_test_agent_run(&conn, "a1", "w1");
        insert_pre_upgrade_question(&conn, "a1", "Which base?", "2026-12-16T10:00:01Z");
        crate::test_helpers::insert_test_wf_step(
            &conn,
            "s1",
            "root",
            "plan",
            "actor",
            "running",
            0,
            "2026-12-16T10:00:00Z",
            Some("a1"),
            None,
        );
        assert!(requests(&conn).is_empty());
        assert!(pending_requests(&conn, Some("root")).unwrap().is_empty());
        assert!(first_requests_in_trees(&conn, &["root".to_string()])
            .unwrap()
            .is_empty());
    }

    #[test]
    fn a_request_of_a_steps_agent_run_is_the_root_runs_request() {
        let conn = setup_db();
        run(&conn, "root", "ticket-to-pr", "running", None);
        run(&conn, "child", "iterate-pr", "running", Some("root"));
        ask(&conn, "a1");
        crate::test_helpers::insert_test_wf_step(
            &conn,
            "s1",
            "child",
            "fix",
            "actor",
            "running",
            0,
            "2026-12-16T10:00:00Z",
            Some("a1"),
            None,
        );
        let got = requests(&conn);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].subject, Subject::Run { id: "root".into() });
        assert_eq!(got[0].asker, Some(agent("a1")));

        // The same request, looked for in the tree.
        assert_eq!(pending_requests(&conn, Some("root")).unwrap().len(), 1);
        assert_eq!(pending_requests(&conn, Some("child")).unwrap().len(), 1);
        run(&conn, "other", "ticket-to-pr", "running", None);
        assert!(pending_requests(&conn, Some("other")).unwrap().is_empty());
    }

    #[test]
    fn answered_dismissed_and_no_longer_waiting_requests_make_no_request() {
        let conn = setup_db();
        let answered = ask(&conn, "a1");
        conn.execute(
            "UPDATE feedback_requests SET status = 'responded', response = 'yes' WHERE id = ?1",
            [&answered],
        )
        .unwrap();
        let dismissed = ask(&conn, "a2");
        conn.execute(
            "UPDATE feedback_requests SET status = 'dismissed' WHERE id = ?1",
            [&dismissed],
        )
        .unwrap();
        // Still pending, but the agent run moved on.
        ask(&conn, "a3");
        conn.execute(
            "UPDATE agent_runs SET status = 'failed' WHERE id = 'a3'",
            [],
        )
        .unwrap();
        assert!(requests(&conn).is_empty());
    }
}
