//! `[step_pools]` in `.conductor/pipeline.toml` (#4094): the pool a repo's script steps take a
//! place in, by step name. `[resources]` is its old name (#4605), read through
//! [`super::setting_names`].
//!
//! ```toml
//! [step_pools]
//! verify = "simulator"
//! ```
//!
//! Every `script` step named `verify`, in any workflow the repo runs, then gets
//! `resource = "simulator"`, unless its workflow file gives it a `resource`. It is set on the
//! definition right before a run stores its snapshot, so the run, its resumes and its child runs
//! agree. A queue's run takes places for them, and so does a run started outside the queue
//! (#4416), unless it is assigned to `none` or was created before 0.45.1. The pool's size is `[queue.pools]` in the user's
//! config, one place by default.
//!
//! The pipeline base's CPU-heavy script steps ([`BASE_COMPUTE_STEPS`]) take a place in the
//! `compute` pool by default (#4189). Those defaults sit below the repo's `[step_pools]`, which sit
//! below a workflow file's own `resource`: [`effective_step_resources`].
//!
//! Its steps that wait for GitHub's CI ([`BASE_EXTERNAL_STEPS`]) take a place in the `external`
//! pool the same way (#4274). That pool has no limit: it shows who waits on what.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use runkon_flow::dsl::{AgentRef, ScriptNode, ValidationError, WorkflowDef, WorkflowNode};

use super::pin::{read_pipeline_toml, PIN_FILE};
use super::resolve::layered_pipeline_setting;
use crate::error::Result;
use crate::queue::runkon::item::{step_pool_problem, COMPUTE_POOL, EXTERNAL_POOL};

/// The pipeline base's CPU-heavy script steps: builds, lints and test suites. Each takes a place
/// in the `compute` pool unless the repo's `[step_pools]` or the workflow file names another
/// ([`effective_step_resources`]).
///
/// `verify` is merge-prepared's run of every stage, and verify.wf's summary of them, which runs
/// no check. verify.wf's stages run as `verify-build`, `verify-lint`, `verify-test` and
/// `verify-device` (#4115). `precheck-tests` is no longer called by the base workflows; it stays
/// for runs started before 0.39.0, which resume on their saved definition.
///
/// `quick-check` (iterate-pr, ci-at-approval) builds and runs the tests near a review fix (#4367).
///
/// `acceptance-checks` (prepare-merge) and `fixed-checks` (reverify-acceptance-fix) run the checks
/// of verify.toml that are left with the evidence their wait step gathered, and never wait for CI
/// (#4400): their waits, `wait-for-acceptance-checks` and `wait-for-fixed-checks`, are in
/// [`BASE_EXTERNAL_STEPS`]. `approval-checks` (ci-at-approval) and `merged-checks`
/// (merge-prepared) do the same since #4617, but aren't here: they are in
/// [`BASE_SPLIT_COMPUTE_STEPS`], which gives them `compute` only when they don't wait.
/// `merged-suites` and `fixed-suites` run what needs the device, only when it is left to run, and
/// never wait. `merged-build` and `merged-base-suites` (merge-prepared) build and run the suites of
/// the merged head, and never wait (#4617).
pub const BASE_COMPUTE_STEPS: &[&str] = &[
    "verify",
    "verify-build",
    "verify-lint",
    "verify-test",
    "verify-device",
    "analyze-lint",
    "reanalyze-lint",
    "precheck-tests",
    "quick-check",
    "acceptance-checks",
    "fixed-checks",
    "merged-build",
    "merged-base-suites",
    "merged-suites",
    "synced-suites",
    "fixed-suites",
    "resolved-suites",
];

/// The pipeline base's checks steps that take a place in the `compute` pool only when the step
/// sets `SPLIT = "run"` (#4617): `approval-checks` (ci-at-approval) and `merged-checks`
/// (merge-prepared). Their wait for CI's results is then a step of its own
/// (`wait-for-approval-results`, `wait-for-merged-results`, in [`BASE_EXTERNAL_STEPS`]), and the
/// checks step never waits. Without `SPLIT`, as in a pipeline base older than 0.49.0 and in a run
/// stored before the split, the same step may wait up to 30 minutes for CI's result, and a step
/// that waits must not hold a compute place (#4364): it gets no default place. They aren't in
/// [`effective_step_resources`]' table, so an entry for one there comes from the repo's
/// `[resources]`, and wins, on both shapes ([`apply_step_resources`]).
pub const BASE_SPLIT_COMPUTE_STEPS: &[&str] = &["approval-checks", "merged-checks"];

/// The pipeline base's script steps that only wait for CI checks on GitHub. Each takes a place in
/// the `external` pool unless the repo's `[step_pools]` or the workflow file names another
/// ([`effective_step_resources`]).
///
/// `recheck-after-checks` isn't one: it runs with `WAIT_FOR_CHECKS=false` and doesn't wait.
pub const BASE_EXTERNAL_STEPS: &[&str] = &[
    // ci-at-approval.wf
    "wait-for-approval-checks",
    "wait-for-approval-results",
    // merge-prepared.wf
    "wait-for-merged-checks",
    "wait-for-ci-merged-checks",
    "wait-for-merged-results",
    "wait-for-refused-checks",
    // prepare-merge.wf (wait-for-pr-checks and wait-for-start-conflict-checks: a repo's copy older
    // than template 1.18.0)
    "wait-for-pr-checks",
    "wait-for-pending-checks",
    "wait-for-device-checks",
    "wait-for-fix-checks",
    "wait-for-note-fix-checks",
    "wait-for-rereview-checks",
    "wait-for-start-conflict-checks",
    "wait-for-acceptance-checks",
    "wait-for-criterion-checks",
    // reverify-acceptance-fix.wf
    "wait-for-fixed-checks",
    "wait-for-fixed-criterion-checks",
    // reverify-resolved-base.wf
    "wait-for-resolved-criterion-checks",
    // release.wf
    "wait-for-release-checks",
];

