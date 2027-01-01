//! [`AgentQuestionSource`]: questions agents asked that wait for a reply (#3925).
//!
//! A question is a `feedback_requests` row with `status = 'pending'` on an agent run in
//! `waiting_for_feedback`. The agent run is the `asker`. The subject is the root of the
//! workflow run tree the agent run works for, when it is a workflow step's agent, else the
//! agent run itself.
//!
//! The same rows are also a Claude session's permission requests (#4802): a pending request of
//! a run whose runtime is `interactive` is one, because only the session hook makes requests for
//! those runs. [`feedback_request_kind`] is that rule, and the source gives such a request as a
//! [`PersonRequestKind::Permission`], with no actions.

use std::collections::HashMap;

use rusqlite::{named_params, Connection};

use crate::error::Result;
use crate::workflow::{ROOTS_TREE_CTE, RUN_TREE_CTE};

use super::run_gate::roots_of;
use super::source::WaitSource;
use super::types::{ActionKind, PersonRequest, PersonRequestKind, RequestAction, Subject, Wait};

/// The kind of a pending feedback request of a run whose runtime is `runtime`: a Claude
/// session's permission request for an interactive run, which only the session hook asks
/// for, else an agent's question (#4802). The one place the rule is written.
pub fn feedback_request_kind(runtime: &str) -> PersonRequestKind {
    if runtime == crate::agent::INTERACTIVE_RUNTIME {
        PersonRequestKind::Permission
    } else {
        PersonRequestKind::Question
    }
}

/// Every pending agent question, as a [`PersonRequestKind::Question`] request, and every
/// Claude session's permission request, as a [`PersonRequestKind::Permission`] one.
pub struct AgentQuestionSource;

impl WaitSource for AgentQuestionSource {
    fn waits(&self, conn: &Connection) -> Result<Vec<(Subject, Wait)>> {
        pending_questions(conn, None)?
            .into_iter()
            .map(|r| Ok((r.subject.clone(), Wait::Person(r))))
            .collect()
    }
}

/// The pending questions, oldest first: all of them, or with `tree_root` only those of agent
/// runs that work for a step in that workflow run's tree.
pub(super) fn pending_questions(
    conn: &Connection,
    tree_root: Option<&str>,
) -> Result<Vec<PersonRequest>> {
    // The workflow run an agent run works for: the newest step that started it.
    let owner = "(SELECT ws.workflow_run_id FROM workflow_run_steps ws \
                  WHERE ws.child_run_id = a.id \
                  ORDER BY datetime(ws.started_at) DESC, ws.rowid DESC LIMIT 1)";
    let base = format!(
        "SELECT a.id, f.created_at, {owner}, a.runtime
         FROM feedback_requests f
         JOIN agent_runs a ON a.id = f.run_id
         WHERE f.status = 'pending' AND a.status = 'waiting_for_feedback'"
    );
    type Row = (String, String, Option<String>, String);
    let map = |r: &rusqlite::Row<'_>| -> rusqlite::Result<Row> {
        Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
    };
    let rows: Vec<Row> = match tree_root {
        None => {
            let sql = format!("{base} ORDER BY datetime(f.created_at), f.id");
            crate::db::query_collect(conn, &sql, rusqlite::params![], map)?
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
            crate::db::query_collect(conn, &sql, named_params! { ":root": root }, map)?
        }
    };
    // The roots of every owner, in one query.
    let owners: Vec<&str> = rows
        .iter()
        .filter_map(|(_, _, owner, _)| owner.as_deref())
        .collect();
    let roots = roots_of(conn, &owners)?;
    Ok(rows
        .into_iter()
        .map(|(agent_run_id, created_at, owner, runtime)| {
            let subject = match owner {
                Some(run_id) => Subject::Run {
                    id: roots.get(&run_id).cloned().unwrap_or(run_id),
                },
                None => Subject::AgentRun {
                    id: agent_run_id.clone(),
                },
            };
            request_for(
                feedback_request_kind(&runtime),
                subject,
                agent_run_id,
                created_at,
            )
        })
        .collect())
}

