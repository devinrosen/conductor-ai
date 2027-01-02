//! The outward shapes of the milestone queue in `conductor` (#4017): `queue status --json`,
//! `queue wait --json` and the MCP queue tools, over one fixture database, against golden files
//! in `tests/snapshots/`. Also that `check-release-ready.sh` can still read the status.
//!
//! See *Queue contract goldens* in `docs/development.md`.
#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use assert_cmd::prelude::*;
use conductor_core::queue::{self, QueueState};
use conductor_core::test_helpers::golden::{assert_every_field_seen, Goldens};
use conductor_core::test_helpers::queue_fixture::{self as fx, QueueFixture};
use conductor_core::test_helpers::{self as th, open_test_db_file, write_merge_def};
use rusqlite::Connection;
use serde_json::{json, Value};

use crate::common;

use common::mcp::Mcp;

/// Null in every `queue wait` golden, besides [`fx::UNSET_WITHOUT_PAUSE`], which the status
/// goldens have in the same struct.
const UNSET_ONLY_IN_WAIT: &[&str] = &[
    // Set only by a `retry --after` that resumes. The one `queue wait` lists starts over.
    "items[].waiting_after.from_step",
    // An item being fixed is never behind an outcome: it needs no person and keeps the queue busy.
    "items[].being_fixed",
    // The seeded queue has no item settling (#4220); the host tests of `queue wait` cover it.
    "items[].check.settling_until",
    // Set only with `--cost-cap` (#3998), which no golden passes; the core tests and
    // `queue_wait_exit_codes_and_json` in cli_tests cover it.
    "cost_cap",
    "items[].cost_usd",
    // Set only for `usage_hold`, which the first wait of each test returns, outside the goldens.
    "usage_hold",
    // Set only during a disk space hold (#4449), which no golden has;
    // `queue_wait_exit_codes_and_json` in cli_tests covers it.
    "disk_hold",
    "runner.disk_hold",
    // Empty unless a repo sets `[queue.branch_suites]` and a base branch has a run or a hold
    // (#4491), which the seeded queue has not; the host tests of branch suites cover it.
    "branch_suites",
    // Empty unless the runner found a release ready to ship (#4748), which the seeded release
    // isn't; `queue_wait_release_ready` in cli_tests and the core wait tests cover it.
    "releases",
    // The seeded release isn't queued itself (#4454); the host tests of queued releases cover it.
    "runner.releases[].queued",
];

fn unset_in_wait() -> Vec<&'static str> {
    [
        fx::UNSET_WITHOUT_PAUSE,
        UNSET_ONLY_IN_WAIT,
        &fx::UNSET_IN_DELAY,
    ]
    .concat()
}

/// A conductor home with the seeded fixture, and a `gh` that knows no merged PR.
///
/// The `conductor` it runs reads the real clock, so the fixture is seeded at that clock, read
/// once (`now`): its leases, holds and marks end hours later, so neither a slow test nor a clock
/// set back by seconds changes what the binary shows (#4448).
struct Home {
    dir: tempfile::TempDir,
    conn: Connection,
    fixture: QueueFixture,
    now: chrono::DateTime<chrono::Utc>,
}