/// Refuse an empty step name and a pool that a step can't name. `agent` may be named, for a
/// script that must not run beside an agent, and `external`, for one that waits on something
/// outside; the queue's other pools belong to its phases. The caller adds the file to the error.
pub(super) fn validate_resources(
    resources: &BTreeMap<String, String>,
) -> std::result::Result<(), String> {
    for (step, pool) in resources {
        if step.trim().is_empty() {
            return Err("`[step_pools]` has an empty step name".to_string());
        }
        if let Some(problem) = step_pool_problem(pool, true) {
            return Err(format!(
                "`[step_pools] {step}`: the pool \"{pool}\" {problem}"
            ));
        }
    }
    Ok(())
}

/// The `[step_pools]` that apply in `working_dir`: the worktree's `pipeline.toml` when the file
/// exists (it shadows the repo's as a whole), else the repo's. An invalid file is an error.
pub fn step_resources(working_dir: &Path, repo_path: &Path) -> Result<BTreeMap<String, String>> {
    let read = |root: &Path| Ok(read_pipeline_toml(root)?.map(|p| p.step_pools));
    Ok(layered_pipeline_setting(working_dir, repo_path, read)?.unwrap_or_default())
}

/// The pools a run's script steps take a place in, by step name: the base defaults
/// ([`BASE_COMPUTE_STEPS`] in `compute`, [`BASE_EXTERNAL_STEPS`] in `external`), with the repo's
/// `[step_pools]` ([`step_resources`]) over them. A workflow file's own `resource` still wins, in
/// [`apply_step_resources`], which also gives [`BASE_SPLIT_COMPUTE_STEPS`] their place. An
/// invalid `pipeline.toml` is an error.
pub fn effective_step_resources(
    working_dir: &Path,
    repo_path: &Path,
) -> Result<BTreeMap<String, String>> {
    let mut resources = base_step_resources();
    resources.extend(step_resources(working_dir, repo_path)?);
    Ok(resources)
}

/// [`BASE_COMPUTE_STEPS`], each in the `compute` pool, and [`BASE_EXTERNAL_STEPS`], each in the
/// `external` one.
fn base_step_resources() -> BTreeMap<String, String> {
    let compute = BASE_COMPUTE_STEPS.iter().map(|step| (step, COMPUTE_POOL));
    let external = BASE_EXTERNAL_STEPS.iter().map(|step| (step, EXTERNAL_POOL));
    compute
        .chain(external)
        .map(|(step, pool)| (step.to_string(), pool.to_string()))
        .collect()
}

/// Give each `script` step of `def` that `resources` names its pool. A `resource` the workflow
/// file wrote wins. A step of [`BASE_SPLIT_COMPUTE_STEPS`] that `resources` doesn't name gets
/// `compute` when it sets `SPLIT = "run"`, and no place otherwise.
pub fn apply_step_resources(def: &mut WorkflowDef, resources: &BTreeMap<String, String>) {
    apply_to(&mut def.body, resources);
    apply_to(&mut def.always, resources);
}

fn apply_to(nodes: &mut [WorkflowNode], resources: &BTreeMap<String, String>) {
    for node in nodes {
        // The blocks are those of `WorkflowNode::body`, which has no mutable version. Every
        // variant is named, so that a new kind of block can't be forgotten.
        let body = match node {
            WorkflowNode::Script(script) => {
                if script.resource.is_none() {
                    script.resource = resources
                        .get(&script.name)
                        .cloned()
                        .or_else(|| split_compute(script).then(|| COMPUTE_POOL.to_string()));
                }
                continue;
            }
            WorkflowNode::If(n) => &mut n.body,
            WorkflowNode::Unless(n) => &mut n.body,
            WorkflowNode::While(n) => &mut n.body,
            WorkflowNode::DoWhile(n) => &mut n.body,
            WorkflowNode::Do(n) => &mut n.body,
            WorkflowNode::Always(n) => &mut n.body,
            WorkflowNode::Call(_)
            | WorkflowNode::CallWorkflow(_)
            | WorkflowNode::Parallel(_)
            | WorkflowNode::Gate(_)
            | WorkflowNode::ForEach(_)
            | WorkflowNode::Stop(_) => continue,
        };
        apply_to(body, resources);
    }
}

/// A checks step of [`BASE_SPLIT_COMPUTE_STEPS`] that runs what its wait step left
/// (`SPLIT = "run"`), and so never waits for CI.
fn split_compute(script: &ScriptNode) -> bool {
    BASE_SPLIT_COMPUTE_STEPS.contains(&script.name.as_str())
        && script.env.get("SPLIT").map(String::as_str) == Some("run")
}

/// Take every step's own pool away, also one the workflow file wrote: the engine then takes
/// places for agent steps only. For a run started outside the queue that takes no place for its
/// script steps: one assigned to `none`, or one created before 0.45.1 ([`takes_script_places`]).
///
/// [`takes_script_places`]: crate::workflow::takes_script_places
pub(crate) fn clear_step_resources(def: &mut WorkflowDef) {
    clear(&mut def.body, Keep::Nothing);
    clear(&mut def.always, Keep::Nothing);
}

