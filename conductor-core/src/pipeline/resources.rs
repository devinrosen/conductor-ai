//! `[resources]` in `.conductor/pipeline.toml` (#4094): the pool a repo's script steps take a
//! place in, by step name.
//!
//! ```toml
//! [resources]
//! verify = "simulator"
//! ```
//!
//! Every `script` step named `verify`, in any workflow the repo runs, then gets
//! `resource = "simulator"`, unless its workflow file gives it a `resource`. It is set on the
//! definition right before a run stores its snapshot, so the run, its resumes and its child runs
//! agree. Only a queue's run takes places. The pool's size is `[queue.pools]` in the user's
//! config, one place by default.
//!
//! The pipeline base's CPU-heavy script steps ([`BASE_COMPUTE_STEPS`]) take a place in the
//! `compute` pool by default (#4189). Those defaults sit below the repo's `[resources]`, which sit
//! below a workflow file's own `resource`: [`effective_step_resources`].

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use runkon_flow::dsl::{AgentRef, ValidationError, WorkflowDef, WorkflowNode};
use runkon_pool::PoolKey;

use super::pin::{read_pipeline_toml, PIN_FILE};
use super::resolve::layered_pipeline_setting;
use crate::error::Result;
use crate::queue::runkon::item::{is_reserved_pool, pool_name_problem, AGENT_POOL, COMPUTE_POOL};

/// The pipeline base's CPU-heavy script steps: builds, lints and test suites. Each takes a place
/// in the `compute` pool unless the repo's `[resources]` or the workflow file names another
/// ([`effective_step_resources`]).
///
/// `verify` is merge-prepared's run of every stage, and verify.wf's summary of them, which runs
/// no check. verify.wf's stages run as `verify-build`, `verify-lint`, `verify-test` and
/// `verify-device` (#4115). `precheck-tests` is no longer called by the base workflows; it stays
/// for runs started before 0.39.0, which resume on their saved definition.
pub const BASE_COMPUTE_STEPS: &[&str] = &[
    "verify",
    "verify-build",
    "verify-lint",
    "verify-test",
    "verify-device",
    "analyze-lint",
    "reanalyze-lint",
    "precheck-tests",
    "merged-suites",
    "synced-suites",
    "fixed-suites",
    "resolved-suites",
];

/// Refuse an empty step name and a pool that a step can't name. `agent` may be named, for a
/// script that must not run beside an agent; the queue's other pools belong to its phases. The
/// caller adds the file to the error.
pub(super) fn validate_resources(
    resources: &BTreeMap<String, String>,
) -> std::result::Result<(), String> {
    for (step, pool) in resources {
        if step.trim().is_empty() {
            return Err("`[resources]` has an empty step name".to_string());
        }
        let problem = if pool.contains("{{") {
            Some("has a `{{variable}}`: name one pool")
        } else if pool != AGENT_POOL && is_reserved_pool(&PoolKey::new(pool.as_str())) {
            Some("is the queue's own pool, which a step can't take a place in")
        } else {
            pool_name_problem(pool)
        };
        if let Some(problem) = problem {
            return Err(format!(
                "`[resources] {step}`: the pool \"{pool}\" {problem}"
            ));
        }
    }
    Ok(())
}

/// The `[resources]` that apply in `working_dir`: the worktree's `pipeline.toml` when the file
/// exists (it shadows the repo's as a whole), else the repo's. An invalid file is an error.
pub fn step_resources(working_dir: &Path, repo_path: &Path) -> Result<BTreeMap<String, String>> {
    let read = |root: &Path| Ok(read_pipeline_toml(root)?.map(|p| p.resources));
    Ok(layered_pipeline_setting(working_dir, repo_path, read)?.unwrap_or_default())
}

/// The pools a run's script steps take a place in, by step name: the base defaults
/// ([`BASE_COMPUTE_STEPS`] in `compute`), with the repo's `[resources]` ([`step_resources`]) over
/// them. A workflow file's own `resource` still wins, in [`apply_step_resources`]. An invalid
/// `pipeline.toml` is an error.
pub fn effective_step_resources(
    working_dir: &Path,
    repo_path: &Path,
) -> Result<BTreeMap<String, String>> {
    let mut resources = base_step_resources();
    resources.extend(step_resources(working_dir, repo_path)?);
    Ok(resources)
}