/// The oldest pending question in the tree of each of the runs `roots`, by root, as
/// `pending_questions(conn, Some(root))` gives it first, in one query (#4495). A root whose tree
/// has none isn't in the map.
pub(crate) fn first_questions_in_trees(
    conn: &Connection,
    roots: &[String],
) -> Result<HashMap<String, PersonRequest>> {
    let mut out = HashMap::new();
    if roots.is_empty() {
        return Ok(out);
    }
    // The owner as in `pending_questions`, and the root of its tree as `root_run_id` finds it.
    let sql = format!(
        "{ROOTS_TREE_CTE},
         asked(agent_run_id, created_at, request_id, owner, runtime) AS (
           SELECT a.id, f.created_at, f.id,
                  (SELECT ws.workflow_run_id FROM workflow_run_steps ws
                   WHERE ws.child_run_id = a.id
                   ORDER BY datetime(ws.started_at) DESC, ws.rowid DESC LIMIT 1),
                  a.runtime
           FROM feedback_requests f
           JOIN agent_runs a ON a.id = f.run_id
           WHERE f.status = 'pending' AND a.status = 'waiting_for_feedback'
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
         SELECT t.root, q.agent_run_id, q.created_at, q.owner, o.root, q.runtime
         FROM (SELECT DISTINCT root, id FROM tree) t
         JOIN workflow_run_steps ws ON ws.workflow_run_id = t.id
         JOIN asked q ON q.agent_run_id = ws.child_run_id
         LEFT JOIN owner_root o ON o.owner = q.owner
         GROUP BY t.root, q.request_id
         ORDER BY datetime(q.created_at), q.request_id"
    );
    type Row = (
        String,
        String,
        String,
        Option<String>,
        Option<String>,
        String,
    );
    let roots_json = serde_json::json!(roots).to_string();
    let rows: Vec<Row> =
        crate::db::query_collect(conn, &sql, named_params! { ":roots": roots_json }, |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
            ))
        })?;
    for (root, agent_run_id, created_at, owner, owner_root, runtime) in rows {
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
        out.insert(
            root,
            request_for(
                feedback_request_kind(&runtime),
                subject,
                agent_run_id,
                created_at,
            ),
        );
    }
    Ok(out)
}

/// The request of a pending feedback request of `kind`, asked by `agent_run_id`. A question can
/// be replied to; nothing in conductor answers a session's permission request, so it has no
/// actions.
fn request_for(
    kind: PersonRequestKind,
    subject: Subject,
    agent_run_id: String,
    since: String,
) -> PersonRequest {
    let actions = match kind {
        PersonRequestKind::Permission => vec![],
        _ => vec![RequestAction {
            action: ActionKind::Reply,
            does: format!(
                "Replies to the agent's question, and the agent goes on: \
                 `conductor_submit_agent_feedback` with run_id `{agent_run_id}`."
            ),
        }],
    };
    PersonRequest::new(
        kind,
        subject,
        Some(Subject::AgentRun { id: agent_run_id }),
        since,
        actions,
        None,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::AgentManager;
    use crate::test_helpers::{insert_test_agent_run, setup_db};
    use crate::waits::run_gate::test_support::run;

    fn ask(conn: &Connection, agent_run_id: &str) -> String {
        insert_test_agent_run(conn, agent_run_id, "w1");
        AgentManager::new(conn)
            .request_feedback(agent_run_id, "Which base?", None)
            .unwrap()
            .id
    }

    fn requests(conn: &Connection) -> Vec<PersonRequest> {
        AgentQuestionSource
            .waits(conn)
            .unwrap()
            .into_iter()
            .map(|(subject, wait)| match wait {
                Wait::Person(r) => {
                    assert_eq!(r.subject, subject);
                    r
                }
                Wait::Resource(w) => panic!("a question gave a resource wait: {w:?}"),
            })
            .collect()
    }

    fn agent(id: &str) -> Subject {
        Subject::AgentRun { id: id.into() }
    }

    #[test]
    fn a_pending_question_is_a_question_asked_by_its_agent_run() {
        let conn = setup_db();
        ask(&conn, "a1");
        let got = requests(&conn);
        assert_eq!(got.len(), 1);
        let r = &got[0];
        assert_eq!(r.kind, PersonRequestKind::Question);
        assert_eq!(r.asks, PersonRequestKind::Question.asks());
        assert_eq!(r.asker, Some(agent("a1")));
        assert_eq!(r.subject, agent("a1"));
        assert_eq!(r.claim, None);
        assert_eq!(r.actions.len(), 1);
        assert_eq!(r.actions[0].action, ActionKind::Reply);
        assert!(!r.since.is_empty());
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
            "A Claude session waits for a permission: answer it where the session runs."
        );
        assert_eq!(r.subject, agent(&run_id));
        assert_eq!(r.asker, Some(agent(&run_id)));
        assert!(r.actions.is_empty());
        assert_eq!(r.since, "2027-01-01T18:02:11Z");
        assert_eq!(
            feedback_request_kind("interactive"),
            PersonRequestKind::Permission
        );
        assert_eq!(feedback_request_kind("claude"), PersonRequestKind::Question);
    }

    #[test]
    fn a_workflow_agents_question_is_the_root_runs_request() {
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

        // The same question, looked for in the tree.
        assert_eq!(pending_questions(&conn, Some("root")).unwrap().len(), 1);
        assert_eq!(pending_questions(&conn, Some("child")).unwrap().len(), 1);
        run(&conn, "other", "ticket-to-pr", "running", None);
        assert!(pending_questions(&conn, Some("other")).unwrap().is_empty());
    }

    #[test]
    fn answered_dismissed_and_no_longer_waiting_questions_make_no_request() {
        let conn = setup_db();
        let mgr = AgentManager::new(&conn);
        let answered = ask(&conn, "a1");
        mgr.submit_feedback(&answered, "main").unwrap();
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
