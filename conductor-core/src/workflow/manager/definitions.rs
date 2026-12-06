use std::collections::HashSet;
use std::path::{Path, PathBuf};

use crate::error::Result;
use crate::pipeline::RunPipeline;
use runkon_flow::dsl as workflow_dsl;
use runkon_flow::dsl::WorkflowLoadError;
use runkon_flow::lookup::{FallbackRoots, PipelineLayers};

/// Subdirectory of each layer root that holds the `.wf` files.
const WORKFLOWS_SUBDIR: &str = ".conductor/workflows";

/// The worktree and repo paths to search, with an empty one standing for the other (the TUI
/// lists a repo's workflows with no worktree), so an empty path never means "the current
/// directory".
pub(crate) fn effective_paths<'a>(wt: &'a str, repo: &'a str) -> (&'a str, &'a str) {
    match (wt.is_empty(), repo.is_empty()) {
        (true, _) => (repo, repo),
        (_, true) => (wt, wt),
        _ => (wt, crate::pipeline::lookup_repo_root_str(wt, repo)),
    }
}

/// Load `name` through `layers`: the one layered workflow lookup, shared by listings, validation,
/// runs and the optional-call existence check, so they can't disagree on where workflows live.
pub(crate) fn load_layered(
    layers: &PipelineLayers,
    name: &str,
) -> std::result::Result<runkon_flow::dsl::WorkflowDef, WorkflowLoadError> {
    workflow_dsl::load_workflow_layered(layers, Path::new(WORKFLOWS_SUBDIR), name)
        .map(|(def, _origin)| def)
}

/// Build a workflow-by-name loader closure for batch validation.
///
/// Searches the worktree, then the repo, then the pinned pipeline base `fallback`. Captures
/// owned copies of the paths so the returned closure can outlive the borrows. A workflow
/// that exists in no layer is [`WorkflowLoadError::NotFound`], anything else `Invalid`, so
/// validation can tell a missing workflow from a broken one. Used by both `validate_single`
/// and `list_defs_with_validation` to drive `validate_workflows_batch`.
fn make_workflow_loader(
    wt_path: &str,
    repo_path: &str,
    fallback: FallbackRoots,
) -> impl Fn(&str) -> std::result::Result<runkon_flow::dsl::WorkflowDef, WorkflowLoadError> {
    let (wt, repo) = effective_paths(wt_path, repo_path);
    let (wt, repo) = (PathBuf::from(wt), PathBuf::from(repo));
    move |name: &str| {
        let layers = PipelineLayers::new(&wt, &repo, &fallback);
        load_layered(&layers, name)
    }
}

/// Represents a workflow that failed to parse or failed post-parse validation.
///
/// Used by [`list_defs_with_validation`] to communicate invalid workflows with
/// semantic field names.
#[derive(Clone, Debug)]
pub struct InvalidWorkflowEntry {
    /// The workflow name (or filename stem for parse failures).
    pub name: String,
    /// The error message explaining why the workflow is invalid.
    pub error: String,
}

/// Load workflow definitions from the filesystem for a worktree.
///
/// Returns `(defs, warnings)` — warnings contain one entry per `.wf` file
/// that failed to parse. Successfully-parsed definitions are always returned
/// even when some files are broken.
///
/// Definitions come from the worktree, the repo and the repo's pinned pipeline base (read
/// from the cache only: a listing never downloads). A workflow in an earlier layer shadows
/// one of the same name in a later layer.
pub fn list_defs(
    worktree_path: &str,
    repo_path: &str,
) -> Result<(
    Vec<runkon_flow::dsl::WorkflowDef>,
    Vec<runkon_flow::dsl::WorkflowWarning>,
)> {
    let (wt, repo) = effective_paths(worktree_path, repo_path);
    let fallback = crate::pipeline::cached_fallback_roots(Path::new(wt), Path::new(repo));
    list_defs_layered(wt, repo, &fallback)
}

/// [`list_defs`] with the roots of an already resolved pipeline.
pub fn list_defs_with_pipeline(
    worktree_path: &str,
    repo_path: &str,
    pipeline: &RunPipeline,
) -> Result<(
    Vec<runkon_flow::dsl::WorkflowDef>,
    Vec<runkon_flow::dsl::WorkflowWarning>,
)> {
    let (wt, repo) = effective_paths(worktree_path, repo_path);
    list_defs_layered(wt, repo, &pipeline.fallback)
}

