//! What holds a run when nobody has to act (#3929): a free queue slot, another merge, or the
//! usage limit.
//!
//! The run's own `waiting_on` names only the pool it waits for a place in. What that means, and
//! which merge goes first, the queue knows: it is read with the same rules the queue item uses
//! ([`super::pool_wait`]), so a run and its item agree.
//!
//! [`RunWaits::wait`] is the one entry point for a run's wait. The web API and the MCP server
//! call it (or [`run_wait_for`] for one run) and assemble nothing themselves.

use std::cell::OnceCell;
use std::collections::{HashMap, HashSet};

use chrono::Utc;
use runkon_ops::PoolView;
use rusqlite::{named_params, Connection};

use super::pool_wait::{
    held_merge, is_own_merge_pool_of, item_slot_wait, last_answers, merge_ahead_in_pool,
    pool_wait_of, slot_wait, slot_wait_of, PoolWait, WaitingForSlot,
};
use super::reads::QueueReads;
use super::step_pools::StepPools;
use super::store::Stores;
use super::{QueueItem, QueueState};
use crate::error::Result;
use crate::waits::{
    first_questions_in_trees, person_request_for_run, person_request_for_run_with, root_run_id,
    run_usage_limit, run_wait, tree_gate_request, PersonRequest, ResourceWait, Subject, Wait,
};
use crate::workflow::{
    get_run_place, ConductorWorkflowRun, GateKind, WaitingOn, WorkflowRunStatus,
};

/// The live queue items, the pools, and the item each run in their trees belongs to.
#[derive(Debug, Default)]
struct QueueHolds {
    items: Vec<QueueItem>,
    pools: Vec<PoolView>,
    /// Run id to `(item id, the item's run it descends from)`, for every run in the tree of a
    /// live item's ticket run, `prepare-merge` run or merge run. The nearest such ancestor wins, then queue order,
    /// as in [`crate::waits::person_request_for_run`].
    owners: HashMap<String, (String, String)>,
}

impl QueueHolds {
    #[cfg(test)]
    fn read(conn: &Connection) -> Result<Self> {
        Self::read_with(conn, &QueueReads::now(conn))
    }

    /// The holds from the live items and the pools of `reads`. The trees of all the items' runs
    /// are read in one query.
    fn read_with(conn: &Connection, reads: &QueueReads<'_>) -> Result<Self> {
        let items = reads.items()?.to_vec();
        let pools = reads.views()?.to_vec();
        let mut roots: Vec<&str> = Vec::new();
        let mut seen = HashSet::new();
        for item in &items {
            let own = [
                &item.workflow_run_id,
                &item.prepare_run_id,
                &item.merge_run_id,
            ];
            for root in own.into_iter().flatten() {
                if seen.insert(root.as_str()) {
                    roots.push(root.as_str());
                }
            }
        }
        let trees = run_trees(conn, &roots)?;
        // The nearest ancestor wins, and on a tie the first item in queue order.
        let mut nearest: HashMap<String, (u32, String, String)> = HashMap::new();
        for item in &items {
            let own = [
                &item.workflow_run_id,
                &item.prepare_run_id,
                &item.merge_run_id,
            ];
            for root in own.into_iter().flatten() {
                for (run_id, depth) in trees.get(root).into_iter().flatten() {
                    if nearest.get(run_id).is_none_or(|(d, ..)| *depth < *d) {
                        nearest.insert(run_id.clone(), (*depth, item.id.clone(), root.clone()));
                    }
                }
            }
        }
        let owners = nearest
            .into_iter()
            .map(|(run_id, (_, item_id, root))| (run_id, (item_id, root)))
            .collect();
        Ok(Self {
            items,
            pools,
            owners,
        })
    }

    /// The slot or merge the queue holds `run_id` for.
    fn hold(&self, conn: &Connection, run_id: &str) -> Result<Option<ResourceWait>> {
        let Some((item_id, item_run)) = self.owners.get(run_id) else {
            return outside_hold(conn, run_id);
        };
        let Some(item) = self.items.iter().find(|i| i.id == *item_id) else {
            return Ok(None);
        };
        match item.state {
            QueueState::Running | QueueState::Gated | QueueState::Preparing
                if item.own_run_id() == Some(item_run.as_str()) =>
            {
                Ok(item_slot_wait(conn, item)?.as_ref().map(ResourceWait::from))
            }
            QueueState::Merging if item.merge_run_id.as_deref() == Some(item_run.as_str()) => {
                if let Some((_, ahead)) = held_merge(conn, &self.items, &self.pools, item)? {
                    return Ok(Some(ResourceWait::merge_of(ahead.label(), ahead.pr_number)));
                }
                Ok(item_slot_wait(conn, item)?.as_ref().map(ResourceWait::from))
            }
            _ => Ok(None),
        }
    }
}

/// The runs of the tree of each of `roots`, each with its depth under the root, in one query. A
/// root is in its own tree also when it has no row.
fn run_trees(conn: &Connection, roots: &[&str]) -> Result<HashMap<String, Vec<(String, u32)>>> {
    let mut trees: HashMap<String, Vec<(String, u32)>> = HashMap::new();
    if roots.is_empty() {
        return Ok(trees);
    }
    let mut stmt = conn.prepare_cached(
        "WITH RECURSIVE down(root, run_id, depth) AS (
           SELECT j.value, j.value, 0 FROM json_each(:roots) j
           UNION ALL
           SELECT d.root, r.id, d.depth + 1
           FROM down d CROSS JOIN workflow_runs r ON r.parent_workflow_run_id = d.run_id
           WHERE d.depth < 64
         )
         SELECT root, run_id, depth FROM down",
    )?;
    let roots = serde_json::json!(roots).to_string();
    let rows = stmt.query_map(named_params! { ":roots": roots }, |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, u32>(2)?,
        ))
    })?;
    for row in rows {
        let (root, run_id, depth) = row?;
        trees.entry(root).or_default().push((run_id, depth));
    }
    Ok(trees)
}

/// The slot that a run started outside the queue waits for (#4086).
fn outside_hold(conn: &Connection, run_id: &str) -> Result<Option<ResourceWait>> {
    let Some(wait) = slot_wait(conn, run_id)? else {
        return Ok(None);
    };
    let place = get_run_place(conn, &root_run_id(conn, run_id)?)?;
    Ok(place.is_outside().then(|| ResourceWait::from(&wait)))
}