/// [`BASE_COMPUTE_STEPS`], each in the `compute` pool.
fn base_step_resources() -> BTreeMap<String, String> {
    BASE_COMPUTE_STEPS
        .iter()
        .map(|step| (step.to_string(), COMPUTE_POOL.to_string()))
        .collect()
}

/// Give each `script` step of `def` that `resources` names its pool. A `resource` the workflow
/// file wrote wins.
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
                    script.resource = resources.get(&script.name).cloned();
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

/// Take every step's own pool away, also one the workflow file wrote: the engine then takes
/// places for agent steps only. For a run started outside the queue (#4086).
pub(crate) fn clear_step_resources(def: &mut WorkflowDef) {
    clear(&mut def.body);
    clear(&mut def.always);
}

fn clear(nodes: &mut [WorkflowNode]) {
    for node in nodes {
        // Every variant is named, as in [`apply_to`].
        match node {
            WorkflowNode::Script(n) => n.resource = None,
            WorkflowNode::Call(n) => n.resource = None,
            WorkflowNode::CallWorkflow(n) => n.resource = None,
            WorkflowNode::Parallel(n) => n.resource = None,
            WorkflowNode::ForEach(n) => n.resource = None,
            WorkflowNode::If(n) => clear(&mut n.body),
            WorkflowNode::Unless(n) => clear(&mut n.body),
            WorkflowNode::While(n) => clear(&mut n.body),
            WorkflowNode::DoWhile(n) => clear(&mut n.body),
            WorkflowNode::Do(n) => clear(&mut n.body),
            WorkflowNode::Always(n) => clear(&mut n.body),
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
        .map(|name| ValidationError {
            message: format!(
                "`[resources] {name}` in {PIN_FILE} names the agent step `call {name}`"
            ),
            hint: Some(
                "only a `script` step can be given a pool: an agent step takes its place in the \
                 queue's `agent` pool"
                    .to_string(),
            ),
        })
        .collect()
}

/// A warning for each `[resources]` name that no `script` step of the repo's workflows has.
/// Workflows are listed from every layer (worktree, repo, pinned base), so validating one
/// doesn't flag a step of another. A name that an agent call has is left out: that is
/// [`resource_call_errors`]' to report. An invalid `pipeline.toml` is an error.
///
/// Also a warning when `[resources]` gives `verify` a pool and not `verify-device`, while the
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
                "`[resources] {name}` in {PIN_FILE} matches no `script` step of this repo's \
                 workflows"
            )
        })
        .collect();
    let verify = defs.iter().find(|def| def.name == "verify");
    warnings.extend(staged_verify_warning(&resources, verify));
    Ok(warnings)
}

/// `[resources] verify` without `verify-device` (#4115): the base verify.wf runs the checks in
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
        "`[resources] verify = \"{pool}\"` in {PIN_FILE}: since 0.39.0 the base verify.wf runs the \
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
        assert_eq!(defaults.len(), BASE_COMPUTE_STEPS.len());
        for step in BASE_COMPUTE_STEPS {
            assert_eq!(defaults[*step], COMPUTE_POOL, "{step}");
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
    fn bad_names_are_refused() {
        let check = |step: &str, pool: &str| validate_resources(&table(&[(step, pool)]));
        for ok in ["simulator", "agent", "ios:simulator"] {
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
        ] {
            let e = check("verify", bad).unwrap_err();
            assert!(e.contains("[resources] verify"), "{bad}: {e}");
        }
        assert!(check(" ", "simulator").unwrap_err().contains("empty step"));
    }

    #[test]
    fn an_agent_call_of_the_name_is_an_error() {
        let resources = table(&[("verify", "simulator")]);
        for body in ["call verify", "parallel { call verify\n call other }"] {
            let errors = resource_call_errors(&def(body), &resources);
            assert_eq!(errors.len(), 1, "{body}");
            assert!(errors[0].message.contains("[resources] verify"), "{body}");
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
        assert!(w.contains("`[resources] verify = \"simulator\"`"), "{w}");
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
        assert!(warnings[0].contains("[resources] nested"), "{warnings:?}");
        assert!(warnings[1].contains("[resources] verfy"), "{warnings:?}");
    }
}
