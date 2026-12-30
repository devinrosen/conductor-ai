//! What a queue item has cost so far (#3998): `cost_usd` in `queue status`, and what
//! `queue wait --cost-cap` compares with its cap.
//!
//! The cost of an item is the run-tree cost of each of its runs (its ticket run, its
//! `prepare-merge` run and its merge run, [`QueueItem::run_ids`]), each with its child runs: the
//! sum `workflow run-stats` reports ([`run_stats::tree_cost`]). A run that has ended has that
//! figure stored (`workflow_runs.tree_cost_usd`, [`crate::workflow::run_figures`]), which is read
//! instead, so that listing every merged item stays cheap.

use std::collections::HashMap;

use rusqlite::{named_params, Connection};

use super::{QueueItem, QueueState};
use crate::error::Result;
use crate::workflow::run_figures::current_figures_sql;
use crate::workflow::run_stats;

/// Whether an item in `state` has a cost to show: it has run, or runs, a ticket run.
pub(crate) fn costed_state(state: QueueState) -> bool {
    matches!(
        state,
        QueueState::Running
            | QueueState::Gated
            | QueueState::Approved
            | QueueState::Preparing
            | QueueState::Prepared
            | QueueState::Merging
            | QueueState::Merged
    )
}

/// Whether `queue wait --cost-cap` checks an item in `state`: one of its runs is in flight.
pub(crate) fn over_cost_state(state: QueueState) -> bool {
    matches!(
        state,
        QueueState::Running | QueueState::Gated | QueueState::Preparing | QueueState::Merging
    )
}

/// The cost `item` has recorded, its runs and their child runs together, in US dollars. `None`
/// when its state has no cost to show ([`costed_state`]); `Some(0.0)` when nothing is recorded
/// yet. A run that no longer exists counts nothing.
/// [`item_costs`] of the one item.
pub(crate) fn item_cost(conn: &Connection, item: &QueueItem) -> Result<Option<f64>> {
    Ok(item_costs(conn, &[item])?.remove(&item.id).flatten())
}

/// [`item_cost`] of each of `items`, by item ID, with one [`run_costs`] read of all their runs
/// however many there are (#4666).
pub(crate) fn item_costs(
    conn: &Connection,
    items: &[&QueueItem],
) -> Result<HashMap<String, Option<f64>>> {
    let costed: Vec<(&QueueItem, Vec<String>)> = items
        .iter()
        .filter(|item| costed_state(item.state))
        .map(|item| (*item, item.run_ids()))
        .collect();
    let run_ids: Vec<String> = costed
        .iter()
        .flat_map(|(_, runs)| runs.iter().cloned())
        .collect();
    let costs = run_costs(conn, &run_ids)?;
    let mut out: HashMap<String, Option<f64>> =
        items.iter().map(|item| (item.id.clone(), None)).collect();
    for (item, runs) in costed {
        let mut total = 0.0;
        for run_id in &runs {
            total += costs.get(run_id).copied().unwrap_or(0.0);
        }
        out.insert(item.id.clone(), Some(run_stats::round_cost(total)));
    }
    Ok(out)
}

/// The run-tree cost of `run_id`: the stored figure of a run that has ended, else the live sum.
/// Only tests ask about a single run.
#[cfg(any(test, feature = "test-helpers"))]
pub(crate) fn run_cost(conn: &Connection, run_id: &str) -> Result<f64> {
    let id = run_id.to_string();
    Ok(run_costs(conn, std::slice::from_ref(&id))?
        .get(run_id)
        .copied()
        .unwrap_or(0.0))
}

