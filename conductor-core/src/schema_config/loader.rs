use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use runkon_flow::lookup::{FallbackRoots, PipelineLayers};
use serde::Deserialize;

use crate::error::{ConductorError, Result};

use super::types::{ArrayItems, FieldDef, FieldType, OutputSchema};

// ---------------------------------------------------------------------------
// YAML deserialization intermediates
// ---------------------------------------------------------------------------

/// Raw YAML representation of a schema file.
#[derive(Debug, Deserialize)]
pub(super) struct RawSchema {
    pub(super) fields: HashMap<String, RawFieldDef>,
    #[serde(default)]
    pub(super) markers: Option<HashMap<String, String>>,
}

/// A field definition can be either a short form (just the type string) or
/// an object form with `type`, `desc`, `examples`, `items`, etc.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub(super) enum RawFieldDef {
    /// Short form: `field_name: string`
    Short(String),
    /// Object form: `{ type: string, desc: "...", examples: [...] }`
    Object(RawFieldObject),
}

/// Array `items` can be either a scalar type string (`items: string`) or an
/// object map of named sub-fields (existing behaviour).
#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub(super) enum RawArrayItems {
    /// Scalar type string, e.g. `"string"`, `"number"`, `"enum(a,b)"`.
    Scalar(String),
    /// Object map of named sub-fields.
    Object(HashMap<String, RawFieldDef>),
}

#[derive(Debug, Deserialize)]
pub(super) struct RawFieldObject {
    #[serde(rename = "type")]
    pub(super) field_type: Option<String>,
    pub(super) desc: Option<String>,
    pub(super) examples: Option<Vec<String>>,
    /// Sub-fields (or scalar type) for `array` items.
    pub(super) items: Option<RawArrayItems>,
    /// Sub-fields for `object` type.
    pub(super) fields: Option<HashMap<String, RawFieldDef>>,
}

// ---------------------------------------------------------------------------
// Loading and resolution
// ---------------------------------------------------------------------------

/// Load a schema by reference.
pub fn load_schema(
    worktree_path: &str,
    repo_path: &str,
    schema_ref: &super::types::SchemaRef,
    workflow_name: Option<&str>,
) -> Result<OutputSchema> {
    load_schema_layered(
        worktree_path,
        repo_path,
        schema_ref,
        workflow_name,
        &crate::pipeline::cached_fallback_roots(Path::new(worktree_path), Path::new(repo_path)),
    )
}

/// [`load_schema`] with explicit fallback roots (the pinned pipeline base), searched after
/// the worktree and the repo.
pub fn load_schema_layered(
    worktree_path: &str,
    repo_path: &str,
    schema_ref: &super::types::SchemaRef,
    workflow_name: Option<&str>,
    fallback: &FallbackRoots,
) -> Result<OutputSchema> {
    match schema_ref {
        super::types::SchemaRef::Name(name) => {
            load_schema_by_name(worktree_path, repo_path, name, workflow_name, fallback)
        }
        super::types::SchemaRef::Path(rel_path) => {
            load_schema_by_path_layered(
                crate::pipeline::lookup_repo_root_str(worktree_path, repo_path),
                rel_path,
                fallback,
            )
        }
    }
}

/// Check that a schema or workflow name does not contain path traversal components.
pub(super) fn validate_name_segment(name: &str, label: &str) -> Result<()> {
    if name.contains("..") || name.contains('/') || name.contains('\\') || name.contains('\0') {
        return Err(ConductorError::Schema(format!(
            "{label} '{name}' contains invalid characters (path separators or '..' are not allowed)"
        )));
    }
    Ok(())
}

/// Locate a schema file by its `<name>.yaml` filename without parsing it. Owns the search
/// order: the workflow-local `schemas/` directory, then the shared `.conductor/schemas/`,
/// each looked up worktree, repo, then fallback roots.
pub(super) fn locate_schema_by_name(
    worktree_path: &str,
    repo_path: &str,
    filename: &str,
    workflow_name: Option<&str>,
    fallback: &FallbackRoots,
) -> Result<Option<PathBuf>> {
    if let Some(wf_name) = workflow_name {
        let subdir = Path::new(".conductor")
            .join("workflows")
            .join(wf_name)
            .join("schemas");
        if let Some(path) = find_schema_path(worktree_path, repo_path, fallback, &subdir, filename)?
        {
            return Ok(Some(path));
        }
    }
    find_schema_path(
        worktree_path,
        repo_path,
        fallback,
        Path::new(".conductor/schemas"),
        filename,
    )
}