impl Home {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let gh = bin.join("gh");
        std::fs::write(
            &gh,
            "#!/bin/sh\ncase \"$1 $2\" in\n  'pr list') echo '[]' ;;\n  *) exit 1 ;;\nesac\n",
        )
        .unwrap();
        std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();
        let conn = open_test_db_file(&dir.path().join("conductor.db"));
        let now = chrono::Utc::now();
        let fixture = fx::seed_at(&conn, now);
        Home {
            dir,
            conn,
            fixture,
            now,
        }
    }

    fn command(&self) -> Command {
        let mut cmd = Command::cargo_bin("conductor").unwrap();
        common::apply_fixed_env(&mut cmd, self.dir.path(), &[&self.dir.path().join("bin")]);
        cmd
    }

    /// Let an agent do what `night` allows in every repo (#3999), with more fix attempts and hours
    /// than the built-in, so that the goldens of the MCP tools show what the tool does, not a
    /// refusal: each repo's registered checkout gets a `[queue.agent]`, and the mode is `night`.
    fn let_agents_act(&self) {
        std::fs::write(
            self.dir.path().join("config.toml"),
            "[queue.watch_modes.night]\nfixes = { attempts = 5, longest = \"4h\" }\n",
        )
        .unwrap();
        let repos: Vec<String> = self
            .conn
            .prepare("SELECT id FROM repos")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        for (n, repo_id) in repos.iter().enumerate() {
            let checkout = self.dir.path().join(format!("checkout-{n}"));
            th::let_agents_act(&self.conn, repo_id, &checkout);
            let policy = th::NIGHT_POLICY.replace(
                "fixes = { attempts = 1, longest = \"1h\" }",
                "fixes = { attempts = 5, longest = \"4h\" }",
            );
            th::write_pipeline_toml(&checkout, &policy);
        }
    }

    /// The JSON `conductor queue <args>` prints, which has to exit with `code`.
    fn queue_json(&self, args: &[&str], code: i32) -> Value {
        let out = self
            .command()
            .arg("queue")
            .args(args)
            .assert()
            .code(code)
            .get_output()
            .stdout
            .clone();
        fx::mask_delays(&serde_json::from_slice(&out).unwrap())
    }
}

fn goldens() -> Goldens {
    Goldens::new(env!("CARGO_MANIFEST_DIR"), "queue_contract")
}

#[test]
fn queue_status_json() {
    let mut goldens = goldens();
    let home = Home::new();
    goldens.know(&home.fixture.names);
    let status = home.queue_json(&["status", "--json"], 0);
    goldens.check("status", "conductor queue status --json", &status);

    fx::pause_at(&home.conn, home.now);
    let paused = home.queue_json(&["status", "--json"], 0);
    goldens.check(
        "status-paused",
        "conductor queue status --json (paused)",
        &paused,
    );

    fx::pause_except_at(&home.conn, home.now);
    let except = home.queue_json(&["status", "--json"], 0);
    goldens.check(
        "pause-except",
        "conductor queue status --json (paused except for a ticket): runner.pause",
        &except["runner"]["pause"],
    );
    goldens.finish();
    let except = json!({"runner": {"pause": except["runner"]["pause"]}});
    assert_every_field_seen(
        "conductor queue status --json",
        &[&status, &paused, &except],
        fx::UNSET_IN_STATUS,
    );
}

/// A gate is answered by its run and step IDs, so each one shown has both, wherever it is: in the
/// item's own run, in a run that one called, or in the run that merges its PR.
#[test]
fn every_waiting_gate_has_its_run_and_step() {
    let home = Home::new();
    let in_child = fx::child_gate(&home.conn, &home.fixture);
    let status = home.queue_json(&["status", "--json"], 0);
    let surface = "conductor queue status --json";
    fx::assert_gates_can_be_answered(surface, &status, &home.fixture, &in_child);

    let reply = Mcp::start(home.command()).call("conductor_queue_status", json!({}));
    let status = &reply["content"][0];
    fx::assert_gates_can_be_answered(
        "MCP conductor_queue_status",
        status,
        &home.fixture,
        &in_child,
    );
}

/// `json` with the times that depend on the clock of the read set to 0: two reads a moment
/// apart differ only in them.
fn mask_clock(json: &Value) -> Value {
    match json {
        Value::Array(items) => items.iter().map(mask_clock).collect(),
        Value::Object(fields) => fields
            .iter()
            .map(|(key, value)| {
                let masked = match key.as_str() {
                    "running_secs" | "elapsed_secs" | "last_change_secs" if value.is_number() => {
                        json!(0)
                    }
                    _ => mask_clock(value),
                };
                (key.clone(), masked)
            })
            .collect::<serde_json::Map<_, _>>()
            .into(),
        other => other.clone(),
    }
}

