//! Draw a workflow as a Mermaid flowchart or as runkon-flow's graph in JSON
//! (`conductor workflow diagram`, the `conductor_workflow_diagram` MCP tool, the PR body's
//! `## Workflow diagrams` section and the generated diagrams in `pipeline/README.md`).
//!
//! The graph and the renderer are runkon-flow's ([`runkon_flow::graph`],
//! [`runkon_flow::render`]). This module loads the workflow the way conductor does: by name
//! through the layered lookup (worktree, repo, pinned pipeline base), from a `.wf` file or
//! from a `.wft` template. It validates it so steps with errors are marked, and expands
//! `call workflow` children through the same layered lookup.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use runkon_flow::dsl::{ValidationReport, WorkflowDef, WorkflowLoadError};
use runkon_flow::engine_error::EngineError;
use runkon_flow::graph::{GraphOptions, WorkflowGraph};
use runkon_flow::lookup::FallbackRoots;
use runkon_flow::traits::workflow_resolver::WorkflowResolver;

use crate::error::{ConductorError, Result};

use super::manager::definitions::load_layered;

/// What [`draw`] prints.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum DiagramFormat {
    /// A Mermaid `flowchart TD`.
    #[default]
    Mermaid,
    /// runkon-flow's `WorkflowGraph`, pretty-printed JSON.
    Json,
}

impl std::str::FromStr for DiagramFormat {
    type Err = ConductorError;

    fn from_str(s: &str) -> Result<Self> {
        match s {
            "mermaid" => Ok(Self::Mermaid),
            "json" => Ok(Self::Json),
            other => Err(ConductorError::InvalidInput(format!(
                "unknown diagram format '{other}': use mermaid or json"
            ))),
        }
    }
}

/// How [`draw`] draws.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiagramOptions {
    /// Levels of `call workflow` to draw as the child's own graph; `0` draws each as one node.
    pub depth: u32,
    /// Draw each plain `do { … }` block as one node.
    pub collapse_do: bool,
    /// Draw only this step (and its contents).
    pub focus: Option<String>,
    pub format: DiagramFormat,
    /// Validate first and mark the steps with errors.
    pub validate: bool,
}

impl Default for DiagramOptions {
    fn default() -> Self {
        Self {
            depth: 0,
            collapse_do: false,
            focus: None,
            format: DiagramFormat::Mermaid,
            validate: true,
        }
    }
}

/// The workflow to draw.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiagramSource {
    /// A workflow name, resolved as `workflow run` and `workflow validate` do.
    Name(String),
    /// A `.wf` file by path.
    File(PathBuf),
    /// A `.wft` template file: its body is drawn.
    TemplateFile(PathBuf),
}

/// Loads `call workflow` children through conductor's layered workflow lookup (worktree,
/// repo, then the pinned pipeline base), so a child that exists only in the base expands.
pub struct LayeredWorkflowResolver {
    wt_path: PathBuf,
    repo_path: PathBuf,
    fallback: FallbackRoots,
}

impl LayeredWorkflowResolver {
    pub fn new(wt_path: &Path, repo_path: &Path, fallback: FallbackRoots) -> Self {
        Self {
            wt_path: wt_path.to_path_buf(),
            repo_path: repo_path.to_path_buf(),
            fallback,
        }
    }

    fn load(&self, name: &str) -> std::result::Result<WorkflowDef, WorkflowLoadError> {
        let layers =
            crate::pipeline::worktree_layers(&self.wt_path, &self.repo_path, &self.fallback);
        load_layered(&layers, name)
    }
}

impl WorkflowResolver for LayeredWorkflowResolver {
    fn resolve(&self, name: &str) -> std::result::Result<Arc<WorkflowDef>, EngineError> {
        match self.load(name) {
            Ok(def) => Ok(Arc::new(def)),
            Err(WorkflowLoadError::NotFound(_)) => {
                Err(EngineError::WorkflowNotFound(name.to_string()))
            }
            Err(WorkflowLoadError::Invalid(msg)) => Err(EngineError::Workflow(msg)),
        }
    }
}

