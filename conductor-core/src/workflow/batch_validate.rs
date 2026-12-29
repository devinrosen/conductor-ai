use std::cell::RefCell;
use std::collections::{HashMap, HashSet};

use crate::agent_config::{self, AgentSpec};
use crate::prompt_config;
use crate::schema_config;
use crate::workflow::declared_reviewers::{self, HOOK_WORKFLOW};
use crate::workflow::placeholder_scan::placeholder_names;
use crate::workflow::reviewer_convention::reviewer_naming_issues;
use runkon_flow::dsl::{
    check_script_steps, detect_workflow_cycles, make_layered_script_lookup,
    validate_workflow_semantics, AgentRef, ResolvedScript, ScriptExtensions, ScriptLookupError,
    ScriptNode, ValidationContext, ValidationError, WorkflowDef, WorkflowLoadError, WorkflowNode,
};
use runkon_flow::lookup::FallbackRoots;

/// Suffix shared by the legacy `<<<CONDUCTOR_OUTPUT>>>` and
/// `<<<END_CONDUCTOR_OUTPUT>>>` markers, renamed to `FLOW_OUTPUT` in #2726.
/// Since runkon-flow 0.6.2-alpha a script that prints them fails its step.
const LEGACY_OUTPUT_MARKER: &str = "CONDUCTOR_OUTPUT>>>";

/// What a script lookup gives for a `run`: the file the step runs, or `Ok(None)` for a
/// shell command.
type ScriptLookupResult = std::result::Result<Option<ResolvedScript>, ScriptLookupError>;

/// A script step or an agent call, as `ordered_steps` yields them.
enum Step<'a> {
    Script(&'a ScriptNode),
    Call(String),
}

/// Every script step and agent call of a workflow in source order (`body`,
/// then `always`), each with the ids of the loops enclosing it.
fn ordered_steps(workflow: &WorkflowDef) -> Vec<(Step<'_>, Vec<usize>)> {
    fn walk<'a>(
        nodes: &'a [WorkflowNode],
        loops: &mut Vec<usize>,
        next_loop: &mut usize,
        out: &mut Vec<(Step<'a>, Vec<usize>)>,
    ) {
        for node in nodes {
            match node {
                WorkflowNode::Script(s) => out.push((Step::Script(s), loops.clone())),
                WorkflowNode::Call(c) => {
                    out.push((Step::Call(c.agent.label().to_string()), loops.clone()));
                }
                WorkflowNode::Parallel(p) => {
                    for a in &p.calls {
                        out.push((Step::Call(a.label().to_string()), loops.clone()));
                    }
                }
                _ => {}
            }
            if let Some(body) = node.body() {
                let is_loop = matches!(node, WorkflowNode::While(_) | WorkflowNode::DoWhile(_));
                if is_loop {
                    loops.push(*next_loop);
                    *next_loop += 1;
                }
                walk(body, loops, next_loop, out);
                if is_loop {
                    loops.pop();
                }
            }
        }
    }
    let mut out = Vec::new();
    let mut next_loop = 0;
    walk(&workflow.body, &mut Vec::new(), &mut next_loop, &mut out);
    walk(&workflow.always, &mut Vec::new(), &mut next_loop, &mut out);
    out
}

/// Every script step of a workflow, in source order.
pub(crate) fn script_nodes(workflow: &WorkflowDef) -> Vec<&ScriptNode> {
    ordered_steps(workflow)
        .into_iter()
        .filter_map(|(step, _)| match step {
            Step::Script(node) => Some(node),
            Step::Call(_) => None,
        })
        .collect()
}

/// Report script steps whose script file still prints the legacy
/// `<<<CONDUCTOR_OUTPUT>>>` block (#3042). A shell command has no file to
/// read, and scripts that can't be found or read are skipped: `check_script_steps`
/// already reports missing ones.
fn check_legacy_output_markers<F>(workflow: &WorkflowDef, lookup: &F) -> Vec<ValidationError>
where
    F: Fn(&str) -> ScriptLookupResult,
{
    ordered_steps(workflow)
        .into_iter()
        .filter_map(|(step, _)| match step {
            Step::Script(node) => Some(node),
            Step::Call(_) => None,
        })
        .filter_map(|node| {
            let (path, contents) = read_script_text(&node.run, lookup)?;
            contents.contains(LEGACY_OUTPUT_MARKER).then(|| {
                ValidationError::new(format!(
                    "Script step '{}': {} prints the legacy <<<CONDUCTOR_OUTPUT>>> block, \
                         which is no longer parsed; the step will fail at runtime",
                    node.name,
                    path.display()
                ))
                .with_hint(
                    "rename <<<CONDUCTOR_OUTPUT>>> to <<<FLOW_OUTPUT>>> and \
                         <<<END_CONDUCTOR_OUTPUT>>> to <<<END_FLOW_OUTPUT>>>",
                )
                .at_step(node.name.clone())
            })
        })
        .collect()
}

const CONDUCTOR_TARGETS: &[&str] = &["worktree", "ticket", "repo", "pr", "workflow_run"];

/// Variables the engine itself sets for every run. Mirrors runkon-flow's
/// `prompt_builder::build_variable_map`; update when that list changes.
const ENGINE_BUILTIN_VARIABLES: &[&str] = &[
    "workflow_run_id",
    "prior_context",
    "prior_contexts",
    "prior_output",
    "prior_output_file",
    "gate_feedback",
    "dry_run",
];

/// Run the engine's own registry checks (gate types, action executors, item
/// providers) on one workflow, against the engine `workflow validate` builds.
///
/// `foreach '...'` errors are dropped: `validate_workflow_semantics` reports
/// unknown item providers against an identical registry, so keeping them would
/// list each one twice.
fn registry_errors(
    engine: &std::result::Result<runkon_flow::FlowEngine, String>,
    workflow: &WorkflowDef,
) -> Vec<ValidationError> {
    match engine {
        Err(e) => vec![ValidationError::new(format!(
            "internal: could not build validation engine: {e}"
        ))],
        Ok(engine) => match engine.validate(workflow) {
            Ok(()) => Vec::new(),
            Err(errs) => errs
                .into_iter()
                .filter(|e| !e.message.starts_with("foreach '"))
                .collect(),
        },
    }
}

fn collect_step_names(nodes: &[WorkflowNode], out: &mut HashSet<String>) {
    for node in nodes {
        match node {
            WorkflowNode::Call(c) => {
                out.insert(c.agent.label().to_string());
            }
            WorkflowNode::CallWorkflow(c) => {
                out.insert(c.workflow.clone());
            }
            WorkflowNode::Script(s) => {
                out.insert(s.name.clone());
            }
            WorkflowNode::Gate(g) => {
                out.insert(g.name.clone());
            }
            WorkflowNode::ForEach(f) => {
                out.insert(f.name.clone());
            }
            WorkflowNode::Parallel(p) => {
                out.extend(p.calls.iter().map(|a| a.label().to_string()));
            }
            _ => {}
        }
        if let Some(body) = node.body() {
            collect_step_names(body, out);
        }
    }
}

/// Names a script's text can put into its `FLOW_OUTPUT` JSON: identifiers in
/// a `key:` or `"key":` position (jq object construction, literal JSON) and
/// jq `--arg`-style variable names (`{$name}` shorthand). Comment lines,
/// `${VAR:-}` forms and `scheme://` are skipped. Command words such as the
/// `repo` in `gh repo view` are not keys, so they don't count (#3377). The scan
/// is lenient on purpose and may return extra names, but a key the script
/// builds from a variable is not seen.
fn script_export_keys(text: &str) -> HashSet<String> {
    let is_ident = |c: char| c.is_ascii_alphanumeric() || c == '_';
    let mut keys = HashSet::new();
    for line in text.lines() {
        if line.trim_start().starts_with('#') {
            continue;
        }
        let bytes = line.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            if !(bytes[i].is_ascii_alphabetic() || bytes[i] == b'_') {
                i += 1;
                continue;
            }
            let start = i;
            while i < bytes.len() && is_ident(bytes[i] as char) {
                i += 1;
            }
            let ident = &line[start..i];
            // Skip `${NAME:-x}`, and a word glued to a preceding identifier.
            let before = &line[..start];
            let before = before.strip_suffix('"').unwrap_or(before);
            if before.ends_with("${") {
                continue;
            }
            let mut j = i;
            if bytes.get(j) == Some(&b'"') {
                j += 1;
            }
            while bytes.get(j) == Some(&b' ') || bytes.get(j) == Some(&b'\t') {
                j += 1;
            }
            if bytes.get(j) == Some(&b':') && !line[j + 1..].starts_with("//") {
                keys.insert(ident.to_string());
            }
        }
        let words: Vec<&str> = line.split_whitespace().collect();
        for pair in words.windows(2) {
            if matches!(pair[0], "--arg" | "--argjson" | "--rawfile" | "--slurpfile") {
                let name: String = pair[1].chars().take_while(|c| is_ident(*c)).collect();
                if !name.is_empty() {
                    keys.insert(name);
                }
            }
        }
    }
    keys
}