/// `conductor_queue_show` returns the JSON `conductor queue show --json` prints (#4515), for a
/// gated item, a failed one and one held by its ready check; an unknown ticket is an error in
/// both.
#[test]
fn mcp_queue_show_is_queue_show_json() {
    let home = Home::new();
    let mut mcp = Mcp::start(home.command());
    for ticket in [fx::GATED, fx::FAILED, fx::NOT_READY] {
        let cli = mask_clock(&home.queue_json(&["show", ticket, "--json"], 0));
        let reply = mcp.call("conductor_queue_show", json!({"ticket": ticket}));
        assert_eq!(reply["isError"], false, "{ticket}: {reply}");
        let tool = mask_clock(&reply["content"][0]);
        assert_eq!(cli, tool, "{ticket}");
        assert!(cli["item"]["ticket_id"].is_string(), "{ticket}: {cli}");
    }

    home.command()
        .args(["queue", "show", "alpha#404", "--json"])
        .assert()
        .failure();
    let reply = mcp.call("conductor_queue_show", json!({"ticket": "alpha#404"}));
    assert_eq!(reply["isError"], true, "{reply}");
}

/// `(golden, repo, exit code)` of each `queue wait` outcome. The last needs a stopped runner.
const WAITS: [(&str, &str, i32); 6] = [
    ("gate-waiting", "alpha", 4),
    ("parked", "beta", 5),
    ("timeout", "gamma", 2),
    ("nothing-to-run", "delta", 0),
    ("slow", "epsilon", 7),
    ("runner-gone", "gamma", 6),
];

/// The tickets the `wait-ignored` goldens ignore, over `beta` and `gamma`: one that needs a
/// person, and one that needs nobody.
const IGNORED: [&str; 2] = [fx::BETA_FAILED, fx::GAMMA_RUNNING];

#[test]
fn queue_wait_json() {
    let mut goldens = goldens();
    let home = Home::new();
    goldens.know(&home.fixture.names);
    // The fixture's runner holds new starts for the usage limit (#3998): the first wait returns
    // it, and no later wait, of any repo, returns it again.
    let held = home.queue_json(&["wait", "--json", "--repo", "gamma", "--timeout", "0"], 9);
    assert_usage_hold(&held);
    let [failed, running] = IGNORED;
    let args = [
        "wait",
        "--json",
        "--repo",
        "beta",
        "--repo",
        "gamma",
        "--ignore",
        failed,
        "--ignore",
        running,
        "--timeout",
        "0",
    ];
    let mut ignored = home.queue_json(&args, 2);
    redact_cursor(&mut ignored);
    goldens.check(
        "wait-ignored",
        "conductor queue wait --json (ignored)",
        &ignored,
    );
    let mut seen = vec![ignored];
    for (name, repo, code) in WAITS {
        if name == "runner-gone" {
            fx::stop_runner_at(&home.conn, home.now);
        }
        let args = ["wait", "--json", "--repo", repo, "--timeout", "0"];
        let mut json = home.queue_json(&args, code);
        assert_eq!(json["outcome"], name.replace('-', "_"));
        redact_cursor(&mut json);
        goldens.check(
            &format!("wait-{name}"),
            &format!("conductor queue wait --json ({name})"),
            &json,
        );
        seen.push(json);
    }
    goldens.finish();
    let seen: Vec<&Value> = seen.iter().collect();
    assert_every_field_seen("conductor queue wait --json", &seen, &unset_in_wait());
}

/// Check that the wait result `json` has a cursor (#4517), and put `<cursor>` in its place: it
/// holds IDs and times that change from run to run.
fn redact_cursor(json: &mut Value) {
    let cursor = json["cursor"].as_str().unwrap_or_default();
    assert!(cursor.starts_with("c1.") && cursor.len() > 3, "{json}");
    json["cursor"] = json!("<cursor>");
}

/// `json` is the `usage_hold` outcome of the fixture's usage hold.
fn assert_usage_hold(json: &Value) {
    assert_eq!(json["outcome"], "usage_hold", "{json}");
    assert!(json["usage_hold"]["resets_at"].is_string(), "{json}");
    assert_eq!(json["usage_hold"]["message"], "the 5-hour window is at 93%");
    assert!(json["items"].as_array().unwrap().is_empty(), "{json}");
}