/// Draw `source` for the worktree at `wt_path` of the repo at `repo_path`. The pinned
/// pipeline base is read from the cache: a caller that may need it fetches it first
/// (`RunPipeline::resolve` with `FetchIfMissing`), as `workflow validate` does.
///
/// Validation errors never fail the draw: they mark the steps. It fails when the workflow
/// doesn't resolve or parse, or when `options.focus` names no step.
pub fn draw(
    source: &DiagramSource,
    wt_path: &str,
    repo_path: &str,
    options: &DiagramOptions,
    known_bots: &HashSet<String>,
) -> Result<String> {
    let fallback = crate::pipeline::cached_fallback_roots(Path::new(wt_path), Path::new(repo_path));
    draw_with_fallback(source, wt_path, repo_path, fallback, options, known_bots)
}

/// [`draw`] for a caller holding the loaded `config`: fetches the repo's pinned pipeline base
/// when it isn't cached (so a workflow or `call workflow` child that exists only in the base
/// resolves, as `workflow validate` does) and takes the known bots from `config.github.apps`.
/// The CLI and the MCP tool both draw through this.
pub fn draw_for_config(
    source: &DiagramSource,
    wt_path: &str,
    repo_path: &str,
    options: &DiagramOptions,
    config: &crate::config::Config,
) -> Result<String> {
    crate::pipeline::RunPipeline::resolve(
        Path::new(wt_path),
        Path::new(repo_path),
        crate::pipeline::FetchPolicy::FetchIfMissing,
    )?;
    let known_bots: HashSet<String> = config.github.apps.keys().cloned().collect();
    draw(source, wt_path, repo_path, options, &known_bots)
}

/// [`draw`] with the pipeline base roots passed in.
pub(crate) fn draw_with_fallback(
    source: &DiagramSource,
    wt_path: &str,
    repo_path: &str,
    fallback: FallbackRoots,
    options: &DiagramOptions,
    known_bots: &HashSet<String>,
) -> Result<String> {
    let resolver = LayeredWorkflowResolver::new(Path::new(wt_path), Path::new(repo_path), fallback);
    let def = match source {
        DiagramSource::Name(name) => resolver
            .load(name)
            .map_err(|e| ConductorError::Workflow(e.to_string()))?,
        DiagramSource::File(path) => parse_wf_file(path)?,
        DiagramSource::TemplateFile(path) => parse_template_file(path)?,
    };

    let graph_options = GraphOptions {
        depth: options.depth,
        collapse_do: options.collapse_do,
        focus: options.focus.clone(),
    };
    let mut graph = WorkflowGraph::from_def(&def, &graph_options, Some(&resolver))
        .map_err(|e| ConductorError::Workflow(e.to_string()))?;

    if options.validate {
        let report = match source {
            DiagramSource::TemplateFile(path) => template_report(path, wt_path, repo_path)?,
            _ => {
                let entry = super::validate_single(wt_path, repo_path, &def, known_bots);
                ValidationReport {
                    errors: entry.errors,
                    warnings: entry.warnings.into_iter().map(|w| w.message).collect(),
                    info: entry.info,
                }
            }
        };
        graph = graph.with_validation(&report);
    }

    render(&graph, options.format)
}

fn render(graph: &WorkflowGraph, format: DiagramFormat) -> Result<String> {
    match format {
        DiagramFormat::Mermaid => Ok(runkon_flow::render::mermaid(graph)),
        DiagramFormat::Json => serde_json::to_string_pretty(graph)
            .map(|mut s| {
                s.push('\n');
                s
            })
            .map_err(|e| ConductorError::Workflow(format!("could not write the graph: {e}"))),
    }
}

fn read(path: &Path) -> Result<String> {
    std::fs::read_to_string(path)
        .map_err(|e| ConductorError::Workflow(format!("could not read {}: {e}", path.display())))
}

/// Parse a `.wf` file. Any other ending is refused: a template takes `--template-file`.
fn parse_wf_file(path: &Path) -> Result<WorkflowDef> {
    if path.extension().and_then(|e| e.to_str()) != Some("wf") {
        return Err(ConductorError::InvalidInput(format!(
            "{} is not a .wf file: --file takes a .wf file; use --template-file for a .wft",
            path.display()
        )));
    }
    let text = read(path)?;
    runkon_flow::dsl::parse_workflow_str(&text, &path.display().to_string())
        .map_err(ConductorError::Workflow)
}