/// The run-tree cost of each of `run_ids`, as [`run_cost`] has it, by run ID: the stored figures
/// with one query for them all, and the live sums of the runs whose stored figure isn't current
/// with a fixed number of queries ([`run_stats::tree_costs`]).
/// A run that no longer exists costs 0.
pub(crate) fn run_costs(conn: &Connection, run_ids: &[String]) -> Result<HashMap<String, f64>> {
    let mut costs: HashMap<String, f64> = run_ids.iter().map(|id| (id.clone(), 0.0)).collect();
    if run_ids.is_empty() {
        return Ok(costs);
    }
    let ids = serde_json::json!(run_ids).to_string();
    let mut stmt = conn.prepare(&format!(
        "SELECT id, {current}, tree_cost_usd FROM workflow_runs \
         WHERE id IN (SELECT value FROM json_each(:ids))",
        current = current_figures_sql()
    ))?;
    let stored = stmt
        .query_map(named_params! { ":ids": ids }, |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, bool>(1)?,
                r.get::<_, Option<f64>>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    // The runs whose stored figure isn't current have their live sums read together.
    let mut live: Vec<String> = Vec::new();
    for (id, current, cost) in stored {
        match (current, cost) {
            (true, Some(cost)) => {
                costs.insert(id, cost);
            }
            _ => live.push(id),
        }
    }
    for (id, cost) in run_stats::tree_costs(conn, &live)? {
        costs.insert(id, cost.unwrap_or(0.0));
    }
    Ok(costs)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::queue::{add_items, find_repo, list_items, DEFAULT_WORKFLOW};
    use crate::test_helpers::{
        create_test_conn, insert_test_repo, insert_test_wf_run, make_ticket,
    };
    use crate::tickets::TicketSyncer;

    /// Record an agent run of `cost` in `run`, and give the run its own agent parent, so that its
    /// agents aren't those of another test run.
    pub(crate) fn spend(conn: &Connection, run: &str, cost: f64) {
        let parent = format!("{run}-agent");
        // The parent and the cost row have no worktree, so that foreign keys can be on.
        conn.execute(
            "INSERT OR IGNORE INTO agent_runs (id, worktree_id, prompt, status, started_at) \
             VALUES (?1, NULL, 'p', 'completed', '2026-01-01T00:00:00Z')",
            [&parent],
        )
        .unwrap();
        conn.execute(
            "UPDATE workflow_runs SET parent_run_id = ?1 WHERE id = ?2",
            [&parent, run],
        )
        .unwrap();
        crate::test_helpers::insert_test_costed_agent_run(conn, &crate::new_id(), &parent, cost);
    }

    /// Make `child` a child run of `parent`.
    pub(crate) fn link_child(conn: &Connection, parent: &str, child: &str) {
        conn.execute(
            "UPDATE workflow_runs SET parent_workflow_run_id = ?1 WHERE id = ?2",
            [parent, child],
        )
        .unwrap();
    }

    fn queued_item(conn: &Connection) -> QueueItem {
        insert_test_repo(conn, "r1", "alpha", "/tmp/queue-cost-alpha");
        let syncer = TicketSyncer::new(conn);
        syncer
            .upsert_tickets("r1", &[make_ticket("1", "t")])
            .unwrap();
        let ticket = syncer.get_by_source_id("r1", "1").unwrap();
        let config = crate::config::Config::default();
        let repo = find_repo(conn, &config, "alpha").unwrap();
        add_items(conn, &repo, &[ticket], "main", DEFAULT_WORKFLOW).unwrap();
        list_items(conn).unwrap().remove(0)
    }

    #[test]
    fn a_child_run_takes_its_parent_over_and_the_sum_is_the_run_stats_one() {
        let conn = create_test_conn();
        let mut item = queued_item(&conn);
        insert_test_wf_run(&conn, "run1", "ticket-to-pr", "running", None);
        insert_test_wf_run(&conn, "child1", "iterate-pr", "running", None);
        link_child(&conn, "run1", "child1");
        spend(&conn, "run1", 12.0);
        spend(&conn, "child1", 9.5);
        item.workflow_run_id = Some("run1".into());
        item.state = QueueState::Running;

        assert_eq!(item_cost(&conn, &item).unwrap(), Some(21.5));
        let stats = run_stats::collect_run_stats(&conn, &["run1".to_string()]).unwrap();
        assert_eq!(stats.usage.cost_usd, 21.5);
    }

    #[test]
    fn the_same_costs_stored_in_another_order_give_the_same_cost() {
        let conn = create_test_conn();
        let item = queued_item(&conn);
        let mut costs = Vec::new();
        for (run, child, order) in [
            ("run1", "child1", [0.1, 0.2, 0.3]),
            ("run2", "child2", [0.3, 0.2, 0.1]),
        ] {
            insert_test_wf_run(&conn, run, "ticket-to-pr", "running", None);
            insert_test_wf_run(&conn, child, "iterate-pr", "running", None);
            link_child(&conn, run, child);
            spend(&conn, run, order[0]);
            spend(&conn, child, order[1]);
            spend(&conn, run, order[2]);
            let mut item = item.clone();
            item.workflow_run_id = Some(run.into());
            item.state = QueueState::Running;
            costs.push(item_cost(&conn, &item).unwrap());
        }
        assert_eq!(costs, vec![Some(0.6), Some(0.6)]);
    }

    #[test]
    fn the_prepare_and_merge_runs_count_too() {
        let conn = create_test_conn();
        let mut item = queued_item(&conn);
        for (run, cost) in [("run1", 3.0), ("prep1", 1.0), ("merge1", 2.5)] {
            insert_test_wf_run(&conn, run, "wf", "running", None);
            spend(&conn, run, cost);
        }
        item.workflow_run_id = Some("run1".into());
        item.prepare_run_id = Some("prep1".into());
        item.merge_run_id = Some("merge1".into());
        item.state = QueueState::Merging;
        assert_eq!(item_cost(&conn, &item).unwrap(), Some(6.5));
    }

    #[test]
    fn only_the_costed_states_have_a_cost_and_nothing_recorded_is_zero() {
        let conn = create_test_conn();
        let mut item = queued_item(&conn);
        assert_eq!(item_cost(&conn, &item).unwrap(), None, "pending");
        for state in QueueState::ALL {
            item.state = state;
            assert_eq!(
                item_cost(&conn, &item).unwrap().is_some(),
                costed_state(state),
                "{state:?}"
            );
        }
        // A run with no recorded cost, and one that is gone.
        insert_test_wf_run(&conn, "run1", "ticket-to-pr", "running", None);
        item.workflow_run_id = Some("run1".into());
        item.merge_run_id = Some("gone".into());
        item.state = QueueState::Running;
        assert_eq!(item_cost(&conn, &item).unwrap(), Some(0.0));
    }

    #[test]
    fn a_stopped_attempt_counts_with_the_attempt_after_it_in_the_cost_and_the_cap() {
        use crate::session::stopped_cost::{fill_stopped_run_cost, StoppedCost};
        use std::path::Path;

        let conn = create_test_conn();
        let mut item = queued_item(&conn);
        insert_test_wf_run(&conn, "run1", "ticket-to-pr", "running", None);
        item.workflow_run_id = Some("run1".into());
        item.state = QueueState::Running;
        // The attempt after the stopped one completed, with a result cost of $5.
        spend(&conn, "run1", 5.0);
        // The first attempt stopped at its turn limit: no result, so no cost yet.
        let sid = "11111111-2222-3333-4444-555555555501";
        conn.execute(
            "INSERT INTO agent_runs (id, worktree_id, prompt, status, started_at, runtime, \
             session_id, parent_run_id) VALUES ('stopped', NULL, 'p', 'failed', \
             '2026-12-02T10:00:00Z', 'claude', ?1, 'run1-agent')",
            [sid],
        )
        .unwrap();
        let cap = 10.0;
        let before = item_cost(&conn, &item).unwrap().unwrap();
        assert_eq!(before, 5.0);
        assert!(
            before <= cap,
            "the completed attempt alone is under the cap"
        );

        let claude_dir = tempfile::tempdir().unwrap();
        crate::session::stopped_cost::write_test_transcript(
            claude_dir.path(),
            Path::new("/work/feat-1"),
            sid,
            include_str!("../session/testdata/stopped-max-turns.jsonl"),
        );
        let conn = std::sync::Mutex::new(conn);
        assert_eq!(
            fill_stopped_run_cost(
                &conn,
                "stopped",
                "implement",
                Path::new("/work/feat-1"),
                Some(claude_dir.path()),
                std::time::Duration::ZERO,
            ),
            StoppedCost::Stored
        );
        let conn = conn.into_inner().unwrap();

        // $12.3456 from the transcript's cost-state, and the $5 after it.
        let after = item_cost(&conn, &item).unwrap().unwrap();
        assert_eq!(after, 17.3456);
        assert!(
            after > cap,
            "over the cap only because the stopped attempt counts"
        );
        assert_eq!(run_stats::tree_cost(&conn, "run1").unwrap(), Some(17.3456));
    }

    #[test]
    fn an_ended_run_uses_its_stored_figure() {
        let conn = create_test_conn();
        let mut item = queued_item(&conn);
        insert_test_wf_run(&conn, "run1", "ticket-to-pr", "completed", None);
        spend(&conn, "run1", 4.0);
        conn.execute(
            "UPDATE workflow_runs SET ended_at = '2026-01-01T01:00:00Z', \
             figures_ended_at = '2026-01-01T01:00:00Z', tree_cost_usd = 7.0 WHERE id = 'run1'",
            [],
        )
        .unwrap();
        item.workflow_run_id = Some("run1".into());
        item.state = QueueState::Merged;
        assert_eq!(item_cost(&conn, &item).unwrap(), Some(7.0));

        // Resumed since: the stored figure isn't current, so the live sum counts.
        conn.execute(
            "UPDATE workflow_runs SET status = 'running', ended_at = NULL WHERE id = 'run1'",
            [],
        )
        .unwrap();
        assert_eq!(item_cost(&conn, &item).unwrap(), Some(4.0));
    }

    #[test]
    fn the_costs_of_several_runs_read_together_are_each_runs_cost() {
        let conn = create_test_conn();
        insert_test_wf_run(&conn, "ended", "ticket-to-pr", "completed", None);
        spend(&conn, "ended", 4.0);
        conn.execute(
            "UPDATE workflow_runs SET ended_at = '2026-01-01T01:00:00Z', \
             figures_ended_at = '2026-01-01T01:00:00Z', tree_cost_usd = 7.0 WHERE id = 'ended'",
            [],
        )
        .unwrap();
        insert_test_wf_run(&conn, "live", "ticket-to-pr", "running", None);
        insert_test_wf_run(&conn, "child", "iterate-pr", "running", None);
        link_child(&conn, "live", "child");
        spend(&conn, "live", 1.5);
        spend(&conn, "child", 2.0);
        insert_test_wf_run(&conn, "nothing", "ticket-to-pr", "running", None);

        let ids: Vec<String> = ["ended", "live", "nothing", "gone", "ended"]
            .map(String::from)
            .to_vec();
        let costs = run_costs(&conn, &ids).unwrap();
        let expected = [
            ("ended", 7.0),
            ("live", 3.5),
            ("nothing", 0.0),
            ("gone", 0.0),
        ];
        assert_eq!(costs.len(), expected.len(), "{costs:?}");
        for (id, cost) in expected {
            assert_eq!(costs[id], cost, "{id}");
            assert_eq!(run_cost(&conn, id).unwrap(), cost, "{id}");
        }
        assert!(run_costs(&conn, &[]).unwrap().is_empty());
    }

    /// The costs of many items, read with one read of their runs (#4666), are those of each item
    /// on its own: two items that share a run both count it, an item in a state without a cost
    /// has none, and no items read nothing.
    #[test]
    fn the_costs_of_many_items_are_those_of_each_item() {
        let conn = create_test_conn();
        let base = queued_item(&conn);
        for (run, cost) in [("run1", 3.0), ("run2", 1.25), ("merge1", 2.5)] {
            insert_test_wf_run(&conn, run, "wf", "running", None);
            spend(&conn, run, cost);
        }
        let item = |id: &str, state, run: &str, merge: Option<&str>| {
            let mut item = base.clone();
            item.id = id.to_string();
            item.state = state;
            item.workflow_run_id = Some(run.to_string());
            item.merge_run_id = merge.map(String::from);
            item
        };
        let items = [
            item("a", QueueState::Merging, "run1", Some("merge1")),
            item("b", QueueState::Running, "merge1", None),
            item("c", QueueState::Running, "run2", None),
            item("d", QueueState::Parked, "run2", None),
        ];
        let costs = item_costs(&conn, &items.iter().collect::<Vec<_>>()).unwrap();
        for item in &items {
            assert_eq!(
                costs[&item.id],
                item_cost(&conn, item).unwrap(),
                "{}",
                item.id
            );
        }
        assert_eq!(costs["a"], Some(5.5));
        assert_eq!(costs["b"], Some(2.5));
        assert_eq!(costs["d"], None);

        let sink = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        let none = crate::db::with_statement_sink(&sink, || item_costs(&conn, &[]).unwrap());
        assert!(none.is_empty());
        assert_eq!(sink.load(std::sync::atomic::Ordering::Relaxed), 0);
    }
}