/// What the scripts a workflow runs export through `FLOW_OUTPUT`.
struct ScriptExports {
    /// Every script's keys: for texts that can't be tied to a step.
    all: HashSet<String>,
    /// Keys an agent's brief can see, by agent label: scripts before one of
    /// its call sites, or in a loop shared with one. Union over call sites.
    by_agent: HashMap<String, HashSet<String>>,
}

/// Read a script step's file. `None` for a `run` with a `{{name}}` placeholder
/// (can't be resolved statically), for a shell command, which has no file to read,
/// and for a script that can't be found or read: `check_script_steps` already
/// reports missing ones.
fn read_script_text<F>(run: &str, lookup: &F) -> Option<(std::path::PathBuf, String)>
where
    F: Fn(&str) -> ScriptLookupResult,
{
    if !placeholder_names(run).is_empty() {
        return None;
    }
    let path = lookup(run).ok()??.candidate;
    let text = std::fs::read_to_string(&path).ok()?;
    Some((path, text))
}

/// Read the keys each script the workflow runs exports, and which of them an
/// agent's brief can see. A script's export only reaches steps after it (or in
/// the same loop, on the next iteration).
fn script_exports<F>(workflow: &WorkflowDef, lookup: &F) -> ScriptExports
where
    F: Fn(&str) -> ScriptLookupResult,
{
    let steps = ordered_steps(workflow);
    let mut all = HashSet::new();
    let mut by_agent: HashMap<String, HashSet<String>> = HashMap::new();
    let script_keys: Vec<Option<HashSet<String>>> = steps
        .iter()
        .map(|(step, _)| match step {
            Step::Script(s) => Some(
                read_script_text(&s.run, lookup)
                    .map(|(_, text)| script_export_keys(&text))
                    .unwrap_or_default(),
            ),
            Step::Call(_) => None,
        })
        .collect();
    for keys in script_keys.iter().flatten() {
        all.extend(keys.iter().cloned());
    }
    for (idx, (step, call_loops)) in steps.iter().enumerate() {
        if let Step::Call(label) = step {
            let visible = by_agent.entry(label.clone()).or_default();
            for (sidx, (_, s_loops)) in steps.iter().enumerate() {
                if let Some(keys) = &script_keys[sidx] {
                    let shares_loop = s_loops.iter().any(|l| call_loops.contains(l));
                    if sidx < idx || shares_loop {
                        visible.extend(keys.iter().cloned());
                    }
                }
            }
        }
    }
    ScriptExports { all, by_agent }
}

/// Where a validated text comes from; decides how the engine treats an
/// unresolved `{{…}}` in it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum TextKind {
    /// A `.wf` source or template body: unresolved references stay as written.
    Source,
    /// An agent brief or prompt snippet: unresolved references are removed.
    Prompt,
}

/// Warn about `{{key}}` references that are neither a declared input, an
/// engine or conductor variable, an `item.*` / `<step>.<field>` reference nor
/// a key a script that can run before it exports: the engine leaves such a reference
/// unsubstituted in a `.wf` source and removes it from an agent brief or
/// snippet. `texts` are `(file label, text, kind)` triples. Each (key, file) is
/// reported once. Only `{{name}}` spans count: the engine keeps any other `{{`
/// text literally, so it isn't reported.
fn unknown_variable_warnings(
    workflow: &WorkflowDef,
    texts: &[(String, String, TextKind)],
    exports: &ScriptExports,
) -> Vec<BatchValidationWarning> {
    let mut step_names = HashSet::new();
    collect_step_names(&workflow.body, &mut step_names);
    collect_step_names(&workflow.always, &mut step_names);

    let is_known = |key: &str, file: &str| -> bool {
        let exported = match file
            .strip_prefix("agent ")
            .and_then(|label| exports.by_agent.get(label))
        {
            Some(keys) => keys.contains(key),
            None => exports.all.contains(key),
        };
        if workflow.inputs.iter().any(|i| i.name == key)
            || ENGINE_BUILTIN_VARIABLES.contains(&key)
            || super::coordinator::CONDUCTOR_INJECTED_VARIABLES.contains(&key)
            || exported
        {
            return true;
        }
        key.split_once('.')
            .is_some_and(|(head, _)| head == "item" || step_names.contains(head))
    };

    let mut warnings = Vec::new();
    for (file, text, kind) in texts {
        let mut seen: HashSet<&str> = HashSet::new();
        for key in placeholder_names(text) {
            if !is_known(key, file) && seen.insert(key) {
                let fate = match kind {
                    TextKind::Source => "it is left unsubstituted at run time",
                    TextKind::Prompt => "it is removed from the prompt at run time",
                };
                warnings.push(BatchValidationWarning {
                    message: format!(
                        "unknown variable '{{{{{key}}}}}' in {file} (not an input, built-in or \
                         script export); {fate}"
                    ),
                });
            }
        }
    }
    warnings
}

// ---------------------------------------------------------------------------
// Batch workflow validation (orchestration)
// ---------------------------------------------------------------------------

/// A non-blocking warning found during batch validation (e.g. unknown bot name).
#[derive(Debug, Clone)]
pub struct BatchValidationWarning {
    pub message: String,
}

impl std::fmt::Display for BatchValidationWarning {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

/// Result of validating a single workflow.
#[derive(Debug)]
pub struct WorkflowValidationEntry {
    /// Workflow name.
    pub name: String,
    /// Blocking errors found during validation.
    pub errors: Vec<ValidationError>,
    /// Non-blocking warnings (e.g. unknown bot names).
    pub warnings: Vec<BatchValidationWarning>,
    /// Non-blocking notes, such as an optional hook that no layer fills (#3544). Never
    /// fails validation.
    pub info: Vec<String>,
}

/// Result of validating a batch of workflows.
#[derive(Debug)]
pub struct BatchValidationResult {
    /// Per-workflow results (in order).
    pub entries: Vec<WorkflowValidationEntry>,
    /// Parse errors for files that could not be loaded at all.
    pub parse_errors: Vec<String>,
}

impl BatchValidationResult {
    /// Total number of workflows (including parse failures).
    pub fn total(&self) -> usize {
        self.entries.len() + self.parse_errors.len()
    }

    /// Number of workflows that failed validation.
    pub fn failed_count(&self) -> usize {
        let entry_failures = self.entries.iter().filter(|e| !e.errors.is_empty()).count();
        entry_failures + self.parse_errors.len()
    }
}

/// Validation context over a validation-only registry.
///
/// `agent_exists` answers whether an optional `call <agent>` target exists (see
/// [`validation_agent_exists`]); `None` skips the check and reports nothing.
#[allow(clippy::type_complexity)]
fn validation_context<'a>(
    registry: &'a runkon_flow::traits::item_provider::ItemProviderRegistry,
    agent_exists: Option<&'a dyn Fn(&str) -> std::result::Result<bool, String>>,
) -> ValidationContext<'a> {
    ValidationContext {
        registry,
        valid_targets: CONDUCTOR_TARGETS,
        agent_exists,
    }
}

/// Whether an agent named `name` exists in the worktree, the repo, the fallback roots or the
/// plugin dirs, the lookup a run's optional `call` does. A clean miss is `Ok(false)`; an
/// invalid name or a hit escaping its root is `Err`.
fn validation_agent_exists(
    wt_path: &str,
    repo_path: &str,
    fallback: &FallbackRoots,
    plugin_dirs: &[String],
    name: &str,
) -> std::result::Result<bool, String> {
    super::runkon_bridge::find_agent_exists(wt_path, repo_path, name, None, fallback, plugin_dirs)
}

/// The engine a run validates against, with its build error as a string. With `layers`
/// (the worktree and the fallback roots) it also resolves `call workflow` children through
/// the same layers as the run.
fn validation_engine(
    layers: Option<(&str, &FallbackRoots)>,
) -> std::result::Result<runkon_flow::FlowEngine, String> {
    super::coordinator::build_validation_engine_with(layers).map_err(|e| e.to_string())
}