/// What holds runs, for a list of them. The live queue is read once, on the first run that
/// needs it: a list of finished runs never reads it.
#[derive(Debug, Default)]
pub struct RunWaits {
    holds: OnceCell<QueueHolds>,
}

impl RunWaits {
    pub fn new() -> Self {
        Self::default()
    }

    /// The queue, read once. A failed read is logged and gives an empty queue, so runs show no
    /// queue hold rather than fail.
    fn holds(&self, conn: &Connection) -> &QueueHolds {
        self.holds
            .get_or_init(|| holds_or_empty(QueueHolds::read_with(conn, &QueueReads::now(conn))))
    }

    /// `run`'s one wait. A finished run can only wait for its usage limit (a failed run that
    /// resumes later). A live run waits for a person if one has to answer something about it;
    /// else for a slot when it is in the tree of a `gated` or `merging` item whose run waits for
    /// one, or of a run started outside the queue that does, or for another merge when the item
    /// is a held `merging` one; else for its usage
    /// limit, if it has one. A failed lookup is logged and leaves that part out.
    pub fn wait(&self, conn: &Connection, run: &ConductorWorkflowRun) -> Option<Wait> {
        wait_of(
            conn,
            run,
            || person_request_for_run(conn, &run.id),
            || self.holds(conn),
        )
    }
}

/// `run`'s one wait, as [`RunWaits::wait`] says, with its person request from `person` and the
/// queue's holds from `holds`, each asked for only when it is needed.
fn wait_of<'h>(
    conn: &Connection,
    run: &ConductorWorkflowRun,
    person: impl FnOnce() -> Result<Option<crate::waits::PersonRequest>>,
    holds: impl FnOnce() -> &'h QueueHolds,
) -> Option<Wait> {
    if run.status.is_terminal() {
        return run_wait(None, run_usage_limit(run));
    }
    // A paused tree (#3911) waits for its resume, not for a person: a gate it waits at
    // stays answerable, and its answer counts after the resume.
    if let Some(paused) = paused_wait(run) {
        return run_wait(None, Some(paused));
    }
    let person = person().unwrap_or_else(|e| {
        tracing::warn!(
            run_id = run.id.as_str(),
            "person_request_for_run failed: {e}"
        );
        None
    });
    if person.is_some() {
        return run_wait(person, None);
    }
    let hold = match holds().hold(conn, &run.id) {
        Ok(hold) => hold,
        Err(e) => {
            tracing::warn!(run_id = run.id.as_str(), "queue hold lookup failed: {e}");
            None
        }
    };
    run_wait(
        None,
        hold.or_else(|| automatic_wait(run))
            .or_else(|| run_usage_limit(run)),
    )
}

/// What each run of a page waits for, and the pool of each of their active steps, read with a
/// fixed number of statements whatever the number of runs and of queue items (#4495).
///
/// [`RunPage::wait`] is [`RunWaits::wait`] of the run, and [`RunPage::step_pools`] the pools
/// that [`StepPools::now_if`] reads. Each kind of data is read once for the page: the live
/// queue and the pools through one store, the ancestry of the runs with the rows of those runs, the
/// person gates of all their trees, the agent questions of the trees without a gate, and the
/// answers that the runs that wait for a place gave up their place after.
pub struct RunPage {
    waits: HashMap<String, Option<Wait>>,
    step_pools: StepPools,
}

/// The data a [`RunPage`] reads its waits from.
struct PageData<'a> {
    /// The live items; `None` when they couldn't be read.
    items: Option<&'a [QueueItem]>,
    pools: &'a [PoolView],
    ancestry: &'a crate::workflow::RunAncestry,
}

impl RunPage {
    /// The waits of `runs`, and the pools of the steps of the runs `with_steps` (those with a
    /// running or waiting step). A failed read of a wait is logged and leaves that part out, as
    /// [`RunWaits::wait`] does; pools that can't be read are an error, as for
    /// [`StepPools::now_if`].
    pub fn read(
        conn: &Connection,
        runs: &[ConductorWorkflowRun],
        with_steps: &[&str],
    ) -> Result<Self> {
        let now = Utc::now();
        let live: Vec<&ConductorWorkflowRun> = runs
            .iter()
            .filter(|run| !run.status.is_terminal() && paused_wait(run).is_none())
            .collect();
        let any_steps = !with_steps.is_empty();
        let mut page = RunPage {
            waits: HashMap::new(),
            step_pools: StepPools::default(),
        };
        let (items, pools) = if any_steps || !live.is_empty() {
            read_queue(conn, now, any_steps)?
        } else {
            (None, None)
        };
        let mut seeds: Vec<String> = live.iter().map(|run| run.id.clone()).collect();
        seeds.extend(with_steps.iter().map(|id| id.to_string()));
        for item in items.iter().flatten() {
            let runs = [
                &item.workflow_run_id,
                &item.prepare_run_id,
                &item.merge_run_id,
            ];
            seeds.extend(runs.into_iter().flatten().cloned());
        }
        seeds.sort();
        seeds.dedup();
        let ancestry = if seeds.is_empty() {
            Some(crate::workflow::RunAncestry::default())
        } else {
            crate::workflow::RunAncestry::read(conn, &seeds)
                .inspect_err(|e| tracing::warn!("run ancestry for the run waits failed: {e}"))
                .ok()
        };
        // The pools of the steps, read only when a step is active, as `StepPools::now_if` does.
        if let (true, Some(pools)) = (any_steps, &pools) {
            // A run that isn't found has no ancestors.
            let known = ancestry.as_ref().map(|a| &a.chains);
            let chains = with_steps
                .iter()
                .filter_map(|id| {
                    let chain = known?.get(*id).cloned().unwrap_or_default();
                    Some((id.to_string(), chain))
                })
                .collect();
            let items = items.as_deref().unwrap_or_default();
            page.step_pools = StepPools::read_with_items(conn, pools, items, chains)?;
        }
        let data = ancestry.as_ref().map(|ancestry| PageData {
            items: items.as_deref(),
            pools: pools.as_deref().unwrap_or_default(),
            ancestry,
        });
        let live_waits = match &data {
            Some(data) => data.waits(conn, &live),
            // Without the ancestry, nothing that holds a live run can be told.
            None => live
                .iter()
                .map(|run| {
                    let wait = automatic_wait(run).or_else(|| run_usage_limit(run));
                    (run.id.clone(), run_wait(None, wait))
                })
                .collect(),
        };
        for run in runs {
            let wait = if run.status.is_terminal() {
                run_wait(None, run_usage_limit(run))
            } else if let Some(paused) = paused_wait(run) {
                run_wait(None, Some(paused))
            } else {
                live_waits.get(&run.id).cloned().flatten()
            };
            page.waits.insert(run.id.clone(), wait);
        }
        Ok(page)
    }