/// How a golden failure names `tool`'s reply of the golden or case `name`.
fn surface(tool: &str, name: &str) -> String {
    format!("MCP {tool} ({name})")
}

#[test]
fn mcp_queue_status_and_wait() {
    const STATUS: &str = "conductor_queue_status";
    const WAIT: &str = "conductor_queue_wait";
    let mut goldens = goldens();
    let home = Home::new();
    goldens.know(&home.fixture.names);
    let mut mcp = Mcp::start(home.command());

    let status = mcp.call(STATUS, json!({}));
    goldens.check("mcp-status", &surface(STATUS, "unfinished"), &status);
    let all = mcp.call(STATUS, json!({"all": true}));
    goldens.check("mcp-status-all", &surface(STATUS, "all"), &all);

    // As in `queue_wait_json`, the fixture's usage hold ends the first wait only.
    let held = mcp.call(WAIT, json!({"repo": "gamma", "timeout_secs": 0}));
    assert_usage_hold(&held["content"][0]);
    let args = json!({"repo": ["beta", "gamma"], "ignore": IGNORED, "timeout_secs": 0});
    let mut ignored = mcp.call(WAIT, args);
    redact_cursor(&mut ignored["content"][0]);
    goldens.check("mcp-wait-ignored", &surface(WAIT, "ignored"), &ignored);
    let mut waits = vec![ignored["content"][0].clone()];
    for (name, repo, _) in WAITS {
        if name == "runner-gone" {
            fx::stop_runner_at(&home.conn, home.now);
        }
        let mut reply = mcp.call(WAIT, json!({"repo": repo, "timeout_secs": 0}));
        redact_cursor(&mut reply["content"][0]);
        goldens.check(&format!("mcp-wait-{name}"), &surface(WAIT, name), &reply);
        waits.push(reply["content"][0].clone());
    }
    // Over the longest timeout a client without a progress token gets.
    let mut capped = mcp.call(WAIT, json!({"repo": "beta", "timeout_secs": 100_000}));
    assert!(capped["content"][0]["note"].is_string(), "{capped}");
    redact_cursor(&mut capped["content"][0]);
    goldens.check("mcp-wait-capped", &surface(WAIT, "capped"), &capped);
    goldens.finish();

    // The paused status golden of the CLI has the runner's, in the same struct.
    let unset_in_status = [fx::UNSET_IN_STATUS, fx::UNSET_WITHOUT_PAUSE].concat();
    let statuses = [&status["content"][0], &all["content"][0]];
    assert_every_field_seen(STATUS, &statuses, &unset_in_status);
    let waits: Vec<&Value> = waits.iter().collect();
    assert_every_field_seen(WAIT, &waits, &unset_in_wait());
}

/// The MCP tools whose calls a watch mode and a repo's `[queue.agent]` limit (#3999).
const AGENT_LIMITED: [&str; 4] = [
    "conductor_queue_approve",
    "conductor_queue_retry",
    "conductor_queue_recheck",
    "conductor_queue_fixing",
];

/// Call `tool` on a fresh fixture database and compare the reply with the golden `name`.
fn check_write(
    goldens: &mut Goldens,
    name: &str,
    tool: &str,
    args: Value,
    is_error: bool,
) -> Value {
    let home = Home::new();
    goldens.know(&home.fixture.names);
    // The tools a watch mode limits (#3999) are allowed, so the golden is the tool's own reply.
    if AGENT_LIMITED.contains(&tool) {
        home.let_agents_act();
    }
    let reply = Mcp::start(home.command()).call(tool, args);
    assert_eq!(reply["isError"], is_error, "{name}: {reply}");
    goldens.check(name, &surface(tool, name), &reply);
    reply
}