/// Script lookup over the worktree, the repo and the fallback roots (each with its
/// `.conductor/scripts`). It searches the run's layers with the run's rules, so it
/// doesn't search the skills dir and leaves a shell command alone. `extensions` are the repo's
/// script endings ([`validation_script_extensions`]).
fn validation_script_lookup(
    wt_path: &str,
    repo_path: &str,
    fallback: &FallbackRoots,
    extensions: &ScriptExtensions,
) -> impl Fn(&str) -> ScriptLookupResult {
    let (wt, repo) = crate::pipeline::lookup_paths(
        std::path::Path::new(wt_path),
        std::path::Path::new(repo_path),
    );
    make_layered_script_lookup(
        wt,
        repo,
        fallback,
        std::path::Path::new(".conductor"),
        extensions,
    )
}

/// The script endings a run in this worktree and repo uses. A `pipeline.toml` that can't be read
/// gives the default list: the caller's `RunPipeline::resolve` has refused it before this.
fn validation_script_extensions(wt_path: &str, repo_path: &str) -> ScriptExtensions {
    crate::pipeline::script_extensions(
        std::path::Path::new(wt_path),
        std::path::Path::new(repo_path),
    )
    .unwrap_or_else(|e| {
        eprintln!("warning: using the default script endings: {e}");
        ScriptExtensions::default()
    })
}

/// Validate a batch of workflows against agents, snippets, schemas, cycles,
/// semantic rules, script steps, and bot-name configuration.
///
/// This function encapsulates all the orchestration logic for the `workflow validate`
/// command: deduplication, global caching, per-workflow refinement, and result
/// collection.
///
/// The `loader` callback loads a workflow definition by name (used for cycle
/// detection and semantic sub-workflow validation). The `known_bots` set
/// contains bot names from `[github.apps]` config — any bot referenced in a
/// workflow but absent from this set produces a warning.
pub fn validate_workflows_batch<F, E>(
    workflows: &[WorkflowDef],
    parse_errors: &[String],
    wt_path: &str,
    repo_path: &str,
    known_bots: &HashSet<String>,
    loader: &F,
) -> BatchValidationResult
where
    F: Fn(&str) -> std::result::Result<WorkflowDef, E>,
    E: Into<WorkflowLoadError>,
{
    // The pinned pipeline base (if any), from the cache: callers that fetch do so first.
    let fallback = crate::pipeline::cached_fallback_roots(
        std::path::Path::new(wt_path),
        std::path::Path::new(repo_path),
    );
    let extensions = validation_script_extensions(wt_path, repo_path);
    let script_lookup = validation_script_lookup(wt_path, repo_path, &fallback, &extensions);

    let make_error = |message: String, hint: Option<String>| -> ValidationError {
        let error = ValidationError::new(message);
        match hint {
            Some(hint) => error.with_hint(hint),
            None => error,
        }
    };

    // Pre-collect unique refs across all workflows and batch-check
    // against global directories once, avoiding O(N) redundant
    // filesystem probes when multiple workflows share agents,
    // snippets, or schemas.
    //
    // We cache per-workflow refs to avoid traversing each workflow's
    // AST twice (once for global dedup, once for per-workflow checks).
    struct WorkflowRefs {
        agents: Vec<AgentRef>,
        snippets: Vec<String>,
        schemas: Vec<String>,
        bot_names: Vec<String>,
    }
    let per_wf_refs: Vec<WorkflowRefs> = workflows
        .iter()
        .map(|wf| WorkflowRefs {
            agents: wf.collect_all_agent_refs(),
            snippets: wf.collect_all_snippet_refs(),
            schemas: wf.collect_all_schema_refs(),
            bot_names: wf.collect_all_as_identities(),
        })
        .collect();

    let mut all_agent_refs_set: HashSet<AgentRef> = HashSet::new();
    let mut all_snippet_names_set: HashSet<String> = HashSet::new();
    let mut all_schema_names_set: HashSet<String> = HashSet::new();
    for refs in &per_wf_refs {
        all_agent_refs_set.extend(refs.agents.iter().cloned());
        all_snippet_names_set.extend(refs.snippets.iter().cloned());
        all_schema_names_set.extend(refs.schemas.iter().cloned());
    }
    let all_agent_refs: Vec<AgentRef> = all_agent_refs_set.into_iter().collect();
    let all_snippet_names: Vec<String> = all_snippet_names_set.into_iter().collect();
    let all_schema_names: Vec<String> = all_schema_names_set.into_iter().collect();

    // Collect all plugin_dirs from call nodes for agent resolution.
    let all_plugin_dirs: Vec<String> = workflows
        .iter()
        .flat_map(|wf| wf.collect_all_plugin_dirs())
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();

    let global_agent_specs: Vec<AgentSpec> = all_agent_refs.iter().map(AgentSpec::from).collect();
    let globally_missing_agents: HashSet<String> = agent_config::find_missing_agents_layered(
        wt_path,
        repo_path,
        &global_agent_specs,
        None,
        &all_plugin_dirs,
        &fallback,
    )
    .into_iter()
    .collect();
    let globally_missing_snippets: HashSet<String> = prompt_config::find_missing_snippets_layered(
        wt_path,
        repo_path,
        &all_snippet_names,
        None,
        &fallback,
    )
    .into_iter()
    .collect();
    let global_schema_issues: Vec<schema_config::SchemaIssue> =
        schema_config::check_schemas_layered(
            wt_path,
            repo_path,
            &all_schema_names,
            None,
            &fallback,
        );
    let global_schema_issue_map: HashMap<String, &schema_config::SchemaIssue> =
        global_schema_issues
            .iter()
            .map(|i| {
                let name = match i {
                    schema_config::SchemaIssue::Missing(n) => n.clone(),
                    schema_config::SchemaIssue::Invalid { name, .. } => name.clone(),
                };
                (name, i)
            })
            .collect();

    // Cache sub-workflow loads so each workflow is parsed from disk at most once
    // across the entire batch (cycle detection + semantic validation both call
    // the loader for the same sub-workflow names).
    let loader_cache: RefCell<
        HashMap<String, std::sync::Arc<std::result::Result<WorkflowDef, WorkflowLoadError>>>,
    > = RefCell::new(HashMap::new());
    let cached_loader = |name: &str| -> std::result::Result<WorkflowDef, WorkflowLoadError> {
        if let Some(cached) = loader_cache.borrow().get(name) {
            return (**cached).clone();
        }
        let result = loader(name).map_err(Into::into);
        loader_cache
            .borrow_mut()
            .insert(name.to_string(), std::sync::Arc::new(result.clone()));
        result
    };

    // Build a validation-only registry and context once for the whole batch.
    // The engine is the one a run validates against, built once for the batch.
    let validation_registry = super::runkon_bridge::build_rk_validation_registry();
    let agent_exists =
        |name: &str| validation_agent_exists(wt_path, repo_path, &fallback, &all_plugin_dirs, name);
    let validation_ctx = validation_context(&validation_registry, Some(&agent_exists));
    let validation_engine = validation_engine(Some((wt_path, &fallback)));

    // A `pipeline.toml` that can't be read fails before this: the base is resolved from it.
    let resources = crate::pipeline::step_resources(
        std::path::Path::new(wt_path),
        std::path::Path::new(repo_path),
    )
    .unwrap_or_default();

    let hook_in_batch = workflows.iter().any(|wf| wf.name == HOOK_WORKFLOW);

    let mut entries = Vec::new();
    for (workflow, wf_refs) in workflows.iter().zip(per_wf_refs.iter()) {
        let wf_name = &workflow.name;
        let mut wf_errors: Vec<ValidationError> = Vec::new();

        // --- Agents: emit errors directly from pre-computed missing set ---
        for r in &wf_refs.agents {
            // A global miss may still resolve in the workflow's own
            // `.conductor/workflows/<name>/agents/`, as it does at run time.
            if globally_missing_agents.contains(r.label())
                && !agent_config::find_missing_agents_layered(
                    wt_path,
                    repo_path,
                    &[AgentSpec::from(r)],
                    Some(wf_name),
                    &all_plugin_dirs,
                    &fallback,
                )
                .is_empty()
            {
                wf_errors.push(
                    make_error(format!("missing agent: {}", r.label()), None).at_step(r.step_key()),
                );
            }
        }

        // --- Snippets: emit errors directly from pre-computed missing set ---
        for snippet in &wf_refs.snippets {
            if globally_missing_snippets.contains(snippet) {
                wf_errors.push(make_error(
                    format!("missing prompt snippet: {snippet}"),
                    None,
                ));
            }
        }

        // --- Schemas: emit errors directly from pre-computed issue map ---
        for schema in &wf_refs.schemas {
            let Some(issue) = global_schema_issue_map.get(schema) else {
                continue;
            };
            // As for agents, re-check a global miss with the workflow-local
            // schemas directory. An invalid global file is reported as is.
            let local_issues;
            let issues: &[schema_config::SchemaIssue] = match issue {
                schema_config::SchemaIssue::Missing(_) => {
                    local_issues = schema_config::check_schemas_layered(
                        wt_path,
                        repo_path,
                        std::slice::from_ref(schema),
                        Some(wf_name),
                        &fallback,
                    );
                    &local_issues
                }
                invalid => std::slice::from_ref(invalid),
            };
            for issue in issues {
                match issue {
                    schema_config::SchemaIssue::Missing(s) => {
                        wf_errors.push(make_error(format!("missing schema: {s}"), None));
                    }
                    schema_config::SchemaIssue::Invalid { name: s, error } => {
                        wf_errors.push(make_error(
                            format!("invalid schema: {s}"),
                            Some(error.clone()),
                        ));
                    }
                }
            }
        }

        // --- Bot names (warnings) ---
        let unknown_bots: Vec<&String> = wf_refs
            .bot_names
            .iter()
            .filter(|b| !known_bots.contains(b.as_str()))
            .collect();

        // --- Cycle detection ---
        if let Err(cycle_msg) = detect_workflow_cycles(wf_name, &cached_loader) {
            wf_errors.push(make_error(format!("cycle detected: {cycle_msg}"), None));
        }

        // --- Semantic validation ---
        let report = validate_workflow_semantics(workflow, &cached_loader, &validation_ctx);
        for err in report.errors {
            wf_errors.push(err);
        }
        let info = report.info;
        let mut warnings: Vec<BatchValidationWarning> = report
            .warnings
            .into_iter()
            .map(|msg| BatchValidationWarning { message: msg })
            .collect();

        // --- Script step validation ---
        wf_errors.extend(check_script_steps(workflow, &script_lookup).errors);
        wf_errors.extend(check_legacy_output_markers(workflow, &script_lookup));

        // --- Engine registry checks (gate types, executors, item providers) ---
        wf_errors.extend(registry_errors(&validation_engine, workflow));

        // --- [step_pools] names of agent steps (#4094) ---
        wf_errors.extend(crate::pipeline::resource_call_errors(workflow, &resources));

        // --- Reviewer naming convention (review-pr, hook-reviewers, hook-before-review) ---
        let (naming_errors, naming_warnings) = reviewer_naming_issues(workflow);
        wf_errors.extend(naming_errors);
        warnings.extend(naming_warnings);

        // --- [[review.reviewers]] against the calls in hook-reviewers (#3899) ---
        if declared_reviewers::reports_on(wf_name, hook_in_batch) {
            let declared = crate::pipeline::read_declared_reviewers(
                std::path::Path::new(wt_path),
                std::path::Path::new(repo_path),
            )
            .map_err(|e| e.to_string());
            wf_errors.extend(declared_reviewers::declared_reviewer_errors(
                workflow,
                declared,
                &cached_loader,
                &extensions,
            ));
        }

        // --- Unknown {{variables}} (warnings) ---
        let mut texts: Vec<(String, String, TextKind)> = Vec::new();
        if let Ok(src) = std::fs::read_to_string(&workflow.source_path) {
            texts.push((workflow.source_path.clone(), src, TextKind::Source));
        }
        for r in &wf_refs.agents {
            if let Ok(agent) = agent_config::load_agent_layered(
                wt_path,
                repo_path,
                &AgentSpec::from(r),
                Some(wf_name),
                &all_plugin_dirs,
                &fallback,
            ) {
                texts.push((
                    format!("agent {}", r.label()),
                    agent.prompt,
                    TextKind::Prompt,
                ));
            }
        }
        for snippet in &wf_refs.snippets {
            if let Ok(text) = prompt_config::load_prompt_snippet_layered(
                wt_path,
                repo_path,
                &prompt_config::PromptSnippetRef::from_str_value(snippet),
                Some(wf_name),
                &fallback,
            ) {
                texts.push((format!("snippet {snippet}"), text, TextKind::Prompt));
            }
        }
        warnings.extend(unknown_variable_warnings(
            workflow,
            &texts,
            &script_exports(workflow, &script_lookup),
        ));

        warnings.extend(unknown_bots.iter().map(|b| BatchValidationWarning {
            message: format!("unknown bot name '{b}' (not in [github.apps])"),
        }));

        entries.push(WorkflowValidationEntry {
            name: wf_name.clone(),
            errors: wf_errors,
            warnings,
            info,
        });
    }

    BatchValidationResult {
        entries,
        parse_errors: parse_errors.to_vec(),
    }
}