    /// `run`'s one wait, as [`RunWaits::wait`] gives it. A run that wasn't on the page has its
    /// own lookup.
    pub fn wait(&self, conn: &Connection, run: &ConductorWorkflowRun) -> Option<Wait> {
        match self.waits.get(&run.id) {
            Some(wait) => wait.clone(),
            None => run_wait_for(conn, run),
        }
    }

    /// The pools of the active steps of the runs `with_steps`.
    pub fn step_pools(&self) -> &StepPools {
        &self.step_pools
    }
}

/// The live items and the pools, through one store. With `need_pools`, pools that can't be read
/// are an error; otherwise a failed read is logged and gives `None`.
#[allow(clippy::type_complexity)]
fn read_queue(
    conn: &Connection,
    now: chrono::DateTime<Utc>,
    need_pools: bool,
) -> Result<(Option<Vec<QueueItem>>, Option<Vec<PoolView>>)> {
    let stores = match Stores::on(conn) {
        Ok(stores) => stores,
        Err(e) if need_pools => return Err(e),
        Err(e) => {
            tracing::warn!("queue lookup for run waits failed: {e}");
            return Ok((None, None));
        }
    };
    let pools = match stores.pool_views(now) {
        Ok(pools) => Some(pools),
        Err(e) if need_pools => return Err(e),
        Err(e) => {
            tracing::warn!("pool lookup for run waits failed: {e}");
            None
        }
    };
    let items = super::store::live_items_on(&stores, conn)
        .inspect_err(|e| tracing::warn!("queue lookup for run waits failed: {e}"))
        .ok();
    Ok((items, pools))
}

/// The answer a person gave last in a waiting run ([`super::pool_wait`]'s `last_answer`), or why
/// it couldn't be read.
type AnswerOf<'f> =
    dyn FnMut(&PoolWait) -> std::result::Result<Option<(String, String)>, String> + 'f;

/// Who a person request about a run is asked of, and in which tree its gates are.
#[derive(Debug, Clone)]
struct Asked {
    /// The run whose tree holds the gates: the queue item's run, else the root.
    tree_root: String,
    subject: Subject,
    /// Whether a pending agent question counts when no gate does: not for a queue item's run.
    questions: bool,
}

