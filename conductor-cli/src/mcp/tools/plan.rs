use conductor_core::milestones::plan;
use conductor_core::Conductor;
use rmcp::model::CallToolResult;
use serde_json::Value;

use crate::mcp::helpers::{get_list_arg, tool_err, tool_ok};

/// `conductor_plan`: the open milestones of the GitHub repos in the owner's order, and what each
/// waits for (#4581). The same JSON as `conductor plan --json`. An unknown `repo` is an error, as
/// in `conductor_queue_status`.
pub(super) fn tool_plan(
    conductor: &Conductor,
    args: &serde_json::Map<String, Value>,
) -> CallToolResult {
    let repos = list_arg!(args, "repo");
    let plan = plan(
        &conductor.conn,
        &conductor.config,
        &repos,
        chrono::Utc::now(),
    )
    .map_err(|e| e.to_string())
    .and_then(|p| serde_json::to_string_pretty(&p).map_err(|e| e.to_string()));
    match plan {
        Ok(t) => tool_ok(t),
        Err(e) => tool_err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::tools::test_helpers::{err_text, make_test_conductor};
    use conductor_core::milestones::test_support::{
        set_github, store_failed, store_synced, SeedBlocker, SeedMilestone, SeedTicket,
    };
    use conductor_core::milestones::MilestoneIssueState as S;
    use conductor_core::test_helpers::insert_test_repo;
    use serde_json::json;

    fn args(value: Value) -> serde_json::Map<String, Value> {
        value.as_object().unwrap().clone()
    }

    fn tool_json(conductor: &Conductor, value: Value) -> Value {
        let r = tool_plan(conductor, &args(value));
        assert_ne!(r.is_error, Some(true), "{:?}", r.content);
        serde_json::from_str(&r.content[0].as_text().unwrap().text).unwrap()
    }

    #[test]
    fn returns_the_json_of_the_plan() {
        let (_f, conductor) = make_test_conductor();
        let conn = &conductor.conn;
        insert_test_repo(conn, "r1", "my-app", "/tmp/my-app");
        set_github(conn, "r1", "me/my-app");
        insert_test_repo(conn, "r2", "my-lib", "/tmp/my-lib");
        set_github(conn, "r2", "me/my-lib");
        let synced = chrono::Utc::now() - chrono::TimeDelta::minutes(12);
        let after = |n: u64| format!("After: https://github.com/me/my-app/milestone/{n}");
        store_synced(
            conn,
            "r1",
            "me/my-app",
            &[
                SeedMilestone::new("me/my-app", 11, "1.4.1", None),
                SeedMilestone::new("me/my-app", 12, "Keys and roles", Some(&after(11))),
                SeedMilestone::new("me/my-app", 9, "Old ideas", Some("After: 1.5.0")),
            ],
            &[
                SeedTicket::new(52, 12, S::Open).blocked_by(SeedBlocker::new(
                    "me/my-lib",
                    18,
                    S::Open,
                )),
            ],
            synced,
        );
        store_failed(conn, "r1", "HTTP 502", synced);

        let got = tool_json(&conductor, json!({}));
        // The plan's own JSON.
        let mut want =
            serde_json::to_value(plan(conn, &conductor.config, &[], chrono::Utc::now()).unwrap())
                .unwrap();
        assert_eq!(got, want);
        // In the ticket's shape.
        let synced_at = got["repos"][0]["synced_at"].clone();
        assert_eq!(
            got,
            json!({
                "repos": [
                    {
                        "repo": "my-app",
                        "synced_at": synced_at,
                        "error": "HTTP 502",
                        "sync_requested": true,
                        "milestones": [
                            {"number": 11, "title": "1.4.1",
                             "url": "https://github.com/me/my-app/milestone/11",
                             "order_given": true, "after": [],
                             "tickets": {"closed": 0, "total": 0},
                             "state": {"kind": "ready"}},
                            {"number": 12, "title": "Keys and roles",
                             "url": "https://github.com/me/my-app/milestone/12",
                             "order_given": true,
                             "after": [{"repo": "my-app", "number": 11, "title": "1.4.1"}],
                             "tickets": {"closed": 0, "total": 1},
                             "state": {"kind": "waits", "waits_for": [
                                 {"kind": "milestone", "repo": "my-app", "number": 11,
                                  "title": "1.4.1"},
                                 {"kind": "ticket", "ticket": 52, "blocker": "me/my-lib#18"},
                             ]}},
                            {"number": 9, "title": "Old ideas",
                             "url": "https://github.com/me/my-app/milestone/9",
                             "order_given": false, "after": [],
                             "tickets": {"closed": 0, "total": 0},
                             "state": {"kind": "ready"}},
                        ],
                    },
                    {"repo": "my-lib", "synced_at": null, "error": null,
                     "sync_requested": true, "milestones": null},
                ],
                "warnings": [
                    {"kind": "not_an_address", "repo": "my-app", "number": 9, "text": "1.5.0"},
                ],
            })
        );

        let only = tool_json(&conductor, json!({"repo": ["my-lib"]}));
        want = json!([{"repo": "my-lib", "synced_at": null, "error": null,
                       "sync_requested": true, "milestones": null}]);
        assert_eq!(only["repos"], want);
        assert_eq!(only["warnings"], json!([]));
        let comma = tool_json(&conductor, json!({"repo": "my-lib,my-app"}));
        assert_eq!(comma["repos"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn an_unknown_repo_is_an_error() {
        let (_f, conductor) = make_test_conductor();
        let r = tool_plan(&conductor, &args(json!({"repo": ["nope"]})));
        assert!(err_text(&r).contains("repo not found: nope"), "{r:?}");
    }
}