/// Take the pool away from every step but the script steps. For a run started outside the queue
/// whose script steps take places as a queued run's do (#4416): its agent steps take places only
/// in the pool it is assigned to, never in one a step names.
pub(crate) fn clear_agent_step_resources(def: &mut WorkflowDef) {
    clear(&mut def.body, Keep::Scripts);
    clear(&mut def.always, Keep::Scripts);
}

/// Which steps [`clear`] leaves their pool.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Keep {
    Nothing,
    Scripts,
}

fn clear(nodes: &mut [WorkflowNode], keep: Keep) {
    for node in nodes {
        // Every variant is named, as in [`apply_to`].
        match node {
            WorkflowNode::Script(n) => {
                if keep == Keep::Nothing {
                    n.resource = None;
                }
            }
            WorkflowNode::Call(n) => n.resource = None,
            WorkflowNode::CallWorkflow(n) => n.resource = None,
            WorkflowNode::Parallel(n) => n.resource = None,
            WorkflowNode::ForEach(n) => n.resource = None,
            WorkflowNode::If(n) => clear(&mut n.body, keep),
            WorkflowNode::Unless(n) => clear(&mut n.body, keep),
            WorkflowNode::While(n) => clear(&mut n.body, keep),
            WorkflowNode::DoWhile(n) => clear(&mut n.body, keep),
            WorkflowNode::Do(n) => clear(&mut n.body, keep),
            WorkflowNode::Always(n) => clear(&mut n.body, keep),
            WorkflowNode::Gate(_) | WorkflowNode::Stop(_) => {}
        }
    }
}

/// The names of a workflow's script steps and agent calls.
#[derive(Default)]
struct StepNames {
    scripts: BTreeSet<String>,
    agents: BTreeSet<String>,
}

impl StepNames {
    fn add(&mut self, def: &WorkflowDef) {
        self.walk(&def.body);
        self.walk(&def.always);
    }

    fn walk(&mut self, nodes: &[WorkflowNode]) {
        for node in nodes {
            match node {
                WorkflowNode::Script(script) => {
                    self.scripts.insert(script.name.clone());
                }
                WorkflowNode::Call(call) => self.agent(&call.agent),
                WorkflowNode::Parallel(parallel) => {
                    parallel.calls.iter().for_each(|agent| self.agent(agent));
                }
                _ => {}
            }
            if let Some(body) = node.body() {
                self.walk(body);
            }
        }
    }

    fn agent(&mut self, agent: &AgentRef) {
        self.agents.insert(agent.label().to_string());
        self.agents.insert(agent.step_key());
    }
}

/// An error for each name in `resources` that an agent `call` of `def` has: in another pool the
/// step would take no `agent` place. `call workflow <name>` is no agent call.
pub fn resource_call_errors(
    def: &WorkflowDef,
    resources: &BTreeMap<String, String>,
) -> Vec<ValidationError> {
    if resources.is_empty() {
        return Vec::new();
    }
    let mut names = StepNames::default();
    names.add(def);
    resources
        .keys()
        .filter(|name| names.agents.contains(*name))
        .map(|name| {
            ValidationError::new(format!(
                "`[step_pools] {name}` in {PIN_FILE} names the agent step `call {name}`"
            ))
            .with_hint(
                "only a `script` step can be given a pool: an agent step takes its place in the \
                 queue's `agent` pool",
            )
            .at_step(name.clone())
        })
        .collect()
}

/// A warning for each `[step_pools]` name that no `script` step of the repo's workflows has.
/// Workflows are listed from every layer (worktree, repo, pinned base), so validating one
/// doesn't flag a step of another. A name that an agent call has is left out: that is
/// [`resource_call_errors`]' to report. An invalid `pipeline.toml` is an error.
///
/// Also a warning when `[step_pools]` gives `verify` a pool and not `verify-device`, while the
/// `verify` workflow that applies runs the stages ([`staged_verify_warning`]).
pub fn resource_warnings(wt_path: &str, repo_path: &str) -> Result<Vec<String>> {
    let resources = step_resources(Path::new(wt_path), Path::new(repo_path))?;
    if resources.is_empty() {
        return Ok(Vec::new());
    }
    let (defs, _) = crate::workflow::list_defs(wt_path, repo_path)?;
    let mut names = StepNames::default();
    defs.iter().for_each(|def| names.add(def));
    let mut warnings: Vec<String> = resources
        .keys()
        .filter(|name| !names.scripts.contains(*name) && !names.agents.contains(*name))
        .map(|name| {
            format!(
                "`[step_pools] {name}` in {PIN_FILE} matches no `script` step of this repo's \
                 workflows"
            )
        })
        .collect();
    let verify = defs.iter().find(|def| def.name == "verify");
    warnings.extend(staged_verify_warning(&resources, verify));
    Ok(warnings)
}