/// Resolve a schema by short name using the search order.
fn load_schema_by_name(
    worktree_path: &str,
    repo_path: &str,
    name: &str,
    workflow_name: Option<&str>,
    fallback: &FallbackRoots,
) -> Result<OutputSchema> {
    validate_name_segment(name, "Schema name")?;
    if let Some(wf) = workflow_name {
        validate_name_segment(wf, "Workflow name")?;
    }

    let filename = format!("{name}.yaml");

    if let Some(path) =
        locate_schema_by_name(worktree_path, repo_path, &filename, workflow_name, fallback)?
    {
        return parse_schema_file(&path);
    }

    Err(ConductorError::Schema(format!(
        "Schema '{name}' not found. Searched:\n\
         {}  .conductor/schemas/{filename}",
        if let Some(wf) = workflow_name {
            format!("  .conductor/workflows/{wf}/schemas/{filename}\n")
        } else {
            String::new()
        }
    )))
}

/// Resolve a schema from an explicit path relative to the repo root.
#[cfg(test)]
pub(crate) fn load_schema_by_path(repo_path: &str, rel_path: &str) -> Result<OutputSchema> {
    load_schema_by_path_layered(repo_path, rel_path, &FallbackRoots::default())
}

/// [`load_schema_by_path`] that also looks in the fallback roots when the repo has no such file.
pub(crate) fn load_schema_by_path_layered(
    repo_path: &str,
    rel_path: &str,
    fallback: &FallbackRoots,
) -> Result<OutputSchema> {
    if Path::new(rel_path).is_absolute() {
        return Err(ConductorError::Schema(format!(
            "Explicit schema path '{rel_path}' must be relative, not absolute"
        )));
    }

    match resolve_schema_path(repo_path, rel_path, fallback)? {
        Some(path) => parse_schema_file(&path),
        None => Err(ConductorError::Schema(format!(
            "Schema file not found: '{rel_path}' (resolved relative to repo root '{repo_path}')"
        ))),
    }
}

/// Resolve an explicit schema path: the repo first, then the fallback roots. `None` when no
/// layer has the file; `Err` for a path that escapes its root.
pub(super) fn resolve_schema_path(
    repo_path: &str,
    rel_path: &str,
    fallback: &FallbackRoots,
) -> Result<Option<PathBuf>> {
    let repo = Path::new(repo_path);
    PipelineLayers::new(repo, repo, fallback)
        .resolve_relative(rel_path, "Schema")
        .map(|hit| hit.map(|h| h.canonical))
        .map_err(ConductorError::Schema)
}

/// Return the first path that is a file, checking the worktree, the repo, then each fallback
/// root. Each hit must stay inside its root, symlinks included.
pub(super) fn find_schema_path(
    worktree_path: &str,
    repo_path: &str,
    fallback: &FallbackRoots,
    subdir: &Path,
    filename: &str,
) -> Result<Option<PathBuf>> {
    let repo = crate::pipeline::lookup_repo_root_str(worktree_path, repo_path);
    PipelineLayers::new(Path::new(worktree_path), Path::new(repo), fallback)
        .find_first(&[subdir.to_path_buf()], filename, "Schema")
        .map(|hit| hit.map(|h| h.canonical))
        .map_err(ConductorError::Schema)
}

/// Parse a schema YAML file into an `OutputSchema`.
pub(super) fn parse_schema_file(path: &Path) -> Result<OutputSchema> {
    let content = fs::read_to_string(path).map_err(|e| {
        ConductorError::Schema(format!(
            "Failed to read schema file {}: {e}",
            path.display()
        ))
    })?;

    let name = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("unknown")
        .to_string();

    parse_schema_content(&content, &name)
}

/// Parse schema YAML content into an `OutputSchema`.
pub fn parse_schema_content(content: &str, name: &str) -> Result<OutputSchema> {
    let raw: RawSchema = serde_yml::from_str(content)
        .map_err(|e| ConductorError::Schema(format!("Invalid schema YAML for '{name}': {e}")))?;

    let fields = parse_raw_fields(&raw.fields)?;

    Ok(OutputSchema {
        name: name.to_string(),
        fields,
        markers: raw.markers,
    })
}

// ---------------------------------------------------------------------------
// Field parsing
// ---------------------------------------------------------------------------

pub(super) fn parse_raw_fields(raw: &HashMap<String, RawFieldDef>) -> Result<Vec<FieldDef>> {
    let mut fields = Vec::new();
    // Sort keys for deterministic output
    let mut keys: Vec<&String> = raw.keys().collect();
    keys.sort();

    for key in keys {
        let raw_def = &raw[key];
        let (field_name, required) = if key.ends_with('?') {
            (key.trim_end_matches('?').to_string(), false)
        } else {
            (key.to_string(), true)
        };

        let field_def = parse_single_field(&field_name, required, raw_def)?;
        fields.push(field_def);
    }
    Ok(fields)
}