fn list_defs_layered(
    wt: &str,
    repo: &str,
    fallback: &FallbackRoots,
) -> Result<(
    Vec<runkon_flow::dsl::WorkflowDef>,
    Vec<runkon_flow::dsl::WorkflowWarning>,
)> {
    let layers = crate::pipeline::worktree_layers(Path::new(wt), Path::new(repo), fallback);
    let (defs, warnings) =
        workflow_dsl::load_workflow_defs_layered(&layers, Path::new(WORKFLOWS_SUBDIR))
            .map_err(crate::error::ConductorError::Workflow)?;
    Ok((defs.into_iter().map(|(def, _)| def).collect(), warnings))
}

/// Load a single workflow definition by name (worktree, repo, then the pinned pipeline
/// base from the cache).
pub fn load_def_by_name(
    worktree_path: &str,
    repo_path: &str,
    name: &str,
) -> Result<runkon_flow::dsl::WorkflowDef> {
    let (wt, repo) = effective_paths(worktree_path, repo_path);
    let fallback = crate::pipeline::cached_fallback_roots(Path::new(wt), Path::new(repo));
    load_def_layered(wt, repo, name, &fallback)
}

/// [`load_def_by_name`] for validation loaders: the error says whether the workflow exists in
/// no layer ([`WorkflowLoadError::NotFound`], fine for an `optional = true` hook call) or is
/// broken (`Invalid`), which a `ConductorError` would flatten into one message.
pub fn load_def_for_validation(
    worktree_path: &str,
    repo_path: &str,
    name: &str,
) -> std::result::Result<runkon_flow::dsl::WorkflowDef, WorkflowLoadError> {
    let (wt, repo) = effective_paths(worktree_path, repo_path);
    let fallback = crate::pipeline::cached_fallback_roots(Path::new(wt), Path::new(repo));
    let layers = PipelineLayers::new(Path::new(wt), Path::new(repo), &fallback);
    load_layered(&layers, name)
}

/// Load the definition a run will execute, fetching the repo's pinned pipeline base first when
/// it isn't cached (so a workflow that exists only in the base loads). For launchers that
/// start a run: CLI and MCP. Listings use [`load_def_by_name`], which never downloads.
pub fn load_def_for_run(
    worktree_path: &str,
    repo_path: &str,
    name: &str,
) -> Result<runkon_flow::dsl::WorkflowDef> {
    let (wt, repo) = effective_paths(worktree_path, repo_path);
    let pipeline = RunPipeline::resolve(
        Path::new(wt),
        Path::new(repo),
        crate::pipeline::FetchPolicy::FetchIfMissing,
    )?;
    load_def_layered(wt, repo, name, &pipeline.fallback)
}

/// [`load_def_by_name`] with the roots of an already resolved pipeline.
pub fn load_def_by_name_with_pipeline(
    worktree_path: &str,
    repo_path: &str,
    name: &str,
    pipeline: &RunPipeline,
) -> Result<runkon_flow::dsl::WorkflowDef> {
    let (wt, repo) = effective_paths(worktree_path, repo_path);
    load_def_layered(wt, repo, name, &pipeline.fallback)
}

fn load_def_layered(
    wt: &str,
    repo: &str,
    name: &str,
    fallback: &FallbackRoots,
) -> Result<runkon_flow::dsl::WorkflowDef> {
    let layers = crate::pipeline::worktree_layers(Path::new(wt), Path::new(repo), fallback);
    load_layered(&layers, name).map_err(|e| crate::error::ConductorError::Workflow(e.to_string()))
}

/// Validate a single workflow definition using the full batch validation
/// pipeline (agents, snippets, schemas, cycles, semantics, scripts, bot names).
///
/// This is a convenience wrapper around [`validate_workflows_batch`] for callers
/// that already have a loaded `WorkflowDef` — e.g. the MCP tool.
pub fn validate_single(
    wt_path: &str,
    repo_path: &str,
    workflow: &runkon_flow::dsl::WorkflowDef,
    known_bots: &HashSet<String>,
) -> crate::workflow::batch_validate::WorkflowValidationEntry {
    let loader = make_workflow_loader(
        wt_path,
        repo_path,
        crate::pipeline::cached_fallback_roots(Path::new(wt_path), Path::new(repo_path)),
    );
    let result = crate::workflow::batch_validate::validate_workflows_batch(
        std::slice::from_ref(workflow),
        &[],
        wt_path,
        repo_path,
        known_bots,
        &loader,
    );
    // validate_workflows_batch produces exactly one entry per input workflow,
    // so with a single-item slice this always yields one element.
    // Use unwrap_or_else to avoid a bare expect() in library code.
    result.entries.into_iter().next().unwrap_or_else(|| {
        crate::workflow::batch_validate::WorkflowValidationEntry {
            name: workflow.name.clone(),
            errors: vec![runkon_flow::dsl::ValidationError {
                message: "internal error: batch validation returned no entries".to_string(),
                hint: None,
            }],
            warnings: vec![],
            info: vec![],
        }
    })
}