impl PageData<'_> {
    /// The waits of the live runs `live` (none finished or paused), by run id.
    fn waits(
        &self,
        conn: &Connection,
        live: &[&ConductorWorkflowRun],
    ) -> HashMap<String, Option<Wait>> {
        let mut persons = self.person_requests(conn, live);
        let holds = self.holds(conn, live, &persons);
        live.iter()
            .map(|run| {
                let wait = match persons.remove(&run.id).flatten() {
                    Some(person) => run_wait(Some(person), None),
                    None => {
                        let hold = holds.get(&run.id).cloned().flatten();
                        run_wait(
                            None,
                            hold.or_else(|| automatic_wait(run))
                                .or_else(|| run_usage_limit(run)),
                        )
                    }
                };
                (run.id.clone(), wait)
            })
            .collect()
    }

    /// `run_id` and its ancestors, the run first.
    fn chain(&self, run_id: &str) -> &[String] {
        self.ancestry
            .chains
            .get(run_id)
            .map(Vec::as_slice)
            .unwrap_or_default()
    }

    /// The live item whose ticket run or merge run is `run_id` or its nearest ancestor, with
    /// that run, as `crate::waits::live_queue_item_of` finds it.
    fn live_item_of(&self, items: &[QueueItem], run_id: &str) -> Option<(String, String)> {
        self.chain(run_id).iter().find_map(|ancestor| {
            items
                .iter()
                .find(|item| {
                    [&item.workflow_run_id, &item.merge_run_id]
                        .into_iter()
                        .flatten()
                        .any(|run| run == ancestor)
                })
                .map(|item| (item.id.clone(), ancestor.clone()))
        })
    }

    /// The item whose ticket run, `prepare-merge` run or merge run is `run_id` or its nearest
    /// ancestor, the first in queue order, with that run, as `QueueHolds` finds it.
    fn owner_of(&self, items: &[QueueItem], run_id: &str) -> Option<(String, String)> {
        self.chain(run_id).iter().find_map(|ancestor| {
            items
                .iter()
                .find(|item| {
                    [
                        &item.workflow_run_id,
                        &item.prepare_run_id,
                        &item.merge_run_id,
                    ]
                    .into_iter()
                    .flatten()
                    .any(|run| run == ancestor)
                })
                .map(|item| (item.id.clone(), ancestor.clone()))
        })
    }

    /// [`person_request_for_run`] of each of `live`, by run id: `None` for a run nobody is
    /// asked about, and for each run when the queue or a batch can't be read (logged).
    fn person_requests(
        &self,
        conn: &Connection,
        live: &[&ConductorWorkflowRun],
    ) -> HashMap<String, Option<PersonRequest>> {
        let Some(items) = self.items else {
            return live.iter().map(|run| (run.id.clone(), None)).collect();
        };
        let asked: Vec<(&str, Asked)> = live
            .iter()
            .map(|run| {
                let asked = match self.live_item_of(items, &run.id) {
                    Some((item_id, item_run)) => Asked {
                        tree_root: item_run,
                        subject: Subject::QueueItem { id: item_id },
                        questions: false,
                    },
                    None => {
                        let root = self.ancestry.root_of(&run.id).to_string();
                        Asked {
                            subject: Subject::Run { id: root.clone() },
                            tree_root: root,
                            questions: true,
                        }
                    }
                };
                (run.id.as_str(), asked)
            })
            .collect();
        let mut roots: Vec<String> = asked.iter().map(|(_, a)| a.tree_root.clone()).collect();
        roots.sort();
        roots.dedup();
        let gates = match crate::workflow::person_gates_in_trees(conn, &roots) {
            Ok(gates) => gates,
            Err(e) => {
                tracing::warn!("person gates for the run waits failed: {e}");
                return live.iter().map(|run| (run.id.clone(), None)).collect();
            }
        };
        let mut out: HashMap<String, Option<PersonRequest>> = asked
            .iter()
            .map(|(run_id, asked)| {
                let request = gates.get(&asked.tree_root).and_then(|gates| {
                    gates
                        .iter()
                        .find_map(|gate| tree_gate_request(gate, asked.subject.clone()))
                });
                (run_id.to_string(), request)
            })
            .collect();
        let mut question_roots: Vec<String> = asked
            .iter()
            .filter(|(run_id, asked)| asked.questions && out[*run_id].is_none())
            .map(|(_, asked)| asked.tree_root.clone())
            .collect();
        question_roots.sort();
        question_roots.dedup();
        if question_roots.is_empty() {
            return out;
        }
        match first_questions_in_trees(conn, &question_roots) {
            Ok(questions) => {
                for (run_id, of_run) in &asked {
                    let request = out.get_mut(*run_id).expect("every live run is asked");
                    if of_run.questions && request.is_none() {
                        *request = questions.get(&of_run.tree_root).cloned();
                    }
                }
            }
            Err(e) => tracing::warn!("agent questions for the run waits failed: {e}"),
        }
        out
    }

    /// The queue hold of each of `live` that nobody is asked about, by run id, as
    /// [`QueueHolds::hold`] gives it. The answers the waits need are read in one query.
    fn holds(
        &self,
        conn: &Connection,
        live: &[&ConductorWorkflowRun],
        persons: &HashMap<String, Option<PersonRequest>>,
    ) -> HashMap<String, Option<ResourceWait>> {
        let held: Vec<&ConductorWorkflowRun> = live
            .iter()
            .copied()
            .filter(|run| persons.get(&run.id).is_none_or(Option::is_none))
            .collect();
        // First the waits whose answers are needed, then the holds with those answers.
        let mut needed: Vec<PoolWait> = Vec::new();
        for run in &held {
            let _ = self.hold(run, &mut |wait| {
                needed.push(wait.clone());
                Ok(None)
            });
        }
        let answers = if needed.is_empty() {
            Ok(HashMap::new())
        } else {
            let waits: Vec<&PoolWait> = needed.iter().collect();
            last_answers(conn, &waits)
        };
        held.iter()
            .map(|run| {
                // A run that needs no answer doesn't fail when the answers can't be read.
                let hold = self.hold(run, &mut |wait| match &answers {
                    Ok(answers) => Ok(answers
                        .get(&(wait.run_id.clone(), wait.step.clone()))
                        .cloned()),
                    Err(e) => Err(format!("{e}")),
                });
                let hold = hold.unwrap_or_else(|e| {
                    tracing::warn!(run_id = run.id.as_str(), "queue hold lookup failed: {e}");
                    None
                });
                (run.id.clone(), hold)
            })
            .collect()
    }

    /// The row of the run `run_id`, as the ancestry read it.
    fn row(&self, run_id: &str) -> Option<&crate::workflow::AncestorRow> {
        self.ancestry.rows.get(run_id)
    }

    /// [`QueueHolds::hold`] of `run`, with `answer` giving [`super::pool_wait`]'s last answer
    /// of a wait.
    fn hold(
        &self,
        run: &ConductorWorkflowRun,
        answer: &mut AnswerOf<'_>,
    ) -> std::result::Result<Option<ResourceWait>, String> {
        let items = self.items.unwrap_or_default();
        let Some((item_id, item_run)) = self.owner_of(items, &run.id) else {
            return self.outside_hold(run, answer);
        };
        let Some(item) = items.iter().find(|i| i.id == item_id) else {
            return Ok(None);
        };
        match item.state {
            QueueState::Running | QueueState::Gated | QueueState::Preparing
                if item.own_run_id() == Some(item_run.as_str()) =>
            {
                Ok(self
                    .item_slot_wait(item, answer)?
                    .as_ref()
                    .map(ResourceWait::from))
            }
            QueueState::Merging if item.merge_run_id.as_deref() == Some(item_run.as_str()) => {
                if let Some(ahead) = self.held_merge(items, item) {
                    return Ok(Some(ResourceWait::merge_of(ahead.label(), ahead.pr_number)));
                }
                Ok(self
                    .item_slot_wait(item, answer)?
                    .as_ref()
                    .map(ResourceWait::from))
            }
            _ => Ok(None),
        }
    }

    /// [`outside_hold`] of `run`.
    fn outside_hold(
        &self,
        run: &ConductorWorkflowRun,
        answer: &mut AnswerOf<'_>,
    ) -> std::result::Result<Option<ResourceWait>, String> {
        let row = self.row(&run.id).map_or(run, |row| &row.run);
        let Some(wait) = pool_wait_of(row) else {
            return Ok(None);
        };
        let root = self.ancestry.root_of(&run.id);
        let outside = self.row(root).is_some_and(|row| row.place.is_outside());
        if !outside {
            return Ok(None);
        }
        let answered = answer(&wait)?;
        Ok(Some(ResourceWait::from(&slot_wait_of(wait, answered))))
    }

    /// [`item_slot_wait`] of `item`.
    fn item_slot_wait(
        &self,
        item: &QueueItem,
        answer: &mut AnswerOf<'_>,
    ) -> std::result::Result<Option<WaitingForSlot>, String> {
        let Some(run_id) = item.own_run_id() else {
            return Ok(None);
        };
        let Some(row) = self.row(run_id) else {
            return Ok(None);
        };
        let Some(wait) = pool_wait_of(&row.run) else {
            return Ok(None);
        };
        if item.state == QueueState::Merging && is_own_merge_pool_of(&row.place, &wait.pool) {
            return Ok(None);
        }
        let answered = answer(&wait)?;
        Ok(Some(slot_wait_of(wait, answered)))
    }

    /// The merge that the suspended merge of `item` lets go first, as [`held_merge`] finds it.
    fn held_merge<'i>(&self, items: &'i [QueueItem], item: &QueueItem) -> Option<&'i QueueItem> {
        if item.state != QueueState::Merging {
            return None;
        }
        let row = self.row(item.merge_run_id.as_deref()?)?;
        let wait = pool_wait_of(&row.run)?;
        if !is_own_merge_pool_of(&row.place, &wait.pool) {
            return None;
        }
        merge_ahead_in_pool(items, self.pools, &wait.pool, item)
    }
}

