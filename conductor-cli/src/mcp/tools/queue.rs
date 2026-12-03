use conductor_core::queue::runner;
use conductor_core::queue::{self, AddSource, GhMergeLookup, MergeLookup};
use conductor_core::Conductor;
use rmcp::model::CallToolResult;
use serde_json::Value;

use crate::mcp::helpers::{get_arg, get_bool_arg, get_list_arg, tool_err, tool_ok};

pub(super) fn tool_queue_status(conductor: &Conductor) -> CallToolResult {
    queue_status(conductor, &GhMergeLookup::new())
}

/// Refresh readiness through `lookup` and return the status JSON `conductor queue status
/// --json` prints.
fn queue_status(conductor: &Conductor, lookup: &dyn MergeLookup) -> CallToolResult {
    let entries = match queue::refresh(&conductor.conn, &conductor.config, lookup) {
        Ok(entries) => entries,
        Err(e) => return tool_err(e),
    };
    let runner = match runner::runner_status(&conductor.conn, &conductor.config) {
        Ok(r) => r,
        Err(e) => return tool_err(e),
    };
    match serde_json::to_string_pretty(&queue::status_json(&entries, &runner)) {
        Ok(json) => tool_ok(json),
        Err(e) => tool_err(e),
    }
}

/// Start the detached queue runner, or report the live one (and cancel its pending stop).
pub(super) fn tool_queue_run(conductor: &Conductor) -> CallToolResult {
    use crate::queue_host::start_runner;

    let exe = match crate::background::launch::run_exe() {
        Ok(exe) => exe,
        Err(e) => return tool_err(format!("{e:#}")),
    };
    match start_runner(&conductor.conn, &conductor.config, &exe) {
        Ok(outcome) => match outcome.describe() {
            (message, false) => tool_ok(message),
            (message, true) => tool_err(message),
        },
        Err(e) => tool_err(format!("{e:#}")),
    }
}

/// Ask the live queue runner to stop starting items and exit; started runs keep going.
pub(super) fn tool_queue_stop(conductor: &Conductor) -> CallToolResult {
    match runner::request_stop(&conductor.conn, &conductor.config) {
        Ok(stopped) => tool_ok(crate::queue_host::stop_message(stopped)),
        Err(e) => tool_err(e),
    }
}

pub(super) fn tool_queue_add(
    conductor: &Conductor,
    args: &serde_json::Map<String, Value>,
) -> CallToolResult {
    queue_add(conductor, args, &GhMergeLookup::new())
}

fn queue_add(
    conductor: &Conductor,
    args: &serde_json::Map<String, Value>,
    lookup: &dyn MergeLookup,
) -> CallToolResult {
    let repo_slug = require_arg!(args, "repo");
    let milestone = conductor_core::github::normalize_milestone(get_arg(args, "milestone"));
    let tickets = list_arg!(args, "tickets");
    let source = match (milestone, tickets.is_empty()) {
        (Some(_), false) => return tool_err("Give either milestone or tickets, not both"),
        (None, true) => return tool_err("Give milestone or tickets"),
        (Some(title), true) => AddSource::Milestone(title),
        (None, false) => AddSource::Tickets(&tickets),
    };
    let repo = match queue::find_repo(&conductor.conn, &conductor.config, repo_slug) {
        Ok(r) => r,
        Err(e) => return tool_err(e),
    };
    let base = get_arg(args, "base").filter(|b| !b.trim().is_empty());
    let workflow = get_arg(args, "workflow").filter(|w| !w.trim().is_empty());
    match queue::enqueue(
        &conductor.conn,
        &repo,
        source,
        base,
        workflow,
        get_bool_arg(args, "force"),
        lookup,
    ) {
        Ok(report) => match serde_json::to_string_pretty(&report) {
            Ok(json) => tool_ok(json),
            Err(e) => tool_err(e),
        },
        Err(e) => tool_err(e),
    }
}

