//! What a step's process knows of its run (#4153): [`RUN_ID_ENV`] and [`STEP_ENV`], in the
//! environment of every script step and agent step. An agent's tool calls inherit them, so a
//! script knows its run whether a step or an agent runs it. `conductor queue pool run` finds the
//! places its run tree has with them.
//!
//! The run is the one the step belongs to: the innermost for a step of a called workflow.
//!
//! A script step gets them in its node's own `env`, which the engine applies last. A script
//! provider's variables would lose to a workflow input such as `workflow_run_id`, which the engine
//! exports as `CONDUCTOR_WORKFLOW_RUN_ID` and which names another run.

use std::collections::HashMap;

use runkon_flow::dsl::{WorkflowDef, WorkflowNode};

/// The id of the workflow run that a process's step belongs to.
pub const RUN_ID_ENV: &str = "CONDUCTOR_WORKFLOW_RUN_ID";

/// The name of the step that a process belongs to.
pub const STEP_ENV: &str = "CONDUCTOR_STEP";

/// Both variables, for the step `step` of the run `run_id`.
pub(crate) fn step_env(run_id: &str, step: &str) -> [(String, String); 2] {
    [
        (RUN_ID_ENV.to_string(), run_id.to_string()),
        (STEP_ENV.to_string(), step.to_string()),
    ]
}

/// The environment of the agent step `step` of the run `run_id`: `env` with both variables, which
/// win.
pub(crate) fn agent_step_env(
    mut env: HashMap<String, String>,
    run_id: &str,
    step: &str,
) -> HashMap<String, String> {
    env.extend(step_env(run_id, step));
    env
}

/// Give every script step of `def` both variables, over an `env` entry of the same name. For the
/// definition in memory, right before the engine of the run `run_id` starts: the stored snapshot
/// doesn't have them, so a resumed run gets its own too.
pub(crate) fn export_step_env(def: &mut WorkflowDef, run_id: &str) {
    export_to(&mut def.body, run_id);
    export_to(&mut def.always, run_id);
}

fn export_to(nodes: &mut [WorkflowNode], run_id: &str) {
    for node in nodes {
        // Every variant is named, so that a new kind of block can't be forgotten.
        let body = match node {
            WorkflowNode::Script(script) => {
                script.env.extend(step_env(run_id, &script.name));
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
        export_to(body, run_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scripts_in_every_block_get_their_run_and_step() {
        let mut def = runkon_flow::dsl::parse_workflow_str(
            r#"workflow w {
  meta { trigger = "manual" targets = ["worktree"] }
  script first { run = "a.sh" env = { CONDUCTOR_STEP = "mine" KEPT = "yes" } }
  if first.found {
    script inner { run = "b.sh" }
  }
  always {
    script last { run = "c.sh" }
  }
}
"#,
            "<test>",
        )
        .unwrap();
        export_step_env(&mut def, "RUN");

        fn scripts(nodes: &[WorkflowNode], out: &mut Vec<(String, HashMap<String, String>)>) {
            for node in nodes {
                if let WorkflowNode::Script(script) = node {
                    out.push((script.name.clone(), script.env.clone()));
                }
                scripts(node.body().unwrap_or_default(), out);
            }
        }
        let mut found = Vec::new();
        scripts(&def.body, &mut found);
        scripts(&def.always, &mut found);
        let names: Vec<&str> = found.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(names, ["first", "inner", "last"]);
        for (name, env) in &found {
            assert_eq!(env[RUN_ID_ENV], "RUN", "{name}");
            assert_eq!(&env[STEP_ENV], name);
        }
        assert_eq!(found[0].1["KEPT"], "yes");
    }

    #[test]
    fn an_agent_step_keeps_its_other_variables() {
        let env = HashMap::from([
            ("OTHER".to_string(), "1".to_string()),
            (STEP_ENV.to_string(), "stale".to_string()),
        ]);
        let env = agent_step_env(env, "RUN", "implement");
        assert_eq!(env["OTHER"], "1");
        assert_eq!(env[RUN_ID_ENV], "RUN");
        assert_eq!(env[STEP_ENV], "implement");
    }
}