/// The wait of a run whose tree is paused (#3911): `waiting` on `WaitingOn::Paused`, its own
/// pause or that of a run under it, which shows on its ancestors. `None` for any other run,
/// one whose pause was asked for but hasn't taken effect yet among them.
pub fn paused_wait(run: &crate::workflow::WorkflowRun) -> Option<ResourceWait> {
    if run.status != WorkflowRunStatus::Waiting {
        return None;
    }
    match run.waiting_on.as_ref()? {
        WaitingOn::Paused {
            by,
            reason,
            step,
            since,
            ..
        } => Some(ResourceWait::Paused {
            by: by.clone(),
            reason: reason.clone(),
            since: since.clone(),
            step: step.clone(),
        }),
        _ => None,
    }
}

/// The wait a `waiting` run's own `waiting_on` gives when nothing above applies: a PR gate,
/// which a resolver decides (`Automatic`), waits for the PR's checks or approvals. A child's
/// wait shows on its ancestors (runkon 0.16+), so a parent waits on the same PR.
///
/// A `Person` wait gives nothing here: the person request above comes from the gate rows,
/// which have the step ids an answer needs. A `Resource` wait is a queue hold, which
/// is read above.
fn automatic_wait(run: &ConductorWorkflowRun) -> Option<ResourceWait> {
    if run.status != WorkflowRunStatus::Waiting {
        return None;
    }
    match run.waiting_on.as_ref()? {
        WaitingOn::Automatic(wait)
            if matches!(wait.kind, GateKind::PrChecks | GateKind::PrApproval) =>
        {
            Some(ResourceWait::PrChecks)
        }
        WaitingOn::Automatic(_)
        | WaitingOn::Person(_)
        | WaitingOn::Resource { .. }
        | WaitingOn::Paused { .. } => None,
    }
}

/// [`RunWaits::wait`] for one run.
pub fn run_wait_for(conn: &Connection, run: &ConductorWorkflowRun) -> Option<Wait> {
    RunWaits::new().wait(conn, run)
}

/// [`run_wait_for`] with the live items and the pools of `reads`, shared with the other readers
/// of one request.
pub fn run_wait_for_with(
    conn: &Connection,
    reads: &QueueReads<'_>,
    run: &ConductorWorkflowRun,
) -> Option<Wait> {
    let holds = OnceCell::new();
    wait_of(
        conn,
        run,
        || person_request_for_run_with(conn, reads, &run.id),
        || holds.get_or_init(|| holds_or_empty(QueueHolds::read_with(conn, reads))),
    )
}

/// `read`, or an empty queue when it failed, which is logged: runs then show no queue hold rather
/// than fail.
fn holds_or_empty(read: Result<QueueHolds>) -> QueueHolds {
    read.unwrap_or_else(|e| {
        tracing::warn!("queue lookup for run waits failed: {e}");
        QueueHolds::default()
    })
}

#[cfg(test)]
mod tests {
    use runkon_pool::{Holder, PoolKey};

    use super::*;
    use crate::config::Config;
    use crate::queue::runkon::item::{merge_pool, AGENT_POOL};
    use crate::queue::{fill_pool, inherit_wait, set_pr_number, suspend_for_place};
    use crate::test_helpers::setup_db;
    use crate::waits::test_support::{gate, queue_item, run};

    /// Answer the gate `step_id` as a person would, leaving its run waiting.
    fn answer(conn: &Connection, step_id: &str) {
        conn.execute(
            "UPDATE workflow_run_steps SET status = 'completed', \
             gate_approved_at = '2026-12-16T11:00:00Z', gate_approved_by = 'someone', \
             ended_at = '2026-12-16T11:00:00Z' WHERE id = ?1",
            [step_id],
        )
        .unwrap();
    }

    fn get(conn: &Connection, id: &str) -> ConductorWorkflowRun {
        crate::workflow::get_workflow_run(conn, id)
            .unwrap()
            .unwrap()
    }

    fn wait_of(conn: &Connection, id: &str) -> Option<Wait> {
        run_wait_for(conn, &get(conn, id))
    }

    fn item_wait(conn: &Connection, id: &str) -> Option<Wait> {
        crate::queue::snapshot(conn, &Config::default())
            .unwrap()
            .into_iter()
            .find(|e| e.item.id == id)
            .unwrap()
            .wait
    }

    #[test]
    fn a_merge_held_behind_another_merge_waits_for_it_like_its_item() {
        let conn = setup_db();
        // A merge that has the place in its base's pool: no run recorded yet.
        let ahead = queue_item(&conn, "9", "merging", Some("old-9"), None);
        set_pr_number(&conn, &ahead, 77).unwrap();
        let pool = merge_pool("test-repo", "main");
        fill_pool(&conn, &pool, &Holder::queue_item(&ahead, "merge"));
        // A merge whose gate was answered: it gave its place up and waits for one.
        run(&conn, "m1", "verify-and-merge", "waiting", None);
        gate(&conn, "g1", "m1", "human_review", "waiting");
        answer(&conn, "g1");
        suspend_for_place(&conn, "m1", &pool, "merge");
        let held = queue_item(&conn, "5", "merging", Some("old-5"), Some("m1"));
        set_pr_number(&conn, &held, 55).unwrap();

        let want = Wait::Resource(ResourceWait::Merge {
            ticket: "test-repo#9".into(),
            pr: Some(77),
        });
        assert_eq!(wait_of(&conn, "m1"), Some(want.clone()));
        assert_eq!(item_wait(&conn, &held), Some(want));
    }