#[test]
fn mcp_queue_add_remove_and_clear() {
    let mut goldens = goldens();
    // One already queued, and one whose merged-PR check fails.
    let added = check_write(
        &mut goldens,
        "mcp-add",
        "conductor_queue_add",
        json!({
            "repo": "alpha",
            "tickets": [fx::UNQUEUED[0], fx::UNQUEUED[1], "3"],
            "after": fx::CHECK_DUE,
        }),
        false,
    );
    check_write(
        &mut goldens,
        "mcp-remove",
        "conductor_queue_remove",
        json!({"tickets": [fx::CHECK_DUE, fx::MERGE_FAILED]}),
        false,
    );
    let mut cleared = Vec::new();
    for (name, dry_run) in [("mcp-clear-dry-run", true), ("mcp-clear", false)] {
        let args = json!({"dry_run": dry_run});
        let tool = "conductor_queue_clear";
        cleared.push(check_write(&mut goldens, name, tool, args, false));
    }
    goldens.finish();

    // A new item has few fields set; the cleared ones have the rest of the same struct.
    let mut report = added["content"][0].clone();
    let new_items = report.as_object_mut().unwrap().remove("added").unwrap();
    // No fixture ticket has an unresolved blocker or needs a start hold (#4600), so no field is ever
    // set.
    assert_every_field_seen(
        "conductor_queue_add",
        &[&report],
        &["blocker_warnings", "held_by", "will_be_held"],
    );
    let clear = &cleared[0]["content"][0];
    assert_every_field_seen(
        "the queue items of conductor_queue_add and conductor_queue_clear",
        &[&new_items, &clear["removed"], &clear["in_flight"]],
        &[
            "[].check.settling_until",
            // Empty unless a ticket needs triage or its author isn't trusted (#4600).
            "[].start_holds",
            "[].transient_retry_at",
            // Set by `queue retry --fix-from-note` (#4251) on an item that is then queued for
            // its next merge run; the seeded queue has none.
            "[].fix_from_note",
        ],
    );
}

#[test]
fn mcp_queue_approve_and_retry() {
    const APPROVE: &str = "conductor_queue_approve";
    const RETRY: &str = "conductor_queue_retry";
    let mut goldens = goldens();

    // A sign-off needs the merge workflow in the item's worktree.
    let home = Home::new();
    goldens.know(&home.fixture.names);
    home.let_agents_act();
    let worktree: PathBuf = home.dir.path().join("worktree");
    write_merge_def(&worktree, true);
    let item = queue::get_item(&home.conn, home.fixture.item(fx::SIGN_OFF)).unwrap();
    home.conn
        .execute(
            "UPDATE worktrees SET path = ?1 WHERE id = ?2",
            rusqlite::params![worktree.to_str().unwrap(), item.worktree_id],
        )
        .unwrap();
    let reply = Mcp::start(home.command()).call(APPROVE, json!({"ticket": fx::SIGN_OFF}));
    assert_eq!(reply["isError"], false, "{reply}");
    goldens.check("mcp-approve", &surface(APPROVE, "mcp-approve"), &reply);

    for (name, tool, args, is_error) in [
        // Starting a ticket held as not ready is a person's, in every watch mode (#3999).
        (
            "mcp-approve-not-ready",
            APPROVE,
            json!({"ticket": fx::NOT_READY}),
            true,
        ),
        (
            "mcp-approve-refused",
            APPROVE,
            json!({"ticket": fx::FAILED}),
            true,
        ),
        (
            "mcp-retry-start-over",
            RETRY,
            json!({"ticket": fx::FAILED, "action": "start_over"}),
            false,
        ),
        (
            "mcp-retry-resume",
            RETRY,
            json!({"ticket": fx::FAILED, "action": "resume"}),
            false,
        ),
        (
            "mcp-retry-after",
            RETRY,
            json!({"ticket": fx::FAILED, "after": fx::APPROVED}),
            false,
        ),
        (
            "mcp-retry-refused",
            RETRY,
            json!({"ticket": fx::SIGN_OFF}),
            true,
        ),
    ] {
        check_write(&mut goldens, name, tool, args, is_error);
    }
    goldens.finish();
}

