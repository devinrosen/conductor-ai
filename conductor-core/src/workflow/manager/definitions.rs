use std::collections::HashSet;
use std::path::{Path, PathBuf};

use crate::error::Result;
use crate::pipeline::RunPipeline;
use runkon_flow::dsl as workflow_dsl;
use runkon_flow::dsl::WorkflowLoadError;
use runkon_flow::lookup::{FallbackRoots, PipelineLayers};

/// Subdirectory of each layer root that holds the `.wf` files.
const WORKFLOWS_SUBDIR: &str = ".conductor/workflows";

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
/// validation can tell a missing workflow from a broken one. `validate_single` passes it to
/// `validate_workflows_batch`.
fn make_workflow_loader(
    wt_path: &str,
    repo_path: &str,
    fallback: FallbackRoots,
) -> impl Fn(&str) -> std::result::Result<runkon_flow::dsl::WorkflowDef, WorkflowLoadError> {
    let (wt, repo) = (PathBuf::from(wt_path), PathBuf::from(repo_path));
    move |name: &str| {
        let layers = crate::pipeline::worktree_layers(&wt, &repo, &fallback);
        load_layered(&layers, name)
    }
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
    let fallback =
        crate::pipeline::cached_fallback_roots(Path::new(worktree_path), Path::new(repo_path));
    list_defs_layered(worktree_path, repo_path, &fallback)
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
    list_defs_layered(worktree_path, repo_path, &pipeline.fallback)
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
    let fallback =
        crate::pipeline::cached_fallback_roots(Path::new(worktree_path), Path::new(repo_path));
    load_def_layered(worktree_path, repo_path, name, &fallback)
}

/// [`load_def_by_name`] for validation loaders: the error says whether the workflow exists in
/// no layer ([`WorkflowLoadError::NotFound`], fine for an `optional = true` hook call) or is
/// broken (`Invalid`), which a `ConductorError` would flatten into one message.
pub fn load_def_for_validation(
    worktree_path: &str,
    repo_path: &str,
    name: &str,
) -> std::result::Result<runkon_flow::dsl::WorkflowDef, WorkflowLoadError> {
    let (wt, repo) = (Path::new(worktree_path), Path::new(repo_path));
    let fallback = crate::pipeline::cached_fallback_roots(wt, repo);
    load_layered(&crate::pipeline::worktree_layers(wt, repo, &fallback), name)
}

/// Load the definition a run will execute, fetching the repo's pinned pipeline base first when
/// it isn't cached (so a workflow that exists only in the base loads). For launchers that
/// start a run: CLI and MCP. Listings use [`load_def_by_name`], which never downloads.
pub fn load_def_for_run(
    worktree_path: &str,
    repo_path: &str,
    name: &str,
) -> Result<runkon_flow::dsl::WorkflowDef> {
    let pipeline = RunPipeline::resolve(
        Path::new(worktree_path),
        Path::new(repo_path),
        crate::pipeline::FetchPolicy::FetchIfMissing,
    )?;
    load_def_layered(worktree_path, repo_path, name, &pipeline.fallback)
}

/// [`load_def_by_name`] with the roots of an already resolved pipeline.
pub fn load_def_by_name_with_pipeline(
    worktree_path: &str,
    repo_path: &str,
    name: &str,
    pipeline: &RunPipeline,
) -> Result<runkon_flow::dsl::WorkflowDef> {
    load_def_layered(worktree_path, repo_path, name, &pipeline.fallback)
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
        let layers = crate::pipeline::worktree_layers(wt.path(), checkout.path(), &fallback);
        assert_eq!(
            layers.repo_path,
            wt.path(),
            "the worktree is the repo layer"
        );
        let def = load_layered(&layers, "foo").expect("resolves from the base, not the checkout");
        assert_eq!(def.name, "foo");
    }

    #[test]
    fn an_empty_worktree_path_still_means_the_repo() {
        let (r, w, empty) = (Path::new("/r"), Path::new("/w"), Path::new(""));
        assert_eq!(crate::pipeline::lookup_paths(empty, r), (r, r));
        assert_eq!(crate::pipeline::lookup_paths(w, empty), (w, w));
    }
}