    /// A merge whose script waits for a pool of its repo's (#4094) waits for no merge, also while
    /// another has a place in that pool.
    #[test]
    fn a_merge_that_waits_for_another_pool_names_that_pool() {
        let conn = setup_db();
        let simulator = PoolKey::new("simulator");
        run(&conn, "m1", "verify-and-merge", "waiting", None);
        run(&conn, "m2", "verify-and-merge", "running", None);
        fill_pool(&conn, &simulator, &Holder::run("m2", "merged-suites"));
        suspend_for_place(&conn, "m1", &simulator, "merged-suites");
        queue_item(&conn, "9", "merging", Some("old-9"), Some("m2"));
        let waits = queue_item(&conn, "5", "merging", Some("old-5"), Some("m1"));

        let want = Wait::Resource(ResourceWait::Slot {
            after_step: "merged-suites".into(),
            pool: "simulator".into(),
            step: "merged-suites".into(),
            answered_gate: None,
        });
        assert_eq!(wait_of(&conn, "m1"), Some(want.clone()));
        assert_eq!(item_wait(&conn, &waits), Some(want));
        assert_eq!(wait_of(&conn, "m2"), None);
    }

    #[test]
    fn an_answered_gate_waiting_for_a_slot_holds_every_run_in_the_tree() {
        let conn = setup_db();
        run(&conn, "t1", "ticket-to-pr", "waiting", None);
        run(&conn, "t1c", "iterate-pr", "waiting", Some("t1"));
        gate(&conn, "g1", "t1c", "human_approval", "waiting");
        answer(&conn, "g1");
        suspend_for_place(&conn, "t1c", &PoolKey::new(AGENT_POOL), "implement");
        inherit_wait(&conn, "t1", "t1c");
        let gated = queue_item(&conn, "1", "gated", Some("t1"), None);

        let want = Wait::Resource(ResourceWait::Slot {
            after_step: "human_approval".into(),
            pool: AGENT_POOL.into(),
            step: "implement".into(),
            answered_gate: Some("human_approval".into()),
        });
        for id in ["t1", "t1c"] {
            assert_eq!(wait_of(&conn, id), Some(want.clone()), "{id}");
        }
        assert_eq!(item_wait(&conn, &gated), Some(want));
    }

    #[test]
    fn a_completed_ticket_run_of_a_merging_item_waits_on_nothing() {
        let conn = setup_db();
        run(&conn, "t1", "ticket-to-pr", "completed", None);
        queue_item(&conn, "1", "merging", Some("t1"), None);
        assert_eq!(wait_of(&conn, "t1"), None);
    }

    #[test]
    fn a_usage_limited_run_waits_for_the_reset() {
        let conn = setup_db();
        run(&conn, "u1", "ticket-to-pr", "failed", None);
        conn.execute(
            "UPDATE workflow_runs SET resume_after = '2026-12-16T13:00:00Z' WHERE id = 'u1'",
            [],
        )
        .unwrap();
        assert_eq!(
            wait_of(&conn, "u1"),
            Some(Wait::Resource(ResourceWait::Usage {
                resets_at: "2026-12-16T13:00:00Z".into()
            }))
        );
    }

    #[test]
    fn an_open_person_gate_is_a_person_wait_and_a_plain_run_waits_on_nothing() {
        let conn = setup_db();
        run(&conn, "g", "ticket-to-pr", "waiting", None);
        gate(&conn, "stop", "g", "human_approval", "waiting");
        assert!(matches!(wait_of(&conn, "g"), Some(Wait::Person(_))));

        run(&conn, "plain", "ticket-to-pr", "running", None);
        assert_eq!(wait_of(&conn, "plain"), None);
    }

    /// A run waiting at a PR gate, which a resolver decides, waits for the PR's checks. A value
    /// stored in the old `BlockedOn` shape reads the same (#3982).
    #[test]
    fn a_run_at_a_pr_gate_waits_for_the_pr() {
        let conn = setup_db();
        for (id, stored) in [
            ("old", r#"{"type":"pr_checks","gate_name":"ci"}"#),
            (
                "new",
                r#"{"type":"automatic","run_id":"new","gate_name":"approve","kind":"pr_approval","prompt":null,"options":[],"approvals_needed":2,"since":"2026-12-16T10:00:00Z"}"#,
            ),
        ] {
            run(&conn, id, "iterate-pr", "waiting", None);
            conn.execute(
                "UPDATE workflow_runs SET blocked_on = ?2 WHERE id = ?1",
                [id, stored],
            )
            .unwrap();
            assert_eq!(
                wait_of(&conn, id),
                Some(Wait::Resource(ResourceWait::PrChecks)),
                "{id}"
            );
        }
    }

    #[test]
    fn the_queue_is_read_once_and_agrees_with_the_per_run_lookup() {
        use crate::waits::live_queue_item_of;
        let conn = setup_db();
        run(&conn, "t1", "ticket-to-pr", "running", None);
        run(&conn, "t1c", "iterate-pr", "running", Some("t1"));
        run(&conn, "t1cc", "review-pr", "running", Some("t1c"));
        queue_item(&conn, "1", "gated", Some("t1"), None);
        // A finished item's tree belongs to nothing.
        run(&conn, "old", "ticket-to-pr", "completed", None);
        run(&conn, "oldc", "iterate-pr", "completed", Some("old"));
        queue_item(&conn, "2", "merged", Some("old"), None);
        // A nested item run: the nearest item run above a run wins.
        run(&conn, "n1", "ticket-to-pr", "running", None);
        run(&conn, "n1c", "ticket-to-pr", "running", Some("n1"));
        run(&conn, "n1cc", "review-pr", "running", Some("n1c"));
        queue_item(&conn, "3", "running", Some("n1"), None);
        let inner = queue_item(&conn, "4", "running", Some("n1c"), None);

        let holds = QueueHolds::read(&conn).unwrap();
        assert!(holds.items.iter().all(|i| !i.state.is_finished()));
        for id in ["t1", "t1c", "t1cc", "old", "oldc", "n1", "n1c", "n1cc"] {
            let want = live_queue_item_of(&conn, id).unwrap();
            assert_eq!(holds.owners.get(id).cloned(), want, "{id}");
        }
        assert_eq!(holds.owners["n1cc"].0, inner);
    }

    /// The owner of each run as the trees were read before (#4498): one query per root of each
    /// live item, the nearest root winning, then the first item in queue order.
    fn owners_one_root_at_a_time(conn: &Connection) -> HashMap<String, (String, String)> {
        let items = crate::queue::list_live_items(conn).unwrap();
        let mut tree = conn
            .prepare(
                "WITH RECURSIVE down(run_id, depth) AS (
                   SELECT :root, 0
                   UNION ALL
                   SELECT r.id, d.depth + 1
                   FROM workflow_runs r JOIN down d ON r.parent_workflow_run_id = d.run_id
                   WHERE d.depth < 64
                 )
                 SELECT run_id, depth FROM down",
            )
            .unwrap();
        let mut nearest: HashMap<String, (u32, String, String)> = HashMap::new();
        for item in &items {
            let roots = [
                &item.workflow_run_id,
                &item.prepare_run_id,
                &item.merge_run_id,
            ];
            for root in roots.into_iter().flatten() {
                let runs = tree
                    .query_map(named_params! { ":root": root }, |r| {
                        Ok((r.get::<_, String>(0)?, r.get::<_, u32>(1)?))
                    })
                    .unwrap();
                for run in runs {
                    let (run_id, depth) = run.unwrap();
                    if nearest.get(&run_id).is_none_or(|(d, ..)| depth < *d) {
                        nearest.insert(run_id, (depth, item.id.clone(), root.clone()));
                    }
                }
            }
        }
        nearest
            .into_iter()
            .map(|(run_id, (_, item_id, root))| (run_id, (item_id, root)))
            .collect()
    }