fn parse_single_field(name: &str, required: bool, raw: &RawFieldDef) -> Result<FieldDef> {
    match raw {
        RawFieldDef::Short(type_str) => {
            let field_type = parse_type_str(type_str)?;
            Ok(FieldDef {
                name: name.to_string(),
                required,
                field_type,
                desc: None,
                examples: None,
            })
        }
        RawFieldDef::Object(obj) => {
            let type_str = obj.field_type.as_deref().unwrap_or("object");
            let field_type = match type_str {
                "array" => match &obj.items {
                    Some(RawArrayItems::Scalar(type_str)) => {
                        let scalar = parse_type_str(type_str)?;
                        if matches!(scalar, FieldType::Array { .. } | FieldType::Object { .. }) {
                            return Err(ConductorError::Schema(format!(
                                "Field '{name}': array items type must be a scalar (string, number, boolean, enum), got '{type_str}'"
                            )));
                        }
                        FieldType::Array {
                            items: ArrayItems::Scalar(Box::new(scalar)),
                        }
                    }
                    Some(RawArrayItems::Object(items_map)) => FieldType::Array {
                        items: ArrayItems::Object(parse_raw_fields(items_map)?),
                    },
                    None => FieldType::Array {
                        items: ArrayItems::Untyped,
                    },
                },
                "object" => {
                    let sub_fields = if let Some(ref fields_map) = obj.fields {
                        parse_raw_fields(fields_map)?
                    } else {
                        Vec::new()
                    };
                    FieldType::Object { fields: sub_fields }
                }
                _ => parse_type_str(type_str)?,
            };
            Ok(FieldDef {
                name: name.to_string(),
                required,
                field_type,
                desc: obj.desc.clone(),
                examples: obj.examples.clone(),
            })
        }
    }
}

fn parse_type_str(s: &str) -> Result<FieldType> {
    let s = s.trim();
    if s == "string" {
        Ok(FieldType::String)
    } else if s == "number" {
        Ok(FieldType::Number)
    } else if s == "boolean" {
        Ok(FieldType::Boolean)
    } else if s == "array" {
        Ok(FieldType::Array {
            items: ArrayItems::Untyped,
        })
    } else if s == "object" {
        Ok(FieldType::Object { fields: Vec::new() })
    } else if let Some(inner) = s.strip_prefix("enum(").and_then(|s| s.strip_suffix(')')) {
        let variants: Vec<String> = inner.split(',').map(|v| v.trim().to_string()).collect();
        if variants.is_empty() {
            return Err(ConductorError::Schema(
                "enum() must have at least one variant".to_string(),
            ));
        }
        Ok(FieldType::Enum(variants))
    } else {
        Err(ConductorError::Schema(format!(
            "Unknown field type: '{s}'. Expected one of: string, number, boolean, enum(...), array, object"
        )))
    }
}

#[cfg(test)]
mod worktree_layer_tests {
    use super::*;
    use crate::schema_config::types::SchemaRef;

    fn tree(field: Option<&str>) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let schemas = dir.path().join(".conductor/schemas");
        fs::create_dir_all(&schemas).unwrap();
        if let Some(f) = field {
            fs::write(schemas.join("s.yaml"), format!("fields:\n  {f}: string\n")).unwrap();
        }
        dir
    }

    fn load(wt: &Path, checkout: &Path, base: &Path) -> Result<OutputSchema> {
        let fallback = FallbackRoots::new([base]).unwrap();
        load_schema_layered(
            wt.to_str().unwrap(),
            checkout.to_str().unwrap(),
            &SchemaRef::Name("s".into()),
            None,
            &fallback,
        )
    }

    #[test]
    fn the_base_copy_wins_over_a_stale_checkout_copy() {
        let (checkout, wt, base) = (tree(Some("stale")), tree(None), tree(Some("fresh")));
        let schema = load(wt.path(), checkout.path(), base.path()).unwrap();
        assert_eq!(schema.fields[0].name, "fresh");
    }

    #[test]
    fn a_worktree_without_a_conductor_dir_still_finds_the_checkouts_copy() {
        let checkout = tree(Some("stale"));
        let wt = tempfile::tempdir().unwrap();
        let base = tree(Some("fresh"));
        let schema = load(wt.path(), checkout.path(), base.path()).unwrap();
        assert_eq!(schema.fields[0].name, "stale");
    }
}