/// Load workflow definitions and run full validation (parse + post-parse).
///
/// Returns `(valid_defs, invalid_entries)` where:
/// - `valid_defs` are successfully-parsed and validated definitions
/// - `invalid_entries` are invalid workflows with their error messages
///
/// Invalid entries include both parse failures (from `WorkflowWarning`) and
/// validation errors from the batch validation pipeline.
///
/// This is the authoritative method for loading and validating workflows
/// for UI display — it handles both parse and post-parse validation in one call.
pub fn list_defs_with_validation(
    wt_path: &str,
    repo_path: &str,
    known_bots: &HashSet<String>,
) -> Result<(
    Vec<runkon_flow::dsl::WorkflowDef>,
    Vec<InvalidWorkflowEntry>,
)> {
    let (defs, warnings) = list_defs(wt_path, repo_path)?;

    // Convert parse failures to invalid entries.
    let mut invalid_entries: Vec<InvalidWorkflowEntry> = warnings
        .iter()
        .map(|w| {
            let name = std::path::Path::new(&w.file)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or(&w.file)
                .to_string();
            InvalidWorkflowEntry {
                name,
                error: w.message.clone(),
            }
        })
        .collect();

    // Run post-parse validation on successfully-parsed defs.
    let loader = make_workflow_loader(
        wt_path,
        repo_path,
        crate::pipeline::cached_fallback_roots(Path::new(wt_path), Path::new(repo_path)),
    );

    let validation = crate::workflow::batch_validate::validate_workflows_batch(
        &defs,
        &[],
        wt_path,
        repo_path,
        known_bots,
        &loader,
    );

    // Add validation errors to invalid_entries.
    for entry in &validation.entries {
        if !entry.errors.is_empty() {
            let msg = entry
                .errors
                .iter()
                .map(|v| v.message.as_str())
                .collect::<Vec<_>>()
                .join("; ");
            invalid_entries.push(InvalidWorkflowEntry {
                name: entry.name.clone(),
                error: msg,
            });
        }
    }

    // Build a set of invalid workflow names for efficient O(N) lookup.
    let invalid_names: HashSet<String> = validation
        .entries
        .iter()
        .filter(|e| !e.errors.is_empty())
        .map(|e| e.name.clone())
        .collect();

    // Filter out defs that failed validation.
    let valid_defs: Vec<_> = defs
        .into_iter()
        .filter(|d| !invalid_names.contains(&d.name))
        .collect();

    Ok((valid_defs, invalid_entries))
}

#[cfg(test)]
mod worktree_layer_tests {
    use super::*;

    const WF: &str =
        "workflow foo {\n meta { trigger = \"manual\" targets = [\"worktree\"] }\n call bar\n}\n";

    fn tree_with(files: &[(&str, &str)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".conductor/workflows")).unwrap();
        for (f, content) in files {
            std::fs::write(dir.path().join(".conductor/workflows").join(f), content).unwrap();
        }
        dir
    }

    #[test]
    fn a_worktree_that_deleted_a_workflow_gets_the_base_copy() {
        // The checkout's copy is unparseable, so using it would fail the load.
        let checkout = tree_with(&[("foo.wf", "not a workflow")]);
        let wt = tree_with(&[]);
        let base = tree_with(&[("foo.wf", WF)]);
        let fallback = FallbackRoots::new([base.path()]).unwrap();
        let (w, r) = effective_paths(
            wt.path().to_str().unwrap(),
            checkout.path().to_str().unwrap(),
        );
        assert_eq!(r, w, "the worktree is the repo layer");
        let layers = PipelineLayers::new(Path::new(w), Path::new(r), &fallback);
        let def = load_layered(&layers, "foo").expect("resolves from the base, not the checkout");
        assert_eq!(def.name, "foo");
    }

    #[test]
    fn an_empty_worktree_path_still_means_the_repo() {
        assert_eq!(effective_paths("", "/r"), ("/r", "/r"));
        assert_eq!(effective_paths("/w", ""), ("/w", "/w"));
    }
}