    #[test]
    fn the_trees_read_together_give_the_owners_read_one_root_at_a_time() {
        use crate::queue::set_prepare_run;
        let conn = setup_db();
        // Two items whose trees overlap: the second's run is in the first's tree.
        run(&conn, "a", "ticket-to-pr", "running", None);
        run(&conn, "a1", "iterate-pr", "running", Some("a"));
        run(&conn, "a11", "review-pr", "running", Some("a1"));
        run(&conn, "a111", "review-pr", "running", Some("a11"));
        let outer = queue_item(&conn, "1", "running", Some("a"), None);
        queue_item(&conn, "2", "running", Some("a1"), None);
        // Two items with the same run: the first in queue order wins the tie.
        run(&conn, "shared", "ticket-to-pr", "running", None);
        run(&conn, "shared-c", "iterate-pr", "running", Some("shared"));
        let first = queue_item(&conn, "3", "gated", Some("shared"), None);
        queue_item(&conn, "4", "gated", Some("shared"), None);
        // An item with a ticket run, a prepare run and a merge run, and runs under each.
        run(&conn, "t", "ticket-to-pr", "completed", None);
        run(&conn, "tc", "iterate-pr", "completed", Some("t"));
        run(&conn, "p", "prepare-merge", "running", None);
        run(&conn, "pc", "rebase", "running", Some("p"));
        run(&conn, "m", "verify-and-merge", "running", None);
        run(&conn, "mc", "suites", "running", Some("m"));
        let merging = queue_item(&conn, "5", "merging", Some("t"), Some("m"));
        set_prepare_run(&conn, &merging, Some("p")).unwrap();
        // An item whose merge run has no row yet, and a finished item.
        queue_item(&conn, "6", "merging", Some("no-row"), Some("no-merge-row"));
        run(&conn, "done", "ticket-to-pr", "completed", None);
        queue_item(&conn, "7", "merged", Some("done"), None);

        let want = owners_one_root_at_a_time(&conn);
        let holds = QueueHolds::read(&conn).unwrap();
        assert_eq!(holds.owners, want);
        assert_eq!(holds.owners["a"], (outer, "a".to_string()));
        assert_eq!(holds.owners["a111"].1, "a1");
        assert_eq!(holds.owners["shared-c"], (first, "shared".to_string()));
        assert_eq!(holds.owners["pc"], (merging.clone(), "p".to_string()));
        assert_eq!(holds.owners["mc"], (merging, "m".to_string()));
        assert!(holds.owners.contains_key("no-merge-row"));
        assert!(!holds.owners.contains_key("done"));

        // Every run waits on the same with the reads shared as on their own.
        let reads = QueueReads::now(&conn);
        for id in ["a", "a1", "a111", "shared-c", "t", "pc", "mc", "done"] {
            let run = get(&conn, id);
            assert_eq!(
                run_wait_for_with(&conn, &reads, &run),
                run_wait_for(&conn, &run),
                "{id}"
            );
        }
    }

    /// Every run of the database, enriched as a list gives them, oldest first.
    fn all_runs(conn: &Connection) -> Vec<ConductorWorkflowRun> {
        let mut stmt = conn
            .prepare("SELECT id FROM workflow_runs WHERE id >= '' ORDER BY id")
            .unwrap();
        let ids: Vec<String> = stmt
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        ids.iter().map(|id| get(conn, id)).collect()
    }

    /// The waits and step pools of a page of all the runs are those each run's own lookup gives
    /// (#4495).
    fn assert_page_agrees(conn: &Connection) {
        let runs = all_runs(conn);
        let ids: Vec<&str> = runs.iter().map(|r| r.id.as_str()).collect();
        let active = crate::workflow::get_active_steps_for_runs(conn, &ids).unwrap();
        let with_steps: Vec<&str> = active.keys().map(String::as_str).collect();
        let page = RunPage::read(conn, &runs, &with_steps).unwrap();
        for run in &runs {
            assert_eq!(page.wait(conn, run), run_wait_for(conn, run), "{}", run.id);
        }
        let own = crate::queue::step_pools::StepPools::now(conn).unwrap();
        for step in active.values().flatten() {
            let (run_id, name) = (&step.workflow_run_id, &step.step_name);
            assert_eq!(
                page.step_pools().pool_of(conn, run_id, name).unwrap(),
                own.pool_of(conn, run_id, name).unwrap(),
                "{run_id} {name}"
            );
        }
    }