#[test]
fn mcp_queue_recheck() {
    const RECHECK: &str = "conductor_queue_recheck";
    let mut goldens = goldens();
    for (name, ticket, is_error) in [
        ("mcp-recheck", fx::NOT_READY, false),
        ("mcp-recheck-already-due", fx::CHECK_DUE, false),
        ("mcp-recheck-refused", fx::RUNNING, true),
    ] {
        let args = json!({"ticket": ticket});
        check_write(&mut goldens, name, RECHECK, args, is_error);
    }
    goldens.finish();
}

#[test]
fn mcp_queue_fixing_and_hold() {
    const FIXING: &str = "conductor_queue_fixing";
    const HOLD: &str = "conductor_queue_hold";
    let mut goldens = goldens();
    for (name, tool, args, is_error) in [
        (
            "mcp-fixing",
            FIXING,
            json!({"ticket": fx::FAILED, "note": "fixing the flaky test", "hours": 2}),
            false,
        ),
        (
            "mcp-fixing-clear",
            FIXING,
            json!({"ticket": fx::BEING_FIXED, "clear": true}),
            false,
        ),
        (
            "mcp-fixing-refused",
            FIXING,
            json!({"ticket": fx::RUNNING, "note": "nothing failed"}),
            true,
        ),
        (
            "mcp-hold",
            HOLD,
            json!({"ticket": fx::MERGE_HELD_AFTER, "after": fx::MERGING}),
            false,
        ),
        (
            "mcp-hold-clear",
            HOLD,
            json!({"ticket": fx::MERGE_HELD_AFTER, "clear": true}),
            false,
        ),
        (
            "mcp-hold-refused",
            HOLD,
            json!({"ticket": fx::MERGING, "after": fx::APPROVED}),
            true,
        ),
    ] {
        check_write(&mut goldens, name, tool, args, is_error);
    }
    goldens.finish();
}

/// The goldens of `conductor-core`'s pool list, which every surface has to match.
fn core_goldens() -> Goldens {
    let core = Path::new(env!("CARGO_MANIFEST_DIR")).join("../conductor-core");
    Goldens::compare_only(core, "queue_contract")
}

#[test]
fn queue_pools() {
    const LIST: &str = "conductor_queue_pool_list";
    const SET: &str = "conductor_queue_pool_set";
    const RESET: &str = "conductor_queue_pool_reset";
    const ASSIGN: &str = "conductor_queue_pool_assign";
    const UNASSIGN: &str = "conductor_queue_pool_unassign";
    let home = Home::new();
    fx::pools_at(&home.conn, &home.fixture, home.now);
    fx::assignments_at(&home.conn, home.now);
    let mut goldens = goldens();
    let mut core = core_goldens();
    goldens.know(&home.fixture.names);
    core.know(&home.fixture.names);

    // The pools have the golden of `GET /api/pools`, and the assignments beside them that of
    // `GET /api/pool-assignments`. The running steps in no pool (#4189) and where each waiter
    // stands (#4227) have tests of their own.
    let mut check_list = |surface: &str, list: &Value| {
        let part = |key: &str| json!({ key: list[key] });
        assert_eq!(list.as_object().unwrap().len(), 4, "{surface}: {list}");
        assert!(list["unpooled"].is_array(), "{surface}: {list}");
        assert!(list["waiter_ranks"].is_array(), "{surface}: {list}");
        core.check("pools", surface, &part("pools"));
        core.check("pool-assignments", surface, &part("assignments"));
    };
    let list = home.queue_json(&["pool", "list", "--json"], 0);
    check_list("conductor queue pool list --json", &list);
    let mut mcp = Mcp::start(home.command());
    let reply = mcp.call(LIST, json!({}));
    assert_eq!(reply["isError"], false, "{reply}");
    check_list(&surface(LIST, "pools"), &reply["content"][0]);
    core.finish();

    // The agents' size comes with the usage reading, so the golden has another pool's.
    for (name, tool, args) in [
        (
            "mcp-pool-set",
            SET,
            json!({"pool": "merge:alpha/main", "capacity": 2, "for": "1h"}),
        ),
        ("mcp-pool-reset", RESET, json!({"pool": "agent"})),
        ("mcp-pool-refused", RESET, json!({"pool": "release"})),
        (
            "mcp-pool-assign",
            ASSIGN,
            json!({"workflow": "*", "pool": "people", "capacity": 2}),
        ),
        (
            "mcp-pool-unassign",
            UNASSIGN,
            json!({"workflow": "review-pr"}),
        ),
        (
            "mcp-pool-assign-refused",
            ASSIGN,
            json!({"workflow": "*", "pool": "none", "runs": "all"}),
        ),
    ] {
        let reply = mcp.call(tool, args);
        goldens.check(name, &surface(tool, name), &reply);
    }
    goldens.finish();
}