/// Parse a `.wft` template and its body, as `workflow validate --templates` does.
fn parse_template_file(path: &Path) -> Result<WorkflowDef> {
    let text = read(path)?;
    let source = path.display().to_string();
    let template = crate::workflow_template::parse_wft(&text, &source)?;
    runkon_flow::dsl::parse_workflow_str(&template.body, &format!("template:{source}"))
        .map_err(ConductorError::Workflow)
}

/// The template checks of `workflow validate --templates` for one template file.
fn template_report(path: &Path, wt_path: &str, repo_path: &str) -> Result<ValidationReport> {
    let file = path
        .file_name()
        .map(|f| f.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string());
    let result = super::validate_template_sources(&[(file, read(path)?)], wt_path, repo_path);
    let mut report = ValidationReport::default();
    for entry in result.entries {
        report.errors.extend(entry.errors);
        report
            .warnings
            .extend(entry.warnings.into_iter().map(|w| w.message));
        report.info.extend(entry.info);
    }
    Ok(report)
}

/// The diagram of the `.wf` file at `path` for a document: depth 0, no validation, so it
/// doesn't depend on the machine's files or base cache.
pub fn readme_diagram(path: &Path) -> Result<String> {
    let def = parse_wf_file(path)?;
    let graph = WorkflowGraph::from_def(&def, &GraphOptions::default(), None)
        .map_err(|e| ConductorError::Workflow(e.to_string()))?;
    render(&graph, DiagramFormat::Mermaid)
}

/// The workflows drawn in `pipeline/README.md`, by name, from `.conductor/workflows/`.
pub const README_WORKFLOWS: &[&str] = &["ticket-to-pr", "review-pr"];

/// The command that regenerates the README diagrams.
pub const README_REGENERATE: &str = "cargo run --bin gen-workflow-diagrams";

const README_END_MARKER: &str = "<!-- end generated -->";

fn readme_start_marker(name: &str) -> String {
    format!("<!-- generated: workflow-diagram {name} -->")
}