    #[test]
    fn the_page_waits_agree_with_each_runs_own_lookup() {
        use crate::agent::AgentManager;
        use crate::test_helpers::{insert_test_agent_run, insert_test_wf_step, paused_by};

        // Merges: one held behind another, one waiting for another pool, one for its own.
        let conn = setup_db();
        let ahead = queue_item(&conn, "9", "merging", Some("old-9"), None);
        set_pr_number(&conn, &ahead, 77).unwrap();
        let pool = merge_pool("test-repo", "main");
        fill_pool(&conn, &pool, &Holder::queue_item(&ahead, "merge"));
        run(&conn, "m1", "verify-and-merge", "waiting", None);
        gate(&conn, "g1", "m1", "human_review", "waiting");
        answer(&conn, "g1");
        suspend_for_place(&conn, "m1", &pool, "merge");
        queue_item(&conn, "5", "merging", Some("old-5"), Some("m1"));
        run(&conn, "m2", "verify-and-merge", "waiting", None);
        run(&conn, "m3", "verify-and-merge", "running", None);
        let simulator = PoolKey::new("simulator");
        fill_pool(&conn, &simulator, &Holder::run("m3", "merged-suites"));
        insert_test_wf_step(
            &conn,
            "m3s",
            "m3",
            "merged-suites",
            "script",
            "running",
            1,
            "2026-12-16T10:05:00Z",
            None,
            None,
        );
        suspend_for_place(&conn, "m2", &simulator, "merged-suites");
        queue_item(&conn, "6", "merging", Some("old-6"), Some("m2"));
        queue_item(&conn, "7", "merging", Some("old-7"), Some("m3"));
        assert_page_agrees(&conn);

        // A gated item's tree after an answered gate, a nested item, and a finished item.
        let conn = setup_db();
        run(&conn, "t1", "ticket-to-pr", "waiting", None);
        run(&conn, "t1c", "iterate-pr", "waiting", Some("t1"));
        gate(&conn, "g1", "t1c", "human_approval", "waiting");
        answer(&conn, "g1");
        suspend_for_place(&conn, "t1c", &PoolKey::new(AGENT_POOL), "implement");
        inherit_wait(&conn, "t1", "t1c");
        queue_item(&conn, "1", "gated", Some("t1"), None);
        run(&conn, "n1", "ticket-to-pr", "running", None);
        run(&conn, "n1c", "ticket-to-pr", "running", Some("n1"));
        run(&conn, "n1cc", "review-pr", "waiting", Some("n1c"));
        gate(&conn, "g2", "n1cc", "human_review", "waiting");
        queue_item(&conn, "3", "running", Some("n1"), None);
        queue_item(&conn, "4", "running", Some("n1c"), None);
        run(&conn, "old", "ticket-to-pr", "completed", None);
        run(&conn, "oldc", "iterate-pr", "completed", Some("old"));
        queue_item(&conn, "2", "merged", Some("old"), None);
        assert_page_agrees(&conn);

        // Outside the queue: person gates, a question, a pause, a PR gate, a usage limit, and a
        // run started outside the queue that waits for a place after an answered gate.
        let conn = setup_db();
        run(&conn, "root", "ticket-to-pr", "running", None);
        run(&conn, "child", "iterate-pr", "waiting", Some("root"));
        gate(&conn, "stop", "child", "human_approval", "waiting");
        run(&conn, "asks", "ticket-to-pr", "running", None);
        insert_test_agent_run(&conn, "a1", "w1");
        insert_test_wf_step(
            &conn,
            "s1",
            "asks",
            "plan",
            "actor",
            "running",
            0,
            "2026-12-16T10:00:00Z",
            Some("a1"),
            None,
        );
        AgentManager::new(&conn)
            .request_feedback("a1", "Which base?", None)
            .unwrap();
        run(&conn, "paused", "ticket-to-pr", "waiting", None);
        gate(&conn, "pg", "paused", "human_review", "waiting");
        conn.execute(
            "UPDATE workflow_runs SET blocked_on = ?2 WHERE id = ?1",
            [
                "paused",
                &paused_by("paused", "me", "plan", "2026-12-16T10:00:00Z"),
            ],
        )
        .unwrap();
        run(&conn, "pr", "iterate-pr", "waiting", None);
        conn.execute(
            "UPDATE workflow_runs SET blocked_on = ?2 WHERE id = ?1",
            ["pr", r#"{"type":"pr_checks","gate_name":"ci"}"#],
        )
        .unwrap();
        run(&conn, "u1", "ticket-to-pr", "failed", None);
        conn.execute(
            "UPDATE workflow_runs SET resume_after = '2026-12-16T13:00:00Z' WHERE id = 'u1'",
            [],
        )
        .unwrap();
        run(&conn, "out", "ticket-to-pr", "waiting", None);
        gate(&conn, "og", "out", "human_approval", "waiting");
        answer(&conn, "og");
        suspend_for_place(&conn, "out", &PoolKey::new(AGENT_POOL), "implement");
        crate::workflow::set_run_place(
            &conn,
            "out",
            crate::queue::assignments::Runs::Outside,
            Some(&PoolKey::new(AGENT_POOL)),
        )
        .unwrap();
        run(&conn, "plain", "ticket-to-pr", "running", None);
        run(&conn, "fin", "ticket-to-pr", "completed", None);
        assert_page_agrees(&conn);
    }

    #[test]
    fn a_person_request_beats_a_slot_hold_and_a_finished_run_skips_the_queue() {
        let conn = setup_db();
        run(&conn, "t1", "ticket-to-pr", "waiting", None);
        gate(&conn, "g1", "t1", "human_approval", "waiting");
        answer(&conn, "g1");
        suspend_for_place(&conn, "t1", &PoolKey::new(AGENT_POOL), "implement");
        queue_item(&conn, "1", "gated", Some("t1"), None);
        run(&conn, "t1c", "iterate-pr", "waiting", Some("t1"));
        gate(&conn, "g2", "t1c", "human_approval", "waiting");
        assert!(matches!(wait_of(&conn, "t1c"), Some(Wait::Person(_))));

        let waits = RunWaits::new();
        run(&conn, "fin", "ticket-to-pr", "completed", None);
        assert_eq!(waits.wait(&conn, &get(&conn, "fin")), None);
        assert!(waits.holds.get().is_none(), "a finished run reads no queue");
    }
}