/// The single-quoted jq program that `check-release-ready.sh` assigns to `variable`.
fn jq_program(script: &str, variable: &str) -> String {
    let start = format!("{variable}=$(jq -r '");
    script
        .split_once(&start)
        .and_then(|(_, rest)| rest.split_once('\''))
        .map(|(program, _)| program.to_string())
        .unwrap_or_else(|| {
            panic!(
                "check-release-ready.sh has no `{start}...'`: point this test at how the script \
                 reads the queue status now"
            )
        })
}

fn jq(program: &str, input: &Path, args: &[&str]) -> String {
    let out = Command::new("jq")
        .args(["-r", program])
        .args(args)
        .arg(input)
        .output()
        .unwrap_or_else(|e| panic!("this test needs jq on PATH: {e}"));
    assert!(
        out.status.success(),
        "jq: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

/// `check-release-ready.sh` refuses a release while the queue holds an item of the same repo
/// on the release branch that isn't merged, closed or cancelled. Its own jq program, on the
/// real `queue status --json`, has to find those items and only those.
#[test]
fn check_release_ready_reads_the_queue_status() {
    let script = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .join(".conductor/scripts/check-release-ready.sh");
    let script = std::fs::read_to_string(script).unwrap();
    let same = jq_program(&script, "SAME");

    let home = Home::new();
    let status = home.queue_json(&["status", "--json"], 0);
    let file = home.dir.path().join("status.json");
    let run = |json: &Value, repo: &str, base: &str| {
        std::fs::write(&file, json.to_string()).unwrap();
        jq(
            &same,
            &file,
            &["--arg", "repo", repo, "--arg", "base", base],
        )
    };

    let items = queue::list_items(&home.conn).unwrap();
    // The repo and base of the fixture's merging items: it has a running item too.
    let merging = items
        .iter()
        .find(|i| matches!(i.state, QueueState::Merging))
        .expect("the fixture has a merging item");
    let (repo, base) = (merging.repo_slug.clone(), merging.base_branch.clone());
    let expected = items
        .iter()
        .filter(|i| i.repo_slug == repo && i.base_branch == base)
        .filter(|i| {
            !matches!(
                i.state,
                QueueState::Merged | QueueState::Closed | QueueState::Cancelled
            )
        })
        .map(|i| format!("{} ({})", i.label(), i.state))
        .collect::<Vec<_>>()
        .join(", ");
    assert!(
        expected.contains("(running)") && expected.contains("(merging)"),
        "{expected}"
    );
    assert_eq!(run(&status, &repo, &base), expected);
    // Another repo's items, or another base's, don't stop the release.
    assert_eq!(run(&status, "nonexistent", &base), "");
    assert_eq!(run(&status, &repo, "release/0.0.0-nonexistent"), "");

    // The program does read these fields: without one, the answer is another.
    for field in ["state", "repo", "ticket", "base_branch"] {
        let mut renamed = status.clone();
        for item in renamed["items"].as_array_mut().unwrap() {
            let item = item.as_object_mut().unwrap();
            let value = item.remove(field).unwrap();
            item.insert(format!("{field}_renamed"), value);
        }
        // Without base_branch, every item counts as on the release branch.
        assert_ne!(run(&renamed, &repo, &base), expected, "{field}");
    }
}