/// `readme` with each generated workflow-diagram block rewritten from the `.wf` files under
/// `repo_root/.conductor/workflows/`. A block runs from its
/// `<!-- generated: workflow-diagram NAME -->` line to the next `<!-- end generated -->`
/// line. Every workflow in [`README_WORKFLOWS`] must have its block.
pub fn readme_with_diagrams(readme: &str, repo_root: &Path) -> Result<String> {
    let mut out = readme.to_string();
    for name in README_WORKFLOWS {
        let start = readme_start_marker(name);
        let begin = out
            .find(&start)
            .ok_or_else(|| ConductorError::Workflow(format!("no `{start}` block in the README")))?;
        let body_start = begin + start.len();
        let end = out[body_start..]
            .find(README_END_MARKER)
            .map(|i| body_start + i)
            .ok_or_else(|| {
                ConductorError::Workflow(format!(
                    "the `{start}` block has no `{README_END_MARKER}`"
                ))
            })?;
        let path = repo_root
            .join(".conductor/workflows")
            .join(format!("{name}.wf"));
        let diagram = readme_diagram(&path)?;
        let block = format!(
            "\n<!-- Generated from .conductor/workflows/{name}.wf by `{README_REGENERATE}`; don't edit. -->\n```mermaid\n{}\n```\n",
            diagram.trim_end()
        );
        out.replace_range(body_start..end, &block);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layer(files: &[(&str, String)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".conductor/workflows")).unwrap();
        for (name, content) in files {
            std::fs::write(
                dir.path()
                    .join(".conductor/workflows")
                    .join(format!("{name}.wf")),
                content,
            )
            .unwrap();
        }
        dir
    }

    fn wf(name: &str, body: &str) -> String {
        format!(
            "workflow {name} {{\n  meta {{ trigger = \"manual\" targets = [\"worktree\"] }}\n{body}\n}}\n"
        )
    }

    fn opts() -> DiagramOptions {
        DiagramOptions {
            validate: false,
            ..DiagramOptions::default()
        }
    }

    fn draw_in(dir: &Path, source: DiagramSource, options: &DiagramOptions) -> Result<String> {
        let p = dir.to_str().unwrap();
        draw_with_fallback(
            &source,
            p,
            p,
            FallbackRoots::default(),
            options,
            &HashSet::new(),
        )
    }

    const PARENT_BODY: &str = "  script prep { run = \"prep.sh\" }\n  call workflow child\n";

    #[test]
    fn a_name_resolves_from_the_repo_layer_and_matches_runkons_renderer() {
        let text = wf("parent", PARENT_BODY);
        let repo = layer(&[("parent", text.clone())]);
        let out = draw_in(repo.path(), DiagramSource::Name("parent".into()), &opts()).unwrap();
        let def = runkon_flow::dsl::parse_workflow_str(&text, "parent.wf").unwrap();
        let direct = runkon_flow::render::mermaid(
            &WorkflowGraph::from_def(&def, &GraphOptions::default(), None).unwrap(),
        );
        assert_eq!(out, direct);
        assert!(out.starts_with("flowchart TD\n"), "{out}");
    }

    #[test]
    fn an_unknown_name_is_an_error() {
        let repo = layer(&[]);
        let err = draw_in(repo.path(), DiagramSource::Name("nope".into()), &opts()).unwrap_err();
        assert!(err.to_string().contains("nope"), "{err}");
    }

    #[test]
    fn depth_one_expands_a_child_from_the_base_layer() {
        let repo = layer(&[("parent", wf("parent", PARENT_BODY))]);
        let base = layer(&[(
            "child",
            wf("child", "  script child-only-step { run = \"c.sh\" }\n"),
        )]);
        let p = repo.path().to_str().unwrap();
        let draw_at = |depth| {
            draw_with_fallback(
                &DiagramSource::Name("parent".into()),
                p,
                p,
                FallbackRoots::new([base.path()]).unwrap(),
                &DiagramOptions { depth, ..opts() },
                &HashSet::new(),
            )
            .unwrap()
        };
        assert!(!draw_at(0).contains("child-only-step"));
        assert!(draw_at(1).contains("child-only-step"), "{}", draw_at(1));
    }

    #[test]
    fn a_missing_child_is_drawn_as_an_error_node() {
        let repo = layer(&[("parent", wf("parent", PARENT_BODY))]);
        let out = draw_in(
            repo.path(),
            DiagramSource::Name("parent".into()),
            &DiagramOptions { depth: 1, ..opts() },
        )
        .unwrap();
        assert!(out.contains("not found"), "{out}");
        assert!(
            out.contains(" error\n"),
            "the child is in the error class: {out}"
        );
    }

    #[test]
    fn focus_passes_through_and_an_unknown_focus_is_an_error() {
        let repo = layer(&[("parent", wf("parent", PARENT_BODY))]);
        let focused = draw_in(
            repo.path(),
            DiagramSource::Name("parent".into()),
            &DiagramOptions {
                focus: Some("prep".into()),
                ..opts()
            },
        )
        .unwrap();
        assert!(!focused.contains("child"), "{focused}");
        let err = draw_in(
            repo.path(),
            DiagramSource::Name("parent".into()),
            &DiagramOptions {
                focus: Some("no-such-step".into()),
                ..opts()
            },
        )
        .unwrap_err();
        assert!(err.to_string().contains("no-such-step"), "{err}");
    }

    #[test]
    fn collapse_do_changes_the_drawing() {
        let body =
            "  do {\n    script one { run = \"1.sh\" }\n    script two { run = \"2.sh\" }\n  }\n";
        let repo = layer(&[("blocky", wf("blocky", body))]);
        let draw_it = |collapse_do| {
            draw_in(
                repo.path(),
                DiagramSource::Name("blocky".into()),
                &DiagramOptions {
                    collapse_do,
                    ..opts()
                },
            )
            .unwrap()
        };
        assert_ne!(draw_it(false), draw_it(true));
    }

    #[test]
    fn a_step_with_a_validation_error_is_still_drawn_and_marked() {
        let body = "  script missing-script { run = \".conductor/scripts/does-not-exist.sh\" }\n";
        let repo = layer(&[("broken", wf("broken", body))]);
        let marked = draw_in(
            repo.path(),
            DiagramSource::Name("broken".into()),
            &DiagramOptions {
                validate: true,
                ..opts()
            },
        )
        .unwrap();
        let unmarked = draw_in(repo.path(), DiagramSource::Name("broken".into()), &opts()).unwrap();
        assert!(marked.contains("class missing_script error"), "{marked}");
        assert!(
            !unmarked.contains("class missing_script error"),
            "{unmarked}"
        );
    }

    #[test]
    fn json_is_the_graph() {
        let repo = layer(&[("parent", wf("parent", PARENT_BODY))]);
        let out = draw_in(
            repo.path(),
            DiagramSource::Name("parent".into()),
            &DiagramOptions {
                format: DiagramFormat::Json,
                ..opts()
            },
        )
        .unwrap();
        let value: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(value["name"], "parent");
        assert!(
            value["nodes"].is_array() && value["edges"].is_array(),
            "{out}"
        );
    }

    #[test]
    fn a_file_that_does_not_parse_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bad.wf");
        std::fs::write(&path, "workflow bad { this is not valid").unwrap();
        assert!(draw_in(dir.path(), DiagramSource::File(path), &opts()).is_err());
    }

    #[test]
    fn a_wf_file_draws_and_another_ending_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("loose.wf");
        std::fs::write(&path, wf("loose", PARENT_BODY)).unwrap();
        let out = draw_in(dir.path(), DiagramSource::File(path), &opts()).unwrap();
        assert!(out.starts_with("flowchart TD"), "{out}");

        let other = dir.path().join("loose.wft");
        std::fs::write(&other, wf("loose", PARENT_BODY)).unwrap();
        let err = draw_in(dir.path(), DiagramSource::File(other), &opts()).unwrap_err();
        assert!(err.to_string().contains("--template-file"), "{err}");
    }

    #[test]
    fn a_template_file_draws_its_body() {
        let (_, content) = crate::workflow_template::embedded_template_sources()
            .into_iter()
            .next()
            .expect("an embedded template");
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.wft");
        std::fs::write(&path, content).unwrap();
        let out = draw_in(
            dir.path(),
            DiagramSource::TemplateFile(path.clone()),
            &opts(),
        )
        .unwrap();
        assert!(out.starts_with("flowchart TD"), "{out}");
        // Validation runs the template checks and still draws.
        let validated = draw_in(
            dir.path(),
            DiagramSource::TemplateFile(path),
            &DiagramOptions {
                validate: true,
                ..opts()
            },
        )
        .unwrap();
        assert!(validated.starts_with("flowchart TD"), "{validated}");
    }

    #[test]
    fn format_parses_from_text() {
        assert_eq!(
            "json".parse::<DiagramFormat>().unwrap(),
            DiagramFormat::Json
        );
        assert_eq!(
            "mermaid".parse::<DiagramFormat>().unwrap(),
            DiagramFormat::Mermaid
        );
        assert!("svg".parse::<DiagramFormat>().is_err());
    }

    #[test]
    fn readme_blocks_are_rewritten_between_their_markers() {
        let root = layer(&[
            ("ticket-to-pr", wf("ticket-to-pr", PARENT_BODY)),
            (
                "review-pr",
                wf("review-pr", "  script check { run = \"c.sh\" }\n"),
            ),
        ]);
        let readme = "# Title\n\n<!-- generated: workflow-diagram ticket-to-pr -->\nold\n<!-- end generated -->\n\ntext\n\n<!-- generated: workflow-diagram review-pr -->\n<!-- end generated -->\n";
        let out = readme_with_diagrams(readme, root.path()).unwrap();
        assert!(!out.contains("\nold\n"), "{out}");
        assert!(out.contains("```mermaid\nflowchart TD"), "{out}");
        assert!(out.contains("\ntext\n"), "{out}");
        // Running it again changes nothing.
        assert_eq!(readme_with_diagrams(&out, root.path()).unwrap(), out);
        // A missing block is an error.
        assert!(readme_with_diagrams("# nothing", root.path()).is_err());
    }

    #[test]
    fn committed_readme_diagrams_are_current() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let path = root.join("pipeline/README.md");
        let committed = std::fs::read_to_string(&path).expect("pipeline/README.md");
        let expected = readme_with_diagrams(&committed, &root).expect("README diagram blocks");
        assert!(
            committed == expected,
            "the workflow diagrams in pipeline/README.md are out of date: run \
             `{README_REGENERATE}` and commit pipeline/README.md"
        );
    }
}