/// Validate workflow templates (`(file name, raw .wft content)` pairs).
///
/// Checks what doesn't depend on a repo: the template parses, its body parses,
/// cycles, semantic rules, the engine registry checks and unknown variables.
/// Agent, snippet, schema and script files are not checked: a template's files
/// are created in the target repo when it is instantiated. `wt_path` and
/// `repo_path` are only used to find the scripts a template runs, to know which
/// variables they export: `wt_path` first, then `repo_path`. Entries are named `template:<name>`.
pub fn validate_template_sources(
    sources: &[(String, String)],
    wt_path: &str,
    repo_path: &str,
) -> BatchValidationResult {
    let mut parse_errors = Vec::new();
    let mut defs: Vec<(String, String, WorkflowDef)> = Vec::new();
    for (file, content) in sources {
        let template = match crate::workflow_template::parse_wft(content, file) {
            Ok(t) => t,
            Err(e) => {
                parse_errors.push(format!("template {file}: {e}"));
                continue;
            }
        };
        match runkon_flow::dsl::parse_workflow_str(&template.body, &format!("template:{file}")) {
            Ok(def) => defs.push((template.metadata.name, template.body, def)),
            Err(e) => parse_errors.push(format!("template {file}: {e}")),
        }
    }

    let loader = |name: &str| -> std::result::Result<WorkflowDef, WorkflowLoadError> {
        defs.iter()
            .find(|(_, _, d)| d.name == name)
            .map(|(_, _, d)| d.clone())
            .ok_or_else(|| WorkflowLoadError::NotFound(format!("workflow '{name}' not found")))
    };
    let registry = super::runkon_bridge::build_rk_validation_registry();
    let ctx = validation_context(&registry, None);
    let engine = validation_engine(None);
    let script_lookup = validation_script_lookup(
        wt_path,
        repo_path,
        &FallbackRoots::default(),
        &validation_script_extensions(wt_path, repo_path),
    );

    let entries = defs
        .iter()
        .map(|(name, body, def)| {
            let mut errors = Vec::new();
            if let Err(cycle) = detect_workflow_cycles(&def.name, &loader) {
                errors.push(ValidationError::new(format!("cycle detected: {cycle}")));
            }
            let report = validate_workflow_semantics(def, &loader, &ctx);
            // A template may call sub-workflows that live in the repo it is
            // instantiated into, so an unresolved one is not an error here.
            errors.extend(
                report
                    .errors
                    .into_iter()
                    .filter(|e| !e.message.starts_with("Sub-workflow '")),
            );
            let info = report.info;
            let mut warnings: Vec<BatchValidationWarning> = report
                .warnings
                .into_iter()
                .map(|message| BatchValidationWarning { message })
                .collect();
            errors.extend(registry_errors(&engine, def));
            let (naming_errors, naming_warnings) = reviewer_naming_issues(def);
            errors.extend(naming_errors);
            warnings.extend(naming_warnings);
            warnings.extend(unknown_variable_warnings(
                def,
                &[(format!("template {name}"), body.clone(), TextKind::Source)],
                &script_exports(def, &script_lookup),
            ));
            WorkflowValidationEntry {
                name: format!("template:{name}"),
                errors,
                warnings,
                info,
            }
        })
        .collect();

    BatchValidationResult {
        entries,
        parse_errors,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use runkon_flow::dsl::parse_workflow_str;

    /// Build a minimal WorkflowDef by parsing a .wf string.
    fn parse_wf(src: &str) -> WorkflowDef {
        parse_workflow_str(src, "<test>").expect("test workflow should parse")
    }

    /// A loader that always fails — useful when we don't care about sub-workflows.
    fn failing_loader(name: &str) -> std::result::Result<WorkflowDef, String> {
        Err(format!("workflow '{name}' not found"))
    }

    /// A `[step_pools]` name of an agent step fails that step's workflow (#4094).
    #[test]
    fn batch_resources_name_of_an_agent_call_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        crate::test_helpers::write_fixture(
            dir.path(),
            ".conductor/pipeline.toml",
            "[resources]\nverify = \"simulator\"\n",
        );
        let path = dir.path().to_str().unwrap();
        let errors = |step: &str| -> Vec<String> {
            let wf = parse_wf(&format!(
                "workflow w {{ meta {{ trigger = \"manual\" targets = [\"worktree\"] }} {step} }}"
            ));
            let batch =
                validate_workflows_batch(&[wf], &[], path, path, &HashSet::new(), &failing_loader);
            let errors = batch.entries[0].errors.iter().map(|e| e.message.clone());
            errors.filter(|m| m.contains("[step_pools]")).collect()
        };
        assert_eq!(errors("call verify").len(), 1);
        assert!(errors("script verify { run = \"v.sh\" }").is_empty());
        assert!(errors("call workflow verify").is_empty());
    }

    /// An unfilled optional hook is a note, not an error; a broken hook file still is one.
    #[test]
    fn batch_unfilled_optional_workflow_is_info_not_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_str().unwrap();
        let wf = parse_wf(
            r#"workflow hooked {
                meta { trigger = "manual" targets = ["worktree"] }
                call workflow hook-before-push { optional = true }
            }"#,
        );
        let known_bots = HashSet::new();

        let not_found = |name: &str| -> std::result::Result<WorkflowDef, WorkflowLoadError> {
            Err(WorkflowLoadError::NotFound(format!(
                "workflow '{name}' not found"
            )))
        };
        let result = validate_workflows_batch(
            std::slice::from_ref(&wf),
            &[],
            path,
            path,
            &known_bots,
            &not_found,
        );
        let entry = &result.entries[0];
        assert!(entry.errors.is_empty(), "{:?}", entry.errors);
        assert!(
            entry.info.iter().any(|n| n.contains("hook-before-push")),
            "{:?}",
            entry.info
        );
        assert_eq!(result.failed_count(), 0);

        let invalid = |_: &str| -> std::result::Result<WorkflowDef, WorkflowLoadError> {
            Err(WorkflowLoadError::Invalid("parse error".to_string()))
        };
        let result = validate_workflows_batch(&[wf], &[], path, path, &known_bots, &invalid);
        assert!(
            !result.entries[0].errors.is_empty(),
            "a broken hook must be an error"
        );
    }

    #[test]
    fn batch_missing_agent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_str().unwrap();

        let wf = parse_wf(
            r#"workflow agent-test {
                meta { trigger = "manual" targets = ["worktree"] }
                call nonexistent-agent {}
            }"#,
        );

        let known_bots = HashSet::new();
        let result = validate_workflows_batch(&[wf], &[], path, path, &known_bots, &failing_loader);

        assert_eq!(result.entries.len(), 1);
        let errs = &result.entries[0].errors;
        assert!(
            errs.iter().any(|e| e.message.contains("missing agent")),
            "expected missing agent error, got: {errs:?}"
        );
    }

    #[test]
    fn batch_missing_snippet() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_str().unwrap();

        let wf = parse_wf(
            r#"workflow snip-test {
                meta { trigger = "manual" targets = ["worktree"] }
                call some-agent { with = ["nonexistent-snippet"] }
            }"#,
        );

        let known_bots = HashSet::new();
        let result = validate_workflows_batch(&[wf], &[], path, path, &known_bots, &failing_loader);

        assert_eq!(result.entries.len(), 1);
        let errs = &result.entries[0].errors;
        assert!(
            errs.iter()
                .any(|e| e.message.contains("missing prompt snippet")),
            "expected missing snippet error, got: {errs:?}"
        );
    }

    #[test]
    fn batch_missing_schema() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_str().unwrap();

        let wf = parse_wf(
            r#"workflow schema-test {
                meta { trigger = "manual" targets = ["worktree"] }
                call some-agent { output = "nonexistent-schema" }
            }"#,
        );

        let known_bots = HashSet::new();
        let result = validate_workflows_batch(&[wf], &[], path, path, &known_bots, &failing_loader);

        assert_eq!(result.entries.len(), 1);
        let errs = &result.entries[0].errors;
        assert!(
            errs.iter().any(|e| e.message.contains("missing schema")),
            "expected missing schema error, got: {errs:?}"
        );
    }

    #[test]
    fn batch_invalid_schema() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_str().unwrap();

        let schema_dir = dir.path().join(".conductor").join("schemas");
        std::fs::create_dir_all(&schema_dir).unwrap();
        std::fs::write(
            schema_dir.join("bad-schema.yaml"),
            "not: valid: schema: {{{",
        )
        .unwrap();

        let wf = parse_wf(
            r#"workflow schema-test {
                meta { trigger = "manual" targets = ["worktree"] }
                call some-agent { output = "bad-schema" }
            }"#,
        );

        let known_bots = HashSet::new();
        let result = validate_workflows_batch(&[wf], &[], path, path, &known_bots, &failing_loader);

        assert_eq!(result.entries.len(), 1);
        let errs = &result.entries[0].errors;
        assert!(
            errs.iter().any(|e| e.message.contains("invalid schema")),
            "expected invalid schema error, got: {errs:?}"
        );
    }

    #[test]
    fn batch_unknown_bot_name_warning() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_str().unwrap();

        let wf = parse_wf(
            r#"workflow bot-test {
                meta { trigger = "manual" targets = ["worktree"] }
                call some-agent { as = "unknown-bot" }
            }"#,
        );

        let known_bots = HashSet::from(["real-bot".to_string()]);
        let result = validate_workflows_batch(&[wf], &[], path, path, &known_bots, &failing_loader);

        assert_eq!(result.entries.len(), 1);
        let warnings = &result.entries[0].warnings;
        assert!(
            warnings.iter().any(
                |w| w.message.contains("unknown bot name") && w.message.contains("unknown-bot")
            ),
            "expected unknown bot warning, got: {warnings:?}"
        );
    }

    #[test]
    fn batch_semantic_warnings_are_surfaced() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_str().unwrap();

        // A foreach over worktrees without a scope triggers the "base_branch will be inferred" warning
        let wf = parse_wf(
            r#"workflow semantic-warn-test {
                meta { trigger = "manual" targets = ["worktree"] }
                foreach fan-out {
                    over = "worktrees"
                    max_parallel = 4
                    workflow = "child-workflow"
                }
            }"#,
        );

        let known_bots = HashSet::new();
        let result = validate_workflows_batch(&[wf], &[], path, path, &known_bots, &failing_loader);

        assert_eq!(result.entries.len(), 1);
        let warnings = &result.entries[0].warnings;
        assert!(
            warnings
                .iter()
                .any(|w| w.message.contains("base_branch will be inferred")),
            "expected semantic warning about base_branch inference, got: {warnings:?}"
        );
    }

    #[test]
    fn batch_parse_errors_affect_total_and_failed_count() {
        let result = BatchValidationResult {
            entries: vec![WorkflowValidationEntry {
                name: "good".to_string(),
                errors: vec![],
                warnings: vec![],
                info: vec![],
            }],
            parse_errors: vec![
                "broken.wf: unexpected token".to_string(),
                "garbage.wf: parse error".to_string(),
            ],
        };
        // total = 1 entry + 2 parse errors = 3
        assert_eq!(result.total(), 3);
        // failed = 0 entry failures + 2 parse errors = 2
        assert_eq!(result.failed_count(), 2);
    }

    #[test]
    fn batch_self_referencing_workflow_cycle() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_str().unwrap();

        let wf = parse_wf(
            r#"workflow cyclic {
                meta { trigger = "manual" targets = ["worktree"] }
                call workflow cyclic {}
            }"#,
        );

        let wf_clone = wf.clone();
        let loader = move |name: &str| -> std::result::Result<WorkflowDef, String> {
            if name == "cyclic" {
                Ok(wf_clone.clone())
            } else {
                Err(format!("not found: {name}"))
            }
        };

        let known_bots = HashSet::new();
        let result = validate_workflows_batch(&[wf], &[], path, path, &known_bots, &loader);

        assert_eq!(result.entries.len(), 1);
        let errs = &result.entries[0].errors;
        assert!(
            errs.iter().any(|e| e.message.contains("cycle")),
            "expected cycle detection error, got: {errs:?}"
        );
    }

    /// Write an executable script under `<dir>/.conductor/scripts/`.
    fn write_script(dir: &std::path::Path, name: &str, body: &str) {
        use std::os::unix::fs::PermissionsExt;
        let scripts = dir.join(".conductor/scripts");
        std::fs::create_dir_all(&scripts).unwrap();
        let file = scripts.join(name);
        std::fs::write(&file, body).unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn batch_legacy_output_marker_in_script() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_str().unwrap();
        write_script(
            dir.path(),
            "detect.sh",
            "#!/bin/sh\necho '<<<CONDUCTOR_OUTPUT>>>'\necho '{}'\necho '<<<END_CONDUCTOR_OUTPUT>>>'\n",
        );

        let wf = parse_wf(
            r#"workflow legacy {
                meta { trigger = "manual" targets = ["worktree"] }
                if prior.done {
                    script detect { run = ".conductor/scripts/detect.sh" }
                }
            }"#,
        );

        let known_bots = HashSet::new();
        let result = validate_workflows_batch(&[wf], &[], path, path, &known_bots, &failing_loader);

        let errs = &result.entries[0].errors;
        let legacy: Vec<_> = errs
            .iter()
            .filter(|e| e.message.contains("CONDUCTOR_OUTPUT"))
            .collect();
        assert_eq!(
            legacy.len(),
            1,
            "expected one legacy marker error, got: {errs:?}"
        );
        assert!(legacy[0].message.contains("'detect'"));
        assert!(legacy[0].message.contains("detect.sh"));
        assert!(legacy[0]
            .hint
            .as_deref()
            .unwrap_or("")
            .contains("FLOW_OUTPUT"));
    }

    #[test]
    fn batch_legacy_output_marker_in_always_block_script() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_str().unwrap();
        write_script(
            dir.path(),
            "cleanup.sh",
            "#!/bin/sh\necho '<<<CONDUCTOR_OUTPUT>>>'\necho '{}'\necho '<<<END_CONDUCTOR_OUTPUT>>>'\n",
        );

        let wf = parse_wf(
            r#"workflow legacy-always {
                meta { trigger = "manual" targets = ["worktree"] }
                always {
                    script cleanup { run = ".conductor/scripts/cleanup.sh" }
                }
            }"#,
        );
        assert_eq!(
            wf.always.len(),
            1,
            "script should parse into the always block"
        );

        let known_bots = HashSet::new();
        let result = validate_workflows_batch(&[wf], &[], path, path, &known_bots, &failing_loader);

        let errs = &result.entries[0].errors;
        assert!(
            errs.iter()
                .any(|e| e.message.contains("'cleanup'") && e.message.contains("CONDUCTOR_OUTPUT")),
            "expected legacy marker error for always-block script, got: {errs:?}"
        );
    }

    #[test]
    fn batch_flow_output_script_has_no_legacy_marker_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_str().unwrap();
        write_script(
            dir.path(),
            "detect.sh",
            "#!/bin/sh\necho '<<<FLOW_OUTPUT>>>'\necho '{}'\necho '<<<END_FLOW_OUTPUT>>>'\n",
        );

        let wf = parse_wf(
            r#"workflow current {
                meta { trigger = "manual" targets = ["worktree"] }
                script detect { run = ".conductor/scripts/detect.sh" }
            }"#,
        );

        let known_bots = HashSet::new();
        let result = validate_workflows_batch(&[wf], &[], path, path, &known_bots, &failing_loader);

        let errs = &result.entries[0].errors;
        assert!(errs.is_empty(), "expected no errors, got: {errs:?}");
    }

    // -----------------------------------------------------------------
    // Registry checks, workflow-local resolution, variables, templates
    // -----------------------------------------------------------------

    fn run_batch(dir: &std::path::Path, wf: WorkflowDef) -> WorkflowValidationEntry {
        let path = dir.to_str().unwrap();
        let known_bots = HashSet::new();
        let mut result =
            validate_workflows_batch(&[wf], &[], path, path, &known_bots, &failing_loader);
        result.entries.remove(0)
    }

    fn gate_wf(gate_type: &str, extra: &str) -> WorkflowDef {
        crate::workflow::coordinator::gate_test_def(gate_type, extra)
    }

    fn write_file(dir: &std::path::Path, rel: &str, body: &str) {
        let file = dir.join(rel);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, body).unwrap();
    }

    #[test]
    fn batch_misnamed_hook_reviewer_fails() {
        let dir = tempfile::tempdir().unwrap();
        write_file(
            dir.path(),
            ".conductor/agents/foo-check.md",
            "---\nrole: reviewer\n---\nReview.\n",
        );
        let wf = parse_wf(
            r#"workflow hook-reviewers {
                meta { trigger = "manual" targets = ["worktree"] }
                call foo-check { output = "review-findings" }
            }"#,
        );
        let entry = run_batch(dir.path(), wf);
        assert!(
            entry
                .errors
                .iter()
                .any(|e| e.message.contains("foo-check") && e.message.contains("aggregator")),
            "got: {:?}",
            entry.errors
        );
    }

    #[test]
    fn conductor_ai_reviewer_workflows_follow_the_convention() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let mut defs = Vec::new();
        for name in ["review-pr", "hook-reviewers"] {
            let path = root.join(".conductor/workflows").join(format!("{name}.wf"));
            let src = std::fs::read_to_string(&path).unwrap();
            defs.push(parse_workflow_str(&src, path.to_str().unwrap()).unwrap());
        }
        let wft =
            std::fs::read_to_string(root.join("conductor-core/templates/review-pr.wft")).unwrap();
        let template = crate::workflow_template::parse_wft(&wft, "review-pr.wft").unwrap();
        defs.push(parse_workflow_str(&template.body, "review-pr.wft").unwrap());
        for def in &defs {
            let (errors, warnings) = reviewer_naming_issues(def);
            assert!(
                errors.is_empty() && warnings.is_empty(),
                "{}: {errors:?} {warnings:?}",
                def.name
            );
        }
    }

    #[test]
    fn batch_unknown_gate_type_fails() {
        let dir = tempfile::tempdir().unwrap();
        let entry = run_batch(dir.path(), gate_wf("bogus_gate", r#"prompt = "x""#));
        assert!(
            entry.errors.iter().any(|e| e.message.contains("bogus_gate")
                && e.message.contains("no registered GateResolver")),
            "expected unknown gate error naming the gate, got: {:?}",
            entry.errors
        );
    }

    #[test]
    fn batch_known_gate_types_pass() {
        let dir = tempfile::tempdir().unwrap();
        for (gate_type, extra) in crate::workflow::coordinator::RUN_GATE_TYPE_CASES {
            let entry = run_batch(dir.path(), gate_wf(gate_type, extra));
            assert!(
                entry.errors.is_empty(),
                "gate type {gate_type} should pass, got: {:?}",
                entry.errors
            );
        }
    }

    fn timeout_none_src(gate_type: &str, extra: &str) -> String {
        format!(
            r#"workflow gate-test {{
                meta {{ trigger = "manual" targets = ["worktree"] }}
                gate {gate_type} {{ prompt = "x" timeout = none {extra} }}
            }}"#
        )
    }

    /// `timeout = none` gives a human gate no time limit (runkon 0.17, #3982).
    #[test]
    fn batch_timeout_none_on_a_human_gate_passes() {
        let dir = tempfile::tempdir().unwrap();
        for gate_type in ["human_approval", "human_review"] {
            let wf = parse_wf(&timeout_none_src(gate_type, ""));
            match &wf.body[0] {
                WorkflowNode::Gate(g) => assert_eq!(g.timeout_secs, None, "{gate_type}"),
                other => panic!("expected a gate, got {other:?}"),
            }
            let entry = run_batch(dir.path(), wf);
            assert!(entry.errors.is_empty(), "{gate_type}: {:?}", entry.errors);
        }
    }

    /// `timeout = none` is refused with `on_timeout`, and on a gate a machine decides.
    #[test]
    fn timeout_none_with_on_timeout_or_on_pr_checks_is_rejected() {
        let err = parse_workflow_str(
            &timeout_none_src("human_approval", "on_timeout = fail"),
            "<test>",
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("`timeout = none` cannot be combined with `on_timeout`"),
            "{err}"
        );
        let err = parse_workflow_str(&timeout_none_src("pr_checks", ""), "<test>")
            .unwrap_err()
            .to_string();
        assert!(err.contains("`timeout = none` is valid only on"), "{err}");
    }

    #[test]
    fn batch_call_passes_registry_check() {
        let dir = tempfile::tempdir().unwrap();
        write_file(
            dir.path(),
            ".conductor/agents/helper.md",
            "---\nrole: actor\n---\nDo it.\n",
        );
        let wf = parse_wf(
            r#"workflow call-test {
                meta { trigger = "manual" targets = ["worktree"] }
                call helper {}
            }"#,
        );
        let entry = run_batch(dir.path(), wf);
        assert!(entry.errors.is_empty(), "got: {:?}", entry.errors);
    }

    #[test]
    fn batch_workflow_local_agent_resolves() {
        let dir = tempfile::tempdir().unwrap();
        write_file(
            dir.path(),
            ".conductor/workflows/local-agent/agents/only-here.md",
            "---\nrole: actor\n---\nDo it.\n",
        );
        let wf = parse_wf(
            r#"workflow local-agent {
                meta { trigger = "manual" targets = ["worktree"] }
                call only-here {}
            }"#,
        );
        let entry = run_batch(dir.path(), wf);
        assert!(
            !entry
                .errors
                .iter()
                .any(|e| e.message.contains("missing agent")),
            "got: {:?}",
            entry.errors
        );
    }

    #[test]
    fn batch_workflow_local_schema_resolves() {
        let dir = tempfile::tempdir().unwrap();
        write_file(
            dir.path(),
            ".conductor/agents/helper.md",
            "---\nrole: actor\n---\nDo it.\n",
        );
        write_file(
            dir.path(),
            ".conductor/workflows/local-schema/schemas/only-here.yaml",
            "fields:\n  summary: string\n",
        );
        let wf = parse_wf(
            r#"workflow local-schema {
                meta { trigger = "manual" targets = ["worktree"] }
                call helper { output = "only-here" }
            }"#,
        );
        let entry = run_batch(dir.path(), wf);
        assert!(
            !entry.errors.iter().any(|e| e.message.contains("schema")),
            "got: {:?}",
            entry.errors
        );
    }

    #[test]
    fn batch_missing_script_fails() {
        let dir = tempfile::tempdir().unwrap();
        let wf = parse_wf(
            r#"workflow script-test {
                meta { trigger = "manual" targets = ["worktree"] }
                script gone { run = ".conductor/scripts/gone.sh" }
            }"#,
        );
        let entry = run_batch(dir.path(), wf);
        assert!(
            entry.errors.iter().any(|e| e.message.contains("'gone'")),
            "got: {:?}",
            entry.errors
        );
    }

    #[test]
    fn batch_script_named_without_its_ending_is_found_and_read() {
        let src = r#"workflow script-test {
            meta { trigger = "manual" targets = ["worktree"] }
            script detect { run = ".conductor/scripts/detect" }
        }"#;
        let dir = tempfile::tempdir().unwrap();
        write_script(dir.path(), "detect.sh", "#!/bin/sh\necho hi\n");
        let entry = run_batch(dir.path(), parse_wf(src));
        assert!(entry.errors.is_empty(), "got: {:?}", entry.errors);

        // The legacy marker is only reported when the file itself was read.
        write_script(
            dir.path(),
            "detect.sh",
            "#!/bin/sh\necho '<<<CONDUCTOR_OUTPUT>>>'\n",
        );
        let entry = run_batch(dir.path(), parse_wf(src));
        assert_eq!(entry.errors.len(), 1, "got: {:?}", entry.errors);
        let message = &entry.errors[0].message;
        assert!(message.contains("CONDUCTOR_OUTPUT"), "got: {message}");
        assert!(message.contains("detect.sh"), "got: {message}");
    }

    #[test]
    fn batch_script_with_an_added_extension_is_found_only_with_the_key() {
        let src = r#"workflow script-test {
            meta { trigger = "manual" targets = ["worktree"] }
            script detect { run = ".conductor/scripts/detect" }
        }"#;
        let dir = tempfile::tempdir().unwrap();
        write_script(dir.path(), "detect.kts", "#!/bin/sh\necho hi\n");
        let entry = run_batch(dir.path(), parse_wf(src));
        assert!(!entry.errors.is_empty(), "detect.kts was found");

        write_file(
            dir.path(),
            ".conductor/pipeline.toml",
            "[scripts]\nextensions = [\"kts\"]\n",
        );
        let entry = run_batch(dir.path(), parse_wf(src));
        assert!(entry.errors.is_empty(), "got: {:?}", entry.errors);
    }

    #[test]
    fn batch_shell_command_is_not_a_missing_script() {
        let dir = tempfile::tempdir().unwrap();
        let wf = parse_wf(
            r#"workflow script-test {
                meta { trigger = "manual" targets = ["worktree"] }
                script greet { run = "echo hi" }
            }"#,
        );
        let entry = run_batch(dir.path(), wf);
        assert!(entry.errors.is_empty(), "got: {:?}", entry.errors);
    }

    #[test]
    fn batch_non_executable_script_fails() {
        let dir = tempfile::tempdir().unwrap();
        write_file(
            dir.path(),
            ".conductor/scripts/plain.sh",
            "#!/bin/sh\necho hi\n",
        );
        let file = dir.path().join(".conductor/scripts/plain.sh");
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        }
        let wf = parse_wf(
            r#"workflow script-test {
                meta { trigger = "manual" targets = ["worktree"] }
                script plain { run = ".conductor/scripts/plain.sh" }
            }"#,
        );
        let entry = run_batch(dir.path(), wf);
        assert!(
            entry
                .errors
                .iter()
                .any(|e| e.message.contains("not executable")),
            "got: {:?}",
            entry.errors
        );
    }

    #[test]
    fn export_keys_found_in_json_positions_only() {
        let keys = script_export_keys(
            "#!/bin/sh\n# repo: comment\n\
             jq -n --arg runkon_version \"$v\" '{markers: [], context: $c, plan_path: $p}'\n\
             echo '{\"markers\": [], \"exported_key\": \"v\"}'\n\
             gh repo view --json nameWithOwner\n\
             x=\"${REPO:-x}\"\ncurl https://x\n",
        );
        for k in ["plan_path", "exported_key", "runkon_version", "markers"] {
            assert!(keys.contains(k), "missing {k}: {keys:?}");
        }
        for k in ["repo", "REPO", "nameWithOwner", "https"] {
            assert!(!keys.contains(k), "unexpected {k}: {keys:?}");
        }
    }

    fn vars_dir(script: &str, brief: &str) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        write_script(dir.path(), "emit.sh", script);
        write_file(
            dir.path(),
            ".conductor/agents/helper.md",
            &format!("---\nrole: actor\n---\n{brief}\n"),
        );
        write_file(
            dir.path(),
            ".conductor/agents/later.md",
            "---\nrole: actor\n---\n{{late_key}}\n",
        );
        dir
    }

    fn warning_msgs(dir: &tempfile::TempDir, body: &str) -> Vec<String> {
        let src = format!(
            "workflow vars {{ meta {{ trigger = \"manual\" targets = [\"worktree\"] }} {body} }}"
        );
        let wf_path = dir.path().join(".conductor/workflows/vars.wf");
        write_file(dir.path(), ".conductor/workflows/vars.wf", &src);
        let wf = parse_workflow_str(&src, wf_path.to_str().unwrap()).unwrap();
        let entry = run_batch(dir.path(), wf);
        entry.warnings.into_iter().map(|w| w.message).collect()
    }

    #[test]
    fn brief_repo_not_exported_by_script_mentioning_gh_repo_view() {
        let dir = vars_dir(
            "#!/bin/sh\ngh repo view --json nameWithOwner\necho '{\"markers\": []}'\n",
            "slug {{repo}}",
        );
        let msgs = warning_msgs(
            &dir,
            "call helper {} script emit { run = \".conductor/scripts/emit.sh\" }",
        );
        assert!(
            msgs.iter()
                .any(|m| m.contains("'{{repo}}'") && m.contains("agent helper")),
            "got: {msgs:?}"
        );
    }

    #[test]
    fn brief_sees_only_exports_from_earlier_scripts() {
        let dir = vars_dir("#!/bin/sh\necho '{\"late_key\": \"v\"}'\n", "{{late_key}}");
        let msgs = warning_msgs(
            &dir,
            "call helper {} script emit { run = \".conductor/scripts/emit.sh\" } call later {}",
        );
        assert!(
            msgs.iter()
                .any(|m| m.contains("'{{late_key}}'") && m.contains("agent helper")),
            "helper runs before the script: {msgs:?}"
        );
        assert!(
            !msgs.iter().any(|m| m.contains("agent later")),
            "later runs after the script: {msgs:?}"
        );
    }

    #[test]
    fn brief_sees_exports_from_a_later_script_in_the_same_loop() {
        let dir = vars_dir("#!/bin/sh\necho '{\"late_key\": \"v\"}'\n", "{{late_key}}");
        let msgs = warning_msgs(
            &dir,
            "do { max_iterations = 3 call helper {} script emit { run = \".conductor/scripts/emit.sh\" } } while emit.late_key",
        );
        assert!(
            !msgs.iter().any(|m| m.contains("agent helper")),
            "got: {msgs:?}"
        );
    }

    #[test]
    fn batch_unknown_variable_warns() {
        let dir = tempfile::tempdir().unwrap();
        write_script(
            dir.path(),
            "emit.sh",
            "#!/bin/sh\necho '{\"exported_key\": \"v\"}'\n",
        );
        write_file(
            dir.path(),
            ".conductor/agents/helper.md",
            "---\nrole: actor\n---\nBrief {{bogus}} {{prior_context}} {{#if x}}y{{/if}}\n",
        );
        let src = r#"workflow vars {
            meta { trigger = "manual" targets = ["worktree"] }
            inputs { declared }
            script emit { run = ".conductor/scripts/emit.sh" }
            script consume {
                run = ".conductor/scripts/emit.sh"
                env = { A = "{{nope}}" B = "{{declared}}" C = "{{prior_context}}" D = "{{exported_key}}" E = "{{emit.thing}}" F = "{{ticket_id}}" }
            }
            call helper {}
        }"#;
        let wf_path = dir.path().join(".conductor/workflows/vars.wf");
        write_file(dir.path(), ".conductor/workflows/vars.wf", src);
        let wf = parse_workflow_str(src, wf_path.to_str().unwrap()).unwrap();
        let entry = run_batch(dir.path(), wf);
        assert!(entry.errors.is_empty(), "got: {:?}", entry.errors);
        let msgs: Vec<&str> = entry.warnings.iter().map(|w| w.message.as_str()).collect();
        assert!(
            msgs.iter().any(|m| m.contains("'{{nope}}'")),
            "got: {msgs:?}"
        );
        assert!(
            msgs.iter()
                .any(|m| m.contains("'{{bogus}}'") && m.contains("agent helper")),
            "brief variable should warn: {msgs:?}"
        );
        for known in [
            "declared",
            "prior_context",
            "exported_key",
            "emit.thing",
            "ticket_id",
            "#if",
            "/if",
        ] {
            assert!(
                !msgs
                    .iter()
                    .any(|m| m.contains(&format!("'{{{{{known}}}}}'"))),
                "{known} must not warn: {msgs:?}"
            );
        }
    }

    #[test]
    fn batch_literal_open_braces_in_agent_do_not_warn() {
        // Since runkon 0.11 the engine keeps a literal `{{`, so nothing is reported.
        let dir = tempfile::tempdir().unwrap();
        write_file(
            dir.path(),
            ".conductor/agents/literal.md",
            "---\nrole: actor\n---\nIf it shows a literal `{{`, stop.\nThen fetch {{ticket_id}}.\n",
        );
        let src = r#"workflow rp {
            meta { trigger = "manual" targets = ["worktree"] }
            call literal {}
        }"#;
        let wf_path = dir.path().join(".conductor/workflows/rp.wf");
        write_file(dir.path(), ".conductor/workflows/rp.wf", src);
        let wf = parse_workflow_str(src, wf_path.to_str().unwrap()).unwrap();
        let entry = run_batch(dir.path(), wf);
        let msgs: Vec<&str> = entry.warnings.iter().map(|w| w.message.as_str()).collect();
        assert!(
            !msgs.iter().any(|m| m.contains("agent literal")),
            "got: {msgs:?}"
        );
    }

    fn template_source(name: &str, body: &str) -> (String, String) {
        (
            format!("{name}.wft"),
            format!("---\nname: {name}\ndescription: test\nversion: \"1.0.0\"\n---\n{body}\n"),
        )
    }

    #[test]
    fn templates_broken_gate_fails() {
        let body = r#"workflow broken {
            meta { trigger = "manual" targets = ["worktree"] }
            gate bogus_gate { prompt = "x" timeout = "1h" on_timeout = fail }
        }"#;
        let result = validate_template_sources(&[template_source("broken", body)], ".", ".");
        assert_eq!(result.failed_count(), 1);
        assert_eq!(result.entries[0].name, "template:broken");
        assert!(
            result.entries[0]
                .errors
                .iter()
                .any(|e| e.message.contains("bogus_gate")),
            "got: {:?}",
            result.entries[0].errors
        );
    }

    #[test]
    fn templates_parse_error_reported() {
        let sources = vec![("bad.wft".to_string(), "no frontmatter here".to_string())];
        let result = validate_template_sources(&sources, ".", ".");
        assert_eq!(result.parse_errors.len(), 1);
        assert_eq!(result.failed_count(), 1);
    }

    fn new_key_template() -> Vec<(String, String)> {
        let body = r#"workflow uses_export {
            meta { trigger = "manual" targets = ["worktree"] }
            script emit { run = ".conductor/scripts/emit.sh" }
            script consume {
                run = ".conductor/scripts/emit.sh"
                env = { A = "{{new_key}}" }
            }
        }"#;
        vec![template_source("uses_export", body)]
    }

    fn new_key_warns(result: &BatchValidationResult) -> bool {
        result
            .entries
            .iter()
            .flat_map(|e| e.warnings.iter())
            .any(|w| w.message.contains("'{{new_key}}'"))
    }

    fn write_emit_script(dir: &std::path::Path) {
        write_script(dir, "emit.sh", "#!/bin/sh\necho '{\"new_key\": \"v\"}'\n");
    }

    #[test]
    fn template_script_export_resolves_from_worktree() {
        let worktree = tempfile::tempdir().unwrap();
        let main = tempfile::tempdir().unwrap();
        write_emit_script(worktree.path());
        let result = validate_template_sources(
            &new_key_template(),
            worktree.path().to_str().unwrap(),
            main.path().to_str().unwrap(),
        );
        assert!(!new_key_warns(&result), "got: {:?}", result.entries);
    }

    #[test]
    fn template_script_export_missing_from_main_checkout_warns() {
        let worktree = tempfile::tempdir().unwrap();
        let main = tempfile::tempdir().unwrap();
        write_emit_script(worktree.path());
        let main_path = main.path().to_str().unwrap();
        let result = validate_template_sources(&new_key_template(), main_path, main_path);
        assert!(new_key_warns(&result), "got: {:?}", result.entries);
    }

    #[test]
    fn template_script_export_falls_back_to_main_checkout() {
        let worktree = tempfile::tempdir().unwrap();
        let main = tempfile::tempdir().unwrap();
        write_emit_script(main.path());
        let result = validate_template_sources(
            &new_key_template(),
            worktree.path().to_str().unwrap(),
            main.path().to_str().unwrap(),
        );
        assert!(!new_key_warns(&result), "got: {:?}", result.entries);
    }

    #[test]
    fn template_script_with_an_added_extension_is_read_only_with_the_key() {
        let dir = tempfile::tempdir().unwrap();
        write_script(
            dir.path(),
            "emit.kts",
            "#!/bin/sh\necho '{\"new_key\": \"v\"}'\n",
        );
        let sources: Vec<(String, String)> = new_key_template()
            .into_iter()
            .map(|(file, text)| (file, text.replace("scripts/emit.sh", "scripts/emit")))
            .collect();
        let path = dir.path().to_str().unwrap();
        let result = validate_template_sources(&sources, path, path);
        assert!(new_key_warns(&result), "got: {:?}", result.entries);
        write_file(
            dir.path(),
            ".conductor/pipeline.toml",
            "[scripts]\nextensions = [\"kts\"]\n",
        );
        let result = validate_template_sources(&sources, path, path);
        assert!(!new_key_warns(&result), "got: {:?}", result.entries);
    }

    #[test]
    fn embedded_templates_all_pass() {
        let sources = crate::workflow_template::embedded_template_sources();
        assert!(!sources.is_empty(), "no embedded templates found");
        let result = validate_template_sources(&sources, ".", ".");
        let failures: Vec<String> = result
            .entries
            .iter()
            .filter(|e| !e.errors.is_empty())
            .map(|e| format!("{}: {:?}", e.name, e.errors))
            .chain(result.parse_errors.iter().cloned())
            .collect();
        assert!(failures.is_empty(), "template failures: {failures:#?}");
    }
}
