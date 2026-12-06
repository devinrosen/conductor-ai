use std::path::{Path, PathBuf};

use runkon_flow::lookup::FallbackRoots;

use super::loader::{
    contained_in_root, find_schema_path, parse_schema_file, validate_name_segment,
};
use super::types::SchemaRef;

/// An issue detected when checking a schema reference during validation.
#[derive(Debug)]
pub enum SchemaIssue {
    /// Schema file was not found at any of the search paths.
    Missing(String),
    /// Schema file was found but could not be parsed or is structurally invalid.
    Invalid { name: String, error: String },
}

/// Locate the filesystem path for a schema short-name without parsing it.
///
/// Returns `None` if the file does not exist at any expected location.
fn locate_schema_name_path(
    worktree_path: &str,
    repo_path: &str,
    name: &str,
    workflow_name: Option<&str>,
    fallback: &FallbackRoots,
) -> std::result::Result<Option<PathBuf>, String> {
    let filename = format!("{name}.yaml");
    let bases = [worktree_path, repo_path];
    if let Some(wf_name) = workflow_name {
        let subdir = Path::new(".conductor")
            .join("workflows")
            .join(wf_name)
            .join("schemas");
        if let Some(path) =
            find_schema_path(&bases, fallback, &subdir, &filename).map_err(|e| e.to_string())?
        {
            return Ok(Some(path));
        }
    }
    find_schema_path(
        &bases,
        fallback,
        Path::new(".conductor/schemas"),
        &filename,
    )
    .map_err(|e| e.to_string())
}

/// Check all referenced output schemas and return any issues found.
///
/// Unlike [`find_missing_schemas`], this function distinguishes between schemas
/// that cannot be found and schemas that exist but contain invalid content.
pub fn check_schemas(
    worktree_path: &str,
    repo_path: &str,
    schema_names: &[String],
    workflow_name: Option<&str>,
) -> Vec<SchemaIssue> {
    check_schemas_layered(
        worktree_path,
        repo_path,
        schema_names,
        workflow_name,
        &crate::pipeline::cached_fallback_roots(Path::new(worktree_path), Path::new(repo_path)),
    )
}

/// [`check_schemas`] with explicit fallback roots (the pinned pipeline base).
pub fn check_schemas_layered(
    worktree_path: &str,
    repo_path: &str,
    schema_names: &[String],
    workflow_name: Option<&str>,
    fallback: &FallbackRoots,
) -> Vec<SchemaIssue> {
    schema_names
        .iter()
        .filter_map(|name| {
            let schema_ref = SchemaRef::from_str_value(name);
            let path = match &schema_ref {
                SchemaRef::Name(n) => {
                    if let Err(e) = validate_name_segment(n, "Schema name") {
                        return Some(SchemaIssue::Invalid {
                            name: name.clone(),
                            error: e.to_string(),
                        });
                    }
                    if let Some(wf) = workflow_name {
                        if let Err(e) = validate_name_segment(wf, "Workflow name") {
                            return Some(SchemaIssue::Invalid {
                                name: name.clone(),
                                error: e.to_string(),
                            });
                        }
                    }
                    match locate_schema_name_path(
                        worktree_path,
                        repo_path,
                        n,
                        workflow_name,
                        fallback,
                    ) {
                        Ok(None) => return Some(SchemaIssue::Missing(name.clone())),
                        Ok(Some(p)) => p,
                        Err(error) => {
                            return Some(SchemaIssue::Invalid {
                                name: name.clone(),
                                error,
                            })
                        }
                    }
                }
                SchemaRef::Path(rel) => {
                    if Path::new(rel).is_absolute() {
                        return Some(SchemaIssue::Invalid {
                            name: name.clone(),
                            error: format!(
                                "Explicit schema path '{rel}' must be relative, not absolute"
                            ),
                        });
                    }
                    let repo_root = PathBuf::from(repo_path);
                    let joined = repo_root.join(rel);
                    if !joined.is_file() {
                        // Not in the repo: the pinned base is searched next.
                        let hit = fallback
                            .iter()
                            .map(|root| (root, root.join(rel)))
                            .find(|(_, p)| p.is_file());
                        match hit {
                            None => return Some(SchemaIssue::Missing(name.clone())),
                            Some((root, candidate)) => {
                                return match contained_in_root(&candidate, root, rel)
                                    .and_then(|p| parse_schema_file(&p))
                                {
                                    Ok(_) => None,
                                    Err(e) => Some(SchemaIssue::Invalid {
                                        name: name.clone(),
                                        error: e.to_string(),
                                    }),
                                };
                            }
                        }
                    }
                    // Enforce the same path-traversal guard as load_schema_by_path
                    let canonical = match joined.canonicalize() {
                        Ok(c) => c,
                        Err(e) => {
                            return Some(SchemaIssue::Invalid {
                                name: name.clone(),
                                error: format!(
                                    "Failed to canonicalize schema path '{rel}': {e}"
                                ),
                            });
                        }
                    };
                    let canonical_repo = match repo_root.canonicalize() {
                        Ok(c) => c,
                        Err(e) => {
                            return Some(SchemaIssue::Invalid {
                                name: name.clone(),
                                error: format!(
                                    "Failed to canonicalize repo root '{}': {e}",
                                    repo_root.display()
                                ),
                            });
                        }
                    };
                    if !canonical.starts_with(&canonical_repo) {
                        return Some(SchemaIssue::Invalid {
                            name: name.clone(),
                            error: format!(
                                "Schema path '{rel}' escapes the repository root — path traversal is not allowed"
                            ),
                        });
                    }
                    canonical
                }
            };
            match parse_schema_file(&path) {
                Ok(_) => None,
                Err(e) => Some(SchemaIssue::Invalid {
                    name: name.clone(),
                    error: e.to_string(),
                }),
            }
        })
        .collect()
}

/// Check whether all referenced output schemas exist (for validation).
///
/// Returns a list of schema names/paths that are truly missing (not found at
/// any search path). Schemas that exist but contain invalid YAML are **not**
/// included; use [`check_schemas`] to surface those separately.
pub fn find_missing_schemas(
    worktree_path: &str,
    repo_path: &str,
    schema_names: &[String],
    workflow_name: Option<&str>,
) -> Vec<String> {
    check_schemas(worktree_path, repo_path, schema_names, workflow_name)
        .into_iter()
        .filter_map(|issue| match issue {
            SchemaIssue::Missing(name) => Some(name),
            SchemaIssue::Invalid { .. } => None,
        })
        .collect()
}