pub(super) fn tool_queue_remove(
    conductor: &Conductor,
    args: &serde_json::Map<String, Value>,
) -> CallToolResult {
    let tickets = list_arg!(args, "tickets");
    if tickets.is_empty() {
        return tool_err("Missing required argument: tickets");
    }
    match queue::remove_items(&conductor.conn, &tickets) {
        Ok(removed) => tool_ok(format!(
            "Removed from the queue: {}",
            removed
                .iter()
                .map(queue::QueueItem::label)
                .collect::<Vec<_>>()
                .join(", ")
        )),
        Err(e) => tool_err(e),
    }
}

/// Sign off on an item parked for a COMMENT review so the runner merges it. Same path as
/// `conductor queue approve`.
pub(super) fn tool_queue_approve(
    conductor: &Conductor,
    args: &serde_json::Map<String, Value>,
) -> CallToolResult {
    let ticket = require_arg!(args, "ticket");
    match crate::queue_host::approve(&conductor.conn, &conductor.config, ticket) {
        Ok(message) => tool_ok(message),
        Err(e) => tool_err(format!("{e:#}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::tools::test_helpers::{err_text, make_test_conductor};
    use conductor_core::error::Result;
    use conductor_core::repo::Repo;
    use conductor_core::test_helpers::{insert_test_repo, make_ticket};
    use conductor_core::tickets::TicketSyncer;
    use serde_json::json;

    /// Nothing is merged or closed.
    struct NothingMerged;

    impl MergeLookup for NothingMerged {
        fn merged_pr_into(&self, _: &Repo, _: &str, _: &str) -> Result<Option<i64>> {
            Ok(None)
        }
        fn closed_as_completed(&self, _: &Repo, _: &str) -> Result<bool> {
            Ok(false)
        }
    }

    fn args(v: Value) -> serde_json::Map<String, Value> {
        v.as_object().unwrap().clone()
    }

    fn text(r: &CallToolResult) -> String {
        assert_ne!(r.is_error, Some(true), "{:?}", r.content);
        r.content[0].as_text().unwrap().text.clone()
    }

    fn seeded() -> (tempfile::NamedTempFile, Conductor) {
        let (file, c) = make_test_conductor();
        insert_test_repo(&c.conn, "r1", "alpha", "/tmp/mcp-queue-alpha");
        TicketSyncer::new(&c.conn)
            .upsert_tickets("r1", &[make_ticket("1", "one"), make_ticket("2", "two")])
            .unwrap();
        (file, c)
    }

    #[test]
    fn a_named_umbrella_is_refused_unless_forced() {
        let (_f, c) = seeded();
        let mut part = make_ticket("3", "three");
        part.body = "Part 1/1 of #1".to_string();
        TicketSyncer::new(&c.conn)
            .upsert_tickets("r1", &[part])
            .unwrap();
        let refused = queue_add(
            &c,
            &args(json!({"repo": "alpha", "tickets": ["1"]})),
            &NothingMerged,
        );
        assert!(err_text(&refused).contains("umbrella of #3"));
        let forced = queue_add(
            &c,
            &args(json!({"repo": "alpha", "tickets": ["1"], "force": true})),
            &NothingMerged,
        );
        assert!(text(&forced).contains("alpha"));
    }

    #[test]
    fn add_validates_its_arguments() {
        let (_f, c) = seeded();
        let missing = queue_add(&c, &args(json!({"tickets": ["1"]})), &NothingMerged);
        assert!(err_text(&missing).contains("repo"));
        let both = queue_add(
            &c,
            &args(json!({"repo": "alpha", "milestone": "0.1", "tickets": ["1"]})),
            &NothingMerged,
        );
        assert!(err_text(&both).contains("not both"));
        let neither = queue_add(&c, &args(json!({"repo": "alpha"})), &NothingMerged);
        assert!(err_text(&neither).contains("milestone or tickets"));
        let unknown = queue_add(
            &c,
            &args(json!({"repo": "nope", "tickets": ["1"]})),
            &NothingMerged,
        );
        assert_eq!(unknown.is_error, Some(true));
    }

    #[test]
    fn add_status_and_remove_round_trip_without_gh() {
        let (_f, c) = seeded();
        let added = queue_add(
            &c,
            &args(json!({"repo": "alpha", "tickets": "1,2", "base": "release/1.0"})),
            &NothingMerged,
        );
        let report: Value = serde_json::from_str(&text(&added)).unwrap();
        assert_eq!(report["added"].as_array().unwrap().len(), 2);
        assert_eq!(report["added"][0]["base_branch"], "release/1.0");

        let again = queue_add(
            &c,
            &args(json!({"repo": "alpha", "tickets": ["1"]})),
            &NothingMerged,
        );
        let report: Value = serde_json::from_str(&text(&again)).unwrap();
        assert_eq!(report["skipped"][0]["reason"], "already queued");

        let status: Value = serde_json::from_str(&text(&queue_status(&c, &NothingMerged))).unwrap();
        assert_eq!(status["items"].as_array().unwrap().len(), 2);
        assert_eq!(status["items"][0]["state"], "ready");

        let bad = tool_queue_remove(&c, &args(json!({"tickets": ["alpha#1", "alpha#99"]})));
        assert_eq!(bad.is_error, Some(true));
        let removed = tool_queue_remove(&c, &args(json!({"tickets": ["alpha#1"]})));
        assert!(text(&removed).contains("alpha#1"));
        let status: Value = serde_json::from_str(&text(&queue_status(&c, &NothingMerged))).unwrap();
        assert_eq!(status["items"].as_array().unwrap().len(), 1);
        assert!(tool_queue_remove(&c, &args(json!({}))).is_error == Some(true));
    }

    #[test]
    fn approve_refuses_an_item_that_is_not_parked_for_sign_off() {
        let (_f, c) = seeded();
        queue_add(
            &c,
            &args(json!({"repo": "alpha", "tickets": ["1"]})),
            &NothingMerged,
        );
        let refused = tool_queue_approve(&c, &args(json!({"ticket": "alpha#1"})));
        assert!(
            err_text(&refused).contains("not parked for sign-off"),
            "{}",
            err_text(&refused)
        );
        let missing = tool_queue_approve(&c, &args(json!({})));
        assert!(err_text(&missing).contains("ticket"));
        let unknown = tool_queue_approve(&c, &args(json!({"ticket": "alpha#99"})));
        assert_eq!(unknown.is_error, Some(true));
    }

    #[test]
    fn status_of_an_empty_queue_is_an_empty_list() {
        let (_f, c) = make_test_conductor();
        let status: Value = serde_json::from_str(&text(&queue_status(&c, &NothingMerged))).unwrap();
        assert_eq!(status["items"].as_array().unwrap().len(), 0);
        assert_eq!(status["runner"]["running"], false);
    }

    #[test]
    fn stop_reaches_a_live_runner_and_says_so_when_there_is_none() {
        let (_f, c) = make_test_conductor();
        assert!(text(&tool_queue_stop(&c)).contains("No queue runner is running"));

        // A runner claimed by this (live) process with a fresh heartbeat.
        c.conn
            .execute(
                "INSERT INTO queue_runner (id, pid, started_at, heartbeat_at) \
                 VALUES (1, ?1, ?2, ?2)",
                rusqlite::params![
                    i64::from(std::process::id()),
                    chrono::Utc::now().to_rfc3339()
                ],
            )
            .unwrap();
        let status: Value = serde_json::from_str(&text(&queue_status(&c, &NothingMerged))).unwrap();
        assert_eq!(status["runner"]["running"], true);
        assert_eq!(status["runner"]["pid"], std::process::id());

        let stopped = text(&tool_queue_stop(&c));
        assert!(
            stopped.contains(&std::process::id().to_string()),
            "{stopped}"
        );
        let status: Value = serde_json::from_str(&text(&queue_status(&c, &NothingMerged))).unwrap();
        assert!(status["runner"]["stop_requested_at"].is_string());
    }
}
