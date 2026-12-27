//! What holds a run when nobody has to act (#3929): a free queue slot, another merge, or the
//! usage limit.
//!
//! The run's own `waiting_on` names only the pool it waits for a place in. What that means, and
//! which merge goes first, the queue knows: it is read with the same rules the queue item uses
//! ([`super::pool_wait`]), so a run and its item agree.
//!
//! [`RunPage`] is the one implementation of a run's wait: the web API, the CLI and the MCP
//! server read a page of runs through it, and [`run_wait_for`] is a page of one run. They
//! assemble nothing themselves.

use std::collections::HashMap;

use chrono::Utc;
use runkon_ops::PoolView;
use rusqlite::Connection;

use super::pool_wait::{
    held_merge_ahead, is_own_merge_pool_of, item_slot_wait_with, last_answers, pool_wait_of,
    slot_wait_of, PoolWait, RunWaitFacts,
};
use super::step_pools::StepPools;
use super::store::Stores;
use super::{QueueItem, QueueState};
use crate::error::Result;
use crate::waits::{
    first_questions_in_trees, run_usage_limit, run_wait, tree_gate_request, PersonRequest,
    ResourceWait, Subject, Wait,
};
use crate::workflow::{ConductorWorkflowRun, GateKind, WaitingOn, WorkflowRunStatus};