/// `[step_pools] verify` without `verify-device` (#4115): the base verify.wf runs the checks in
/// stage steps since 0.39.0, and its `verify` step only adds their results up, so a pool given to
/// `verify` (a simulator) is held for that and not for the device checks. Only when `verify`, the
/// workflow that applies, has a `verify-device` step: a repo's own verify.wf keeps its own steps.
fn staged_verify_warning(
    resources: &BTreeMap<String, String>,
    verify: Option<&WorkflowDef>,
) -> Option<String> {
    let pool = resources.get("verify")?;
    if resources.contains_key("verify-device") {
        return None;
    }
    let mut names = StepNames::default();
    names.add(verify?);
    if !names.scripts.contains("verify-device") {
        return None;
    }
    Some(format!(
        "`[step_pools] verify = \"{pool}\"` in {PIN_FILE}: since 0.39.0 the base verify.wf runs the \
         checks in stage steps (verify-build, verify-lint, verify-test, verify-device), and its \
         `verify` step only adds their results up, so the pool is no longer held while the checks \
         run. Give it to `verify-device` (`verify-device = \"{pool}\"`) and name the checks that \
         need it in .conductor/verify.toml: `[commands] device`, or `stage = \"device\"` on a \
         `[[test_when]]` entry. merge-prepared's `verify` still runs every stage in one step"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_helpers::write_fixture;

    fn table(entries: &[(&str, &str)]) -> BTreeMap<String, String> {
        entries
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    fn source(body: &str) -> String {
        format!(
            "workflow w {{\n meta {{ trigger = \"manual\" targets = [\"worktree\"] }}\n{body}\n}}\n"
        )
    }

    fn def(body: &str) -> WorkflowDef {
        runkon_flow::dsl::parse_workflow_str(&source(body), "<test>").unwrap()
    }

    /// Each script step's name and pool, in order.
    fn pools(nodes: &[WorkflowNode]) -> Vec<(String, Option<String>)> {
        let mut out = Vec::new();
        for node in nodes {
            if let WorkflowNode::Script(s) = node {
                out.push((s.name.clone(), s.resource.clone()));
            }
            out.extend(pools(node.body().unwrap_or_default()));
        }
        out
    }

    #[test]
    fn every_script_step_of_the_name_gets_the_pool() {
        let verify = "script verify { run = \"v.sh\" }";
        let mut def = def(&format!(
            "{verify}\n script build {{ run = \"b.sh\" }}\n \
             if verify.failed {{ {verify} }}\n unless verify.failed {{ {verify} }}\n \
             while verify.failed {{ max_iterations = 2\n {verify} }}\n \
             do {{ max_iterations = 2\n {verify} }} while verify.failed\n \
             do {{ {verify} }}\n always {{ if verify.failed {{ {verify} }} }}"
        ));
        apply_step_resources(&mut def, &table(&[("verify", "simulator")]));
        let mut got = pools(&def.body);
        got.extend(pools(&def.always));
        assert_eq!(got.len(), 8, "{got:?}");
        for (name, pool) in got {
            let want = (name == "verify").then_some("simulator");
            assert_eq!(pool.as_deref(), want, "{name}");
        }
    }

    #[test]
    fn a_resource_in_the_file_wins_and_calls_are_left_alone() {
        let mut def = def(
            "script verify { run = \"v.sh\" resource = \"board\" }\n call verify\n \
             call workflow verify",
        );
        let before = serde_json::to_value(&def).unwrap();
        apply_step_resources(&mut def, &table(&[("verify", "simulator")]));
        assert_eq!(serde_json::to_value(&def).unwrap(), before);
    }

    #[test]
    fn the_worktrees_file_shadows_the_repos() {
        let (repo, wt) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        assert!(step_resources(wt.path(), repo.path()).unwrap().is_empty());
        write_fixture(repo.path(), PIN_FILE, "[resources]\nverify = \"board\"\n");
        let verify = |wt: &Path| step_resources(wt, repo.path()).unwrap()["verify"].clone();
        assert_eq!(verify(wt.path()), "board");
        write_fixture(wt.path(), PIN_FILE, "[resources]\nverify = \"simulator\"\n");
        assert_eq!(verify(wt.path()), "simulator");
    }

    #[test]
    fn the_base_steps_take_compute_unless_the_repo_or_the_file_says_otherwise() {
        let (repo, wt) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let effective = || effective_step_resources(wt.path(), repo.path()).unwrap();
        let defaults = effective();
        assert_eq!(
            defaults.len(),
            BASE_COMPUTE_STEPS.len() + BASE_EXTERNAL_STEPS.len()
        );
        for step in BASE_COMPUTE_STEPS {
            assert_eq!(defaults[*step], COMPUTE_POOL, "{step}");
        }
        for step in BASE_EXTERNAL_STEPS {
            assert_eq!(defaults[*step], EXTERNAL_POOL, "{step}");
        }

        // The repo's own table wins over a default and adds its own names.
        write_fixture(
            repo.path(),
            PIN_FILE,
            "[resources]\nverify = \"simulator\"\nbuild = \"board\"\n",
        );
        let table = effective();
        assert_eq!(table["verify"], "simulator");
        assert_eq!(table["build"], "board");
        assert_eq!(table["precheck-tests"], COMPUTE_POOL);

        // And a workflow file's own `resource` wins over both.
        let mut def = def("script verify { run = \"v.sh\" resource = \"x\" }\n \
             script precheck-tests { run = \"p.sh\" }\n script other { run = \"o.sh\" }");
        apply_step_resources(&mut def, &table);
        assert_eq!(
            pools(&def.body),
            [
                ("verify".to_string(), Some("x".to_string())),
                ("precheck-tests".to_string(), Some(COMPUTE_POOL.to_string())),
                ("other".to_string(), None),
            ]
        );
    }

    #[test]
    fn a_repo_moves_a_checks_wait_and_maps_its_own_step_to_external() {
        let (repo, wt) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        write_fixture(
            repo.path(),
            PIN_FILE,
            "[resources]\nwait-for-pr-checks = \"board\"\nmy-deploy-wait = \"external\"\n",
        );
        let table = effective_step_resources(wt.path(), repo.path()).unwrap();
        assert_eq!(table["wait-for-pr-checks"], "board");
        assert_eq!(table["my-deploy-wait"], EXTERNAL_POOL);
        assert_eq!(table["wait-for-merged-checks"], EXTERNAL_POOL);
        assert_eq!(table["wait-for-ci-merged-checks"], EXTERNAL_POOL);

        // And a workflow file's own `resource` wins over both.
        let mut def = def(
            "script wait-for-merged-checks { run = \"w.sh\" resource = \"x\" }\n \
             script my-deploy-wait { run = \"d.sh\" }",
        );
        apply_step_resources(&mut def, &table);
        assert_eq!(
            pools(&def.body),
            [
                ("wait-for-merged-checks".to_string(), Some("x".to_string())),
                (
                    "my-deploy-wait".to_string(),
                    Some(EXTERNAL_POOL.to_string())
                ),
            ]
        );
    }

    /// A new checks wait in the base has to be added to the list, and one that goes, removed.
    #[test]
    fn the_external_steps_are_the_checks_waits_of_the_base_workflows() {
        let dir = format!("{}/../.conductor/workflows", env!("CARGO_MANIFEST_DIR"));
        let mut names = StepNames::default();
        for file in std::fs::read_dir(dir).unwrap() {
            let path = file.unwrap().path();
            if path.extension().is_some_and(|ext| ext == "wf") {
                let src = std::fs::read_to_string(&path).unwrap();
                let name = path.display().to_string();
                names.add(&runkon_flow::dsl::parse_workflow_str(&src, &name).unwrap());
            }
        }
        // Still listed for a repo's copy of prepare-merge older than template 1.18.0.
        const LEGACY_WAITS: [&str; 2] = ["wait-for-pr-checks", "wait-for-start-conflict-checks"];
        let waits: BTreeSet<&str> = names
            .scripts
            .iter()
            .map(String::as_str)
            .filter(|name| {
                name.starts_with("wait-for-")
                    && (name.ends_with("-checks") || name.ends_with("-results"))
            })
            .chain(LEGACY_WAITS)
            .collect();
        let listed: BTreeSet<&str> = BASE_EXTERNAL_STEPS.iter().copied().collect();
        assert_eq!(listed, waits);
        assert_eq!(listed.len(), BASE_EXTERNAL_STEPS.len(), "each once");
    }

    #[test]
    fn bad_names_are_refused() {
        let check = |step: &str, pool: &str| validate_resources(&table(&[(step, pool)]));
        for ok in ["simulator", "agent", "external", "ios:simulator"] {
            check("verify", ok).unwrap();
        }
        for bad in [
            "",
            "a b",
            "sim*",
            "{{pool}}",
            "check",
            "merge",
            "merge:r/main",
            "agent:x",
            "external:x",
        ] {
            let e = check("verify", bad).unwrap_err();
            assert!(e.contains("[step_pools] verify"), "{bad}: {e}");
        }
        assert!(check(" ", "simulator").unwrap_err().contains("empty step"));
    }

    #[test]
    fn an_agent_call_of_the_name_is_an_error() {
        let resources = table(&[("verify", "simulator")]);
        for body in ["call verify", "parallel { call verify\n call other }"] {
            let errors = resource_call_errors(&def(body), &resources);
            assert_eq!(errors.len(), 1, "{body}");
            assert!(errors[0].message.contains("[step_pools] verify"), "{body}");
        }
        let fine = def("call workflow verify\n script verify { run = \"v.sh\" }");
        assert!(resource_call_errors(&fine, &resources).is_empty());
    }

    #[test]
    fn a_verify_pool_without_verify_device_warns_when_verify_runs_the_stages() {
        let staged = def("script verify-build { run = \"v.sh\" }\n \
             script verify-device { run = \"v.sh\" }\n script verify { run = \"v.sh\" }");
        let own = def("script verify { run = \"v.sh\" }");
        let w = staged_verify_warning(&table(&[("verify", "simulator")]), Some(&staged))
            .expect("a warning");
        assert!(w.contains("`[step_pools] verify = \"simulator\"`"), "{w}");
        assert!(w.contains("`verify-device = \"simulator\"`"), "{w}");
        assert!(w.contains("[commands] device"), "{w}");
        // Moved to verify-device, or both named: no warning.
        for t in [
            table(&[("verify-device", "simulator")]),
            table(&[("verify", "simulator"), ("verify-device", "simulator")]),
            table(&[("build", "simulator")]),
        ] {
            assert_eq!(staged_verify_warning(&t, Some(&staged)), None, "{t:?}");
        }
        // A repo's own verify.wf without the stages, or no verify workflow: no warning.
        let t = table(&[("verify", "simulator")]);
        assert_eq!(staged_verify_warning(&t, Some(&own)), None);
        assert_eq!(staged_verify_warning(&t, None), None);
    }

    #[test]
    fn the_real_verify_workflow_puts_a_verify_device_pool_on_that_step_only() {
        let src = std::fs::read_to_string(format!(
            "{}/../.conductor/workflows/verify.wf",
            env!("CARGO_MANIFEST_DIR")
        ))
        .unwrap();
        let mut def = runkon_flow::dsl::parse_workflow_str(&src, "verify.wf").unwrap();
        let mut resources = base_step_resources();
        resources.insert("verify-device".to_string(), "simulator".to_string());
        apply_step_resources(&mut def, &resources);
        let got = pools(&def.body);
        let pool_of = |name: &str| {
            got.iter()
                .find(|(n, _)| n == name)
                .unwrap_or_else(|| panic!("no step {name}: {got:?}"))
                .1
                .clone()
        };
        assert_eq!(pool_of("verify-device").as_deref(), Some("simulator"));
        for step in ["verify-build", "verify-lint", "verify-test", "verify"] {
            assert_eq!(pool_of(step).as_deref(), Some(COMPUTE_POOL), "{step}");
        }
        for step in [
            "verify-next",
            "fail-verify",
            "fmt-fix-post-lint",
            "fmt-fix-pre-reverify",
        ] {
            assert_eq!(pool_of(step), None, "{step}");
        }
        assert!(staged_verify_warning(&table(&[("verify", "simulator")]), Some(&def)).is_some());
    }

    #[test]
    fn only_merged_suites_of_prepare_merge_takes_the_device_pool() {
        let src = std::fs::read_to_string(format!(
            "{}/../.conductor/workflows/prepare-merge.wf",
            env!("CARGO_MANIFEST_DIR")
        ))
        .unwrap();
        let mut def = runkon_flow::dsl::parse_workflow_str(&src, "prepare-merge.wf").unwrap();
        let mut resources = base_step_resources();
        resources.insert("merged-suites".to_string(), "simulator".to_string());
        apply_step_resources(&mut def, &resources);
        let got = pools(&def.body);
        let device: Vec<&str> = got
            .iter()
            .filter(|(_, pool)| pool.as_deref() == Some("simulator"))
            .map(|(name, _)| name.as_str())
            .collect();
        assert_eq!(device, ["merged-suites"]);
        // The wait for CI and the checks are two steps (#4400): the wait in `external`, the checks
        // in `compute`.
        for (step, pool) in [
            ("wait-for-acceptance-checks", EXTERNAL_POOL),
            ("acceptance-checks", COMPUTE_POOL),
        ] {
            assert!(
                got.contains(&(step.to_string(), Some(pool.to_string()))),
                "{step}: {got:?}"
            );
        }
    }

    fn real_workflow(name: &str) -> WorkflowDef {
        let src = std::fs::read_to_string(format!(
            "{}/../.conductor/workflows/{name}.wf",
            env!("CARGO_MANIFEST_DIR")
        ))
        .unwrap();
        runkon_flow::dsl::parse_workflow_str(&src, &format!("{name}.wf")).unwrap()
    }

    /// The pool `resources` give the step `step` of `def`; "" for none.
    fn pool_in(def: &WorkflowDef, resources: &BTreeMap<String, String>, step: &str) -> String {
        let mut def = def.clone();
        apply_step_resources(&mut def, resources);
        pools(&def.body)
            .into_iter()
            .find(|(name, _)| name == step)
            .unwrap_or_else(|| panic!("no step {step} in {}", def.name))
            .1
            .unwrap_or_default()
    }

    /// The wait for CI of acceptance-checks and fixed-checks is a step of its own, in `external`,
    /// and the checks step is in `compute` (#4400); a repo's `[step_pools]` moves either.
    #[test]
    fn the_acceptance_checks_wait_in_external_and_run_in_compute() {
        let base = base_step_resources();
        let prepare = real_workflow("prepare-merge");
        let reverify = real_workflow("reverify-acceptance-fix");
        for (def, wait, checks) in [
            (&prepare, "wait-for-acceptance-checks", "acceptance-checks"),
            (&reverify, "wait-for-fixed-checks", "fixed-checks"),
        ] {
            let pool = |step| pool_in(def, &base, step);
            assert_eq!(pool(wait), EXTERNAL_POOL, "{wait}");
            assert_eq!(pool(checks), COMPUTE_POOL, "{checks}");
        }

        let (repo, wt) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        write_fixture(
            repo.path(),
            PIN_FILE,
            "[resources]\nacceptance-checks = \"x\"\nwait-for-fixed-checks = \"y\"\n",
        );
        let table = effective_step_resources(wt.path(), repo.path()).unwrap();
        let pool = |def: &WorkflowDef, step: &str| pool_in(def, &table, step);
        assert_eq!(pool(&prepare, "acceptance-checks"), "x");
        assert_eq!(pool(&prepare, "wait-for-acceptance-checks"), EXTERNAL_POOL);
        assert_eq!(pool(&reverify, "wait-for-fixed-checks"), "y");
        assert_eq!(pool(&reverify, "fixed-checks"), COMPUTE_POOL);
    }

    /// The same split in ci-at-approval and merge-prepared (#4617): each wait for CI's results in
    /// `external`, each checks step (`SPLIT = "run"`) in `compute`, and merge-prepared's build
    /// and suites of the merged head in `compute`.
    #[test]
    fn the_approval_and_merged_checks_wait_in_external_and_run_in_compute() {
        let base = base_step_resources();
        let approval = real_workflow("ci-at-approval");
        let merged = real_workflow("merge-prepared");
        for (def, wait, checks) in [
            (&approval, "wait-for-approval-results", "approval-checks"),
            (&merged, "wait-for-merged-results", "merged-checks"),
        ] {
            assert_eq!(pool_in(def, &base, wait), EXTERNAL_POOL, "{wait}");
            assert_eq!(pool_in(def, &base, checks), COMPUTE_POOL, "{checks}");
        }
        for step in ["merged-build", "merged-base-suites"] {
            assert_eq!(pool_in(&merged, &base, step), COMPUTE_POOL, "{step}");
        }
    }

    /// approval-checks of ci-at-approval.wf in the pipeline base of 0.48.0, which waits for CI's
    /// results in the same step: no `SPLIT`.
    const UNSPLIT_APPROVAL_CHECKS: &str = r#"script approval-checks {
      run     = ".conductor/scripts/acceptance-checks"
      env     = {
        PART        = "checks"
        HEAD_SHA    = "{{approval_head}}"
        MERGED_FROM = "{{approval_merged_from}}"
        PR_NUMBER   = "{{pr_number}}"
        BASE_BRANCH = "{{feature_base_branch}}"
        DRY_RUN     = "{{dry_run}}"
      }
      timeout = 9000
    }"#;

    /// merged-checks of merge-prepared.wf in the pipeline base of 0.48.0, the same.
    const UNSPLIT_MERGED_CHECKS: &str = r#"script merged-checks {
      run     = ".conductor/scripts/acceptance-checks"
      env     = { PART = "checks" MERGED_FROM = "{{synced_from}}" HEAD_SHA = "{{head_sha}}" PR_NUMBER = "{{pr_number}}" BASE_BRANCH = "{{base_branch}}" DRY_RUN = "{{dry_run}}" }
      timeout = 9000
    }"#;

    /// A step that waits holds no compute place (#4617): the unsplit approval-checks and
    /// merged-checks of an older base, and one under the same name with `SPLIT = "wait"`.
    #[test]
    fn an_unsplit_approval_or_merged_checks_takes_no_pool() {
        let base = base_step_resources();
        for (step, src) in [
            ("approval-checks", UNSPLIT_APPROVAL_CHECKS),
            ("merged-checks", UNSPLIT_MERGED_CHECKS),
        ] {
            assert_eq!(pool_in(&def(src), &base, step), "", "{step} unsplit");
            let waits = format!(
                "script {step} {{ run = \"a.sh\" env = {{ PART = \"checks\" SPLIT = \"wait\" }} }}"
            );
            assert_eq!(
                pool_in(&def(&waits), &base, step),
                "",
                "{step} with SPLIT = wait"
            );
            let runs = format!(
                "script {step} {{ run = \"a.sh\" env = {{ PART = \"checks\" SPLIT = \"run\" }} }}"
            );
            assert_eq!(
                pool_in(&def(&runs), &base, step),
                COMPUTE_POOL,
                "{step} with SPLIT = run"
            );
        }
        // Another step with SPLIT = "run" isn't one of them.
        let other = def("script my-checks { run = \"a.sh\" env = { SPLIT = \"run\" } }");
        assert_eq!(pool_in(&other, &base, "my-checks"), "");
    }

    /// A repo's `[resources]` moves each step of #4617 to its own pool, the unsplit checks steps
    /// too, and a workflow file's own `resource` wins over the SPLIT rule.
    #[test]
    fn a_repo_moves_the_approval_and_merged_steps_and_the_file_wins() {
        let (repo, wt) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        write_fixture(
            repo.path(),
            PIN_FILE,
            "[resources]\napproval-checks = \"a\"\nmerged-checks = \"b\"\n\
             merged-build = \"c\"\nmerged-base-suites = \"d\"\n\
             wait-for-approval-results = \"e\"\nwait-for-merged-results = \"f\"\n",
        );
        let table = effective_step_resources(wt.path(), repo.path()).unwrap();
        let approval = real_workflow("ci-at-approval");
        let merged = real_workflow("merge-prepared");
        for (def, step, pool) in [
            (&approval, "approval-checks", "a"),
            (&approval, "wait-for-approval-results", "e"),
            (&merged, "merged-checks", "b"),
            (&merged, "merged-build", "c"),
            (&merged, "merged-base-suites", "d"),
            (&merged, "wait-for-merged-results", "f"),
        ] {
            assert_eq!(pool_in(def, &table, step), pool, "{step}");
        }
        assert_eq!(
            pool_in(&def(UNSPLIT_APPROVAL_CHECKS), &table, "approval-checks"),
            "a"
        );
        assert_eq!(
            pool_in(&def(UNSPLIT_MERGED_CHECKS), &table, "merged-checks"),
            "b"
        );

        let own = def(
            "script approval-checks { run = \"a.sh\" resource = \"x\" env = { SPLIT = \"run\" } }",
        );
        assert_eq!(
            pool_in(&own, &base_step_resources(), "approval-checks"),
            "x"
        );
        assert_eq!(pool_in(&own, &table, "approval-checks"), "x");
    }

    /// The base's script steps that build or test and are in neither pool on purpose, with the
    /// reason: (workflow, step, reason). An entry must match a step, so the list can't go stale.
    const POOL_EXCEPTIONS: &[(&str, &str, &str)] = &[];

    /// The scripts that build and run checks, or wait for CI's results to skip them.
    const CHECK_SCRIPTS: &[&str] = &["acceptance-checks", "verify", "merged-suites"];

    fn script_steps<'a>(nodes: &'a [WorkflowNode], out: &mut Vec<&'a ScriptNode>) {
        for node in nodes {
            if let WorkflowNode::Script(s) = node {
                out.push(s);
            }
            script_steps(node.body().unwrap_or_default(), out);
        }
    }

    /// Every script step of the base workflows that runs acceptance-checks, verify or
    /// merged-suites holds a place in `compute` or `external` by default (#4617), unless
    /// [`POOL_EXCEPTIONS`] names it with the reason.
    #[test]
    fn every_base_step_that_builds_or_waits_for_ci_is_in_a_pool() {
        let root = format!("{}/..", env!("CARGO_MANIFEST_DIR"));
        let manifest: toml::Value =
            toml::from_str(&std::fs::read_to_string(format!("{root}/pipeline/base.toml")).unwrap())
                .unwrap();
        let excluded: BTreeSet<String> = manifest["exclude"]
            .as_array()
            .unwrap()
            .iter()
            .map(|path| path.as_str().unwrap().to_string())
            .collect();
        let base = base_step_resources();
        let mut found = Vec::new();
        let mut used = BTreeSet::new();
        for file in std::fs::read_dir(format!("{root}/.conductor/workflows")).unwrap() {
            let path = file.unwrap().path();
            let file_name = path.file_name().unwrap().to_str().unwrap().to_string();
            if !file_name.ends_with(".wf") || excluded.contains(&format!("workflows/{file_name}")) {
                continue;
            }
            let src = std::fs::read_to_string(&path).unwrap();
            let mut def = runkon_flow::dsl::parse_workflow_str(&src, &file_name).unwrap();
            apply_step_resources(&mut def, &base);
            let mut steps = Vec::new();
            script_steps(&def.body, &mut steps);
            script_steps(&def.always, &mut steps);
            for step in steps {
                let script = step.run.trim_end_matches(".sh");
                let script = script.rsplit('/').next().unwrap_or(script);
                if !CHECK_SCRIPTS.contains(&script) {
                    continue;
                }
                found.push(format!("{}: {}", def.name, step.name));
                let pooled = matches!(
                    step.resource.as_deref(),
                    Some(COMPUTE_POOL) | Some(EXTERNAL_POOL)
                );
                let excepted = POOL_EXCEPTIONS
                    .iter()
                    .find(|(wf, name, _)| *wf == def.name && *name == step.name);
                if let Some((_, _, reason)) = excepted {
                    assert!(
                        !reason.trim().is_empty(),
                        "{}: {}: no reason",
                        def.name,
                        step.name
                    );
                    used.insert((def.name.clone(), step.name.clone()));
                } else {
                    assert!(
                        pooled,
                        "{}: the step {} runs {script} and is in neither BASE_COMPUTE_STEPS nor \
                         BASE_EXTERNAL_STEPS (pool {:?}): add it, or to POOL_EXCEPTIONS with the \
                         reason",
                        def.name, step.name, step.resource
                    );
                }
            }
        }
        for (wf, name, _) in POOL_EXCEPTIONS {
            assert!(
                used.contains(&(wf.to_string(), name.to_string())),
                "POOL_EXCEPTIONS names {wf}: {name}, which runs none of {CHECK_SCRIPTS:?}"
            );
        }
        // The walk found the steps of #4617, so it reads the files it should.
        for want in [
            "ci-at-approval: approval-checks",
            "ci-at-approval: wait-for-approval-results",
            "merge-prepared: merged-checks",
            "merge-prepared: merged-build",
            "merge-prepared: merged-base-suites",
        ] {
            assert!(found.iter().any(|f| f == want), "{want}: {found:?}");
        }
    }

    /// The wait for the checks a criterion depends on (`needs_check`, #4521) is a script step of
    /// its own after the verify-acceptance agent, in `external`: it holds no agent slot. The agent
    /// call is not a pool step.
    #[test]
    fn the_criterion_checks_wait_is_a_script_in_external_after_the_agent() {
        let base = base_step_resources();
        for (name, wait) in [
            ("prepare-merge", "wait-for-criterion-checks"),
            ("reverify-acceptance-fix", "wait-for-fixed-criterion-checks"),
            (
                "reverify-resolved-base",
                "wait-for-resolved-criterion-checks",
            ),
        ] {
            let def = real_workflow(name);
            assert_eq!(pool_in(&def, &base, wait), EXTERNAL_POOL, "{name}: {wait}");
            let mut names = StepNames::default();
            names.add(&def);
            assert!(
                names.scripts.contains(wait),
                "{name}: {wait} is a script step"
            );
            assert!(
                names.agents.contains("verify-acceptance"),
                "{name}: verify-acceptance is an agent call"
            );
            assert!(
                !names.scripts.contains("verify-acceptance"),
                "{name}: verify-acceptance is no script step"
            );
            let mut applied = def.clone();
            apply_step_resources(&mut applied, &base);
            assert!(
                pools(&applied.body)
                    .iter()
                    .all(|(step, _)| step != "verify-acceptance"),
                "{name}: verify-acceptance takes no pool place"
            );
        }
    }

    #[test]
    fn a_name_no_script_step_has_is_a_warning() {
        let repo = tempfile::tempdir().unwrap();
        write_fixture(
            repo.path(),
            ".conductor/workflows/w.wf",
            source(
                "call workflow verify\n call workflow nested\n call implement\n \
                 script verify { run = \"v.sh\" }",
            ),
        );
        write_fixture(
            repo.path(),
            PIN_FILE,
            "[resources]\nverify = \"s\"\nnested = \"s\"\nimplement = \"s\"\nverfy = \"s\"\n",
        );
        let path = repo.path().to_str().unwrap();
        let warnings = resource_warnings(path, path).unwrap();
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        assert!(warnings[0].contains("[step_pools] nested"), "{warnings:?}");
        assert!(warnings[1].contains("[step_pools] verfy"), "{warnings:?}");
    }
}