/// What each run of a page waits for, and the pool of each of their active steps, read with a
/// fixed number of statements whatever the number of runs and of queue items (#4495).
///
/// [`RunPage::wait`] is the run's one wait. A finished run can only wait for its usage limit (a
/// failed run that resumes later). A live run waits, in this order: for its tree's pause; for a
/// person if one has to answer something about it; for a slot when it is in the tree of a
/// `gated` or `merging` item whose run waits for one, or of a run started outside the queue that
/// does, or for another merge when the item is a held `merging` one; for its PR; for its usage
/// limit. [`RunPage::step_pools`] has the pools that [`StepPools::now_if`] reads. Each kind of data is read once for the page: the live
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
    /// the single-run lookup does; pools that can't be read are an error, as for
    /// [`StepPools::now_if`].
    pub fn read(
        conn: &Connection,
        runs: &[ConductorWorkflowRun],
        with_steps: &[&str],
    ) -> Result<Self> {
        let now = Utc::now();
        Self::read_from(conn, runs, with_steps, |need_pools| {
            read_queue(conn, now, need_pools)
        })
    }

    /// [`Self::read`] with the live items and the pools from `queue`, which is asked at most once,
    /// with whether the pools must be readable.
    fn read_from(
        conn: &Connection,
        runs: &[ConductorWorkflowRun],
        with_steps: &[&str],
        queue: impl FnOnce(bool) -> Result<QueueRead>,
    ) -> Result<Self> {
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
            queue(any_steps)?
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

    /// `run`'s one wait. A run that wasn't on the page has its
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

/// The live items and the pools of a read; `None` for what couldn't be read.
type QueueRead = (Option<Vec<QueueItem>>, Option<Vec<PoolView>>);

/// The live items and the pools, through one store. With `need_pools`, pools that can't be read
/// are an error; otherwise a failed read is logged and gives `None`.
fn read_queue(
    conn: &Connection,
    now: chrono::DateTime<Utc>,
    need_pools: bool,
) -> Result<QueueRead> {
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

    /// The item whose ticket run, `prepare-merge` run (with `prepare`) or merge run is `run_id`
    /// or its nearest ancestor, the first in queue order, with that run.
    fn item_of(
        &self,
        items: &[QueueItem],
        run_id: &str,
        prepare: bool,
    ) -> Option<(String, String)> {
        self.chain(run_id).iter().find_map(|ancestor| {
            items
                .iter()
                .find(|item| {
                    let prepare = prepare.then_some(&item.prepare_run_id).into_iter();
                    prepare
                        .chain([&item.workflow_run_id, &item.merge_run_id])
                        .flatten()
                        .any(|run| run == ancestor)
                })
                .map(|item| (item.id.clone(), ancestor.clone()))
        })
    }

    /// `crate::waits::person_request_for_run` of each of `live`, by run id: `None` for a run nobody is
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
                let asked = match self.item_of(items, &run.id, false) {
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
    /// the queue holds it. The answers the waits need are read in one query.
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

    /// The queue hold of `run`, with `answer` giving [`super::pool_wait`]'s last answer
    /// of a wait.
    fn hold(
        &self,
        run: &ConductorWorkflowRun,
        answer: &mut AnswerOf<'_>,
    ) -> std::result::Result<Option<ResourceWait>, String> {
        let items = self.items.unwrap_or_default();
        let Some((item_id, item_run)) = self.item_of(items, &run.id, true) else {
            return self.outside_hold(run, answer);
        };
        let Some(item) = items.iter().find(|i| i.id == item_id) else {
            return Ok(None);
        };
        match item.state {
            QueueState::Running | QueueState::Gated | QueueState::Preparing
                if item.own_run_id() == Some(item_run.as_str()) =>
            {
                Ok(item_slot_wait_with(&mut self.facts(answer), item)?
                    .as_ref()
                    .map(ResourceWait::from))
            }
            QueueState::Merging if item.merge_run_id.as_deref() == Some(item_run.as_str()) => {
                // The step the merge goes on with isn't needed here, so no answer is read for it.
                if let Some((_, ahead)) =
                    held_merge_ahead(&mut self.facts(answer), items, self.pools, item)?
                {
                    return Ok(Some(ResourceWait::merge_of(ahead.label(), ahead.pr_number)));
                }
                Ok(item_slot_wait_with(&mut self.facts(answer), item)?
                    .as_ref()
                    .map(ResourceWait::from))
            }
            _ => Ok(None),
        }
    }

    /// The slot that a run started outside the queue waits for (#4086).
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

    /// The facts of the page for the rules of [`super::pool_wait`], with `answer` giving the last
    /// answer of a wait.
    fn facts<'s, 'a>(&'s self, answer: &'s mut AnswerOf<'a>) -> PageFacts<'s, 'a> {
        PageFacts { data: self, answer }
    }
}

/// [`RunWaitFacts`] of a page: the rows are in hand, the answers come from `answer`.
struct PageFacts<'s, 'a> {
    data: &'s PageData<'s>,
    answer: &'s mut AnswerOf<'a>,
}

impl RunWaitFacts for PageFacts<'_, '_> {
    type Err = String;

    fn pool_wait(&mut self, run_id: &str) -> std::result::Result<Option<PoolWait>, String> {
        Ok(self.data.row(run_id).and_then(|row| pool_wait_of(&row.run)))
    }

    fn is_own_merge_pool(
        &mut self,
        run_id: &str,
        pool: &runkon_pool::PoolKey,
    ) -> std::result::Result<bool, String> {
        Ok(self
            .data
            .row(run_id)
            .is_some_and(|row| is_own_merge_pool_of(&row.place, pool)))
    }

    fn last_answer(
        &mut self,
        wait: &PoolWait,
    ) -> std::result::Result<Option<(String, String)>, String> {
        (self.answer)(wait)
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

/// `run`'s one wait: a [`RunPage`] of that run alone.
pub fn run_wait_for(conn: &Connection, run: &ConductorWorkflowRun) -> Option<Wait> {
    match RunPage::read(conn, std::slice::from_ref(run), &[]) {
        Ok(mut page) => page.waits.remove(&run.id).flatten(),
        Err(e) => {
            tracing::warn!(run_id = run.id.as_str(), "run wait lookup failed: {e}");
            None
        }
    }
}

/// [`run_wait_for`] with the live items and the pools of `reads`, shared with the other readers
/// of one request.
pub fn run_wait_for_with(
    conn: &Connection,
    reads: &super::reads::QueueReads<'_>,
    run: &ConductorWorkflowRun,
) -> Option<Wait> {
    let queue = |_need_pools: bool| {
        let items = reads
            .items()
            .inspect_err(|e| tracing::warn!("queue lookup for run waits failed: {e}"))
            .ok()
            .map(<[QueueItem]>::to_vec);
        let pools = reads
            .views()
            .inspect_err(|e| tracing::warn!("pool lookup for run waits failed: {e}"))
            .ok()
            .map(<[PoolView]>::to_vec);
        Ok((items, pools))
    };
    match RunPage::read_from(conn, std::slice::from_ref(run), &[], queue) {
        Ok(mut page) => page.waits.remove(&run.id).flatten(),
        Err(e) => {
            tracing::warn!(run_id = run.id.as_str(), "run wait lookup failed: {e}");
            None
        }
    }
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

    /// Which item a run belongs to, and through which of the item's runs, as literal pairs.
    #[test]
    fn a_run_belongs_to_the_nearest_item_run_above_it_first_in_queue_order() {
        let conn = setup_db();
        // Overlapping trees: `a1` (item A) has `b1` (item B) below it, and `deep` below that.
        run(&conn, "a1", "ticket-to-pr", "running", None);
        run(&conn, "b1", "ticket-to-pr", "running", Some("a1"));
        run(&conn, "deep", "review", "running", Some("b1"));
        run(&conn, "a-kid", "review", "running", Some("a1"));
        let a = queue_item(&conn, "1", "running", Some("a1"), None);
        let b = queue_item(&conn, "2", "running", Some("b1"), None);
        // Two items with the same run: the first in queue order wins.
        run(&conn, "c1", "ticket-to-pr", "running", None);
        run(&conn, "c-kid", "review", "running", Some("c1"));
        let c = queue_item(&conn, "3", "running", Some("c1"), None);
        queue_item(&conn, "4", "running", Some("c1"), None);
        // An item with a ticket run, a prepare run and a merge run, each with a child.
        for (id, parent) in [("e1", None), ("pe", None), ("me", None)] {
            run(&conn, id, "wf", "running", parent);
            run(&conn, &format!("{id}-kid"), "review", "running", Some(id));
        }
        let e = queue_item(&conn, "5", "merging", Some("e1"), Some("me"));
        crate::queue::edit_item(&conn, &e, |item| item.prepare_run_id = Some("pe".into()))
            .unwrap();
        // An item whose run has no row yet, and a finished item.
        let ghost = queue_item(&conn, "6", "running", Some("ghost"), None);
        run(&conn, "g1", "ticket-to-pr", "completed", None);
        run(&conn, "g-kid", "review", "completed", Some("g1"));
        queue_item(&conn, "7", "merged", Some("g1"), None);

        let items = crate::queue::store::list_live_items(&conn).unwrap();
        assert_eq!(items.len(), 6, "the finished item isn't live");
        let seeds: Vec<String> = [
            "a1", "b1", "deep", "a-kid", "c1", "c-kid", "e1", "e1-kid", "pe", "pe-kid", "me",
            "me-kid", "ghost", "g1", "g-kid",
        ]
        .map(String::from)
        .into();
        let ancestry = crate::workflow::RunAncestry::read(&conn, &seeds).unwrap();
        let data = PageData {
            items: Some(&items),
            pools: &[],
            ancestry: &ancestry,
        };
        let of = |run: &str, prepare: bool| data.item_of(&items, run, prepare);
        let pair = |item: &str, run: &str| Some((item.to_string(), run.to_string()));

        assert_eq!(of("deep", false), pair(&b, "b1"), "nearest item run wins");
        assert_eq!(of("b1", false), pair(&b, "b1"));
        assert_eq!(of("a-kid", false), pair(&a, "a1"));
        assert_eq!(of("a1", false), pair(&a, "a1"));
        assert_eq!(of("c-kid", false), pair(&c, "c1"), "first in queue order");
        assert_eq!(of("c1", false), pair(&c, "c1"));
        assert_eq!(of("e1-kid", false), pair(&e, "e1"));
        assert_eq!(of("me-kid", false), pair(&e, "me"));
        assert_eq!(of("me-kid", true), pair(&e, "me"));
        assert_eq!(of("pe-kid", true), pair(&e, "pe"), "prepare run counts");
        assert_eq!(of("pe", true), pair(&e, "pe"));
        assert_eq!(of("pe-kid", false), None, "without prepare, no item");
        assert_eq!(of("pe", false), None);
        assert_eq!(of("ghost", false), None, "a run with no row");
        assert_eq!(of("g-kid", false), None, "a finished item's runs");
        assert_eq!(of("g1", true), None);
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

        run(&conn, "fin", "ticket-to-pr", "completed", None);
        assert_eq!(wait_of(&conn, "fin"), None);
    }
}
